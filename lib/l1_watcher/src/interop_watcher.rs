//! L1 `MessageRoot` event ingestion for interop-root system transactions.
//!
//! Each `NewInteropRoot` carries a shared root that chains must import before they can verify
//! cross-chain proofs against it. This watcher resumes near the persisted interop cursor, drops
//! roots that were already imported, and forwards new roots to the mempool sink.

use alloy::eips::BlockId;
use alloy::primitives::U256;
use alloy::primitives::ruint::FromUintError;
use alloy::providers::Provider;
use alloy::rpc::types::{Log, Topic};
use alloy::sol_types::SolEvent;
use anyhow::Context;
use std::collections::BTreeMap;
use zksync_os_contract_interface::IMessageRoot::NewInteropRoot;
use zksync_os_contract_interface::IMessageRootLegacy::NewInteropRoot as NewInteropRootLegacy;
use zksync_os_contract_interface::InteropRoot;
use zksync_os_contract_interface::{Bridgehub, IMessageRoot};
use zksync_os_provider::NodeProvider;
use zksync_os_types::IndexedInteropRoot;

use crate::util::find_l1_block_by_interop_root_id;
use crate::watcher::{L1WatcherError, StartResolver};
use crate::{EventSink, L1WatcherConfig, ProcessRawEvents};

/// Decodes confirmed `NewInteropRoot` logs for the shared [`L1Watcher`](crate::L1Watcher).
pub struct InteropWatcher {
    next_id: u64,
    source_chain: u64,
    sink: Box<dyn EventSink<IndexedInteropRoot>>,
}

impl InteropWatcher {
    /// Creates a resolver so startup can derive the scan block from the replayed interop cursor.
    ///
    /// Rescan the last imported root's block in case it also contains newer roots.
    pub async fn create_watcher(
        config: L1WatcherConfig,
        l1_bridgehub: Bridgehub<NodeProvider>,
        sink: impl EventSink<IndexedInteropRoot>,
    ) -> anyhow::Result<StartResolver<u64, Self>> {
        let provider = l1_bridgehub.provider().clone();
        let message_root = l1_bridgehub
            .message_root_address()
            .await
            .context("failed to fetch L1 message_root address for interop watcher")?;

        let resolve_start = move |starting_interop_root_id: u64| async move {
            let start_block =
                find_l1_block_by_interop_root_id(l1_bridgehub.clone(), starting_interop_root_id)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to find L1 block for interop_root_id={starting_interop_root_id}"
                        )
                    })?;
            let provider_chain = l1_bridgehub.provider().get_chain_id().await?;
            let processor = Self {
                next_id: starting_interop_root_id,
                source_chain: provider_chain,
                sink: Box::new(sink),
            };
            Ok((start_block, processor))
        };

        Ok(StartResolver::new_required_finalized(
            config,
            provider,
            message_root.into(),
            resolve_start,
        ))
    }
}

#[async_trait::async_trait]
impl ProcessRawEvents for InteropWatcher {
    fn name(&self) -> &'static str {
        "interop_root"
    }

    fn event_signatures(&self) -> Topic {
        // Both event forms are matched; each log is decoded by its own topic0.
        vec![
            NewInteropRoot::SIGNATURE_HASH,
            NewInteropRootLegacy::SIGNATURE_HASH,
        ]
        .into()
    }

    fn filter_events(&self, logs: Vec<Log>) -> Result<Vec<Log>, L1WatcherError> {
        ordered_latest_roots(logs)
    }

    async fn process_raw_event(
        &mut self,
        provider: &NodeProvider,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        let (log_id, interop_root) = decode_new_interop_root(&log)?;
        let log_id: u64 = log_id
            .try_into()
            .map_err(|e: FromUintError<u64>| L1WatcherError::Other(e.into()))?;

        if log_id < self.next_id {
            return Ok(());
        }
        let next = log_id.checked_add(1).ok_or_else(|| {
            L1WatcherError::Other(anyhow::anyhow!("interop root counter exhausted"))
        })?;
        // SYSCOIN: MessageRoot advances at most once per emitting block. Never
        // let an out-of-sequence event move the persisted import cursor.
        let timestamped = log.topic0() == Some(&NewInteropRoot::SIGNATURE_HASH);
        let (height, hash) = log
            .block_number
            .zip(log.block_hash)
            .ok_or_else(|| L1WatcherError::Other(anyhow::anyhow!("unmined MessageRoot event")))?;
        if (log_id != self.next_id && !(self.next_id == 0 && log_id == 1))
            || interop_root.chainId != U256::from(self.source_chain)
            || interop_root.blockOrBatchNumber != U256::from(height)
            || (timestamped
                && (interop_root.timestamp.is_zero()
                    || interop_root.sides.len() != 1
                    || interop_root.sides[0].is_zero()))
        {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "invalid MessageRoot event for log {log_id}"
            )));
        }

        // Use the same canonical state for the counter and final root. Both
        // rely on the node's trusted settlement provider.
        crate::watcher::require_anchor(provider, (height, hash)).await?;
        let block = if provider.requires_finalized_tag() {
            BlockId::hash_canonical(hash)
        } else {
            height.into()
        };
        let contract = IMessageRoot::new(log.address(), provider);
        let id = contract.interopRootLogId().block(block);
        let count = if timestamped {
            let record = contract
                .historicalRoot(interop_root.blockOrBatchNumber)
                .block(block);
            let (count, stored) =
                futures::try_join!(id.call().into_future(), record.call().into_future())
                    .context("read canonical MessageRoot state")
                    .map_err(L1WatcherError::Other)?;
            if stored.root != interop_root.sides[0] || stored.timestamp != interop_root.timestamp {
                return Err(L1WatcherError::Other(anyhow::anyhow!(
                    "MessageRoot log {log_id} differs from the canonical state"
                )));
            }
            count
        } else {
            id.call()
                .await
                .context("read legacy MessageRoot counter")
                .map_err(L1WatcherError::Other)?
        };
        if count != U256::from(log_id) {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "MessageRoot log {log_id} differs from counter {count} at block {height}"
            )));
        }
        self.sink
            .push(IndexedInteropRoot {
                log_id,
                root: interop_root,
            })
            .await;
        self.next_id = next;
        Ok(())
    }
}

// MessageRoot may update an ID more than once. Use mined log positions since
// the order of the RPC response does not establish the last update.
fn ordered_latest_roots(logs: Vec<Log>) -> Result<Vec<Log>, L1WatcherError> {
    let mut latest = BTreeMap::new();
    for log in logs {
        let (id, _) = decode_new_interop_root(&log)?;
        let position = log
            .block_number
            .zip(log.log_index)
            .filter(|_| !log.removed)
            .ok_or_else(|| {
                L1WatcherError::Other(anyhow::anyhow!("expected a mined canonical interop log"))
            })?;
        match latest.entry(id) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((position, log));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let (old_position, old_log) = entry.get();
                if position == *old_position && log != *old_log {
                    return Err(L1WatcherError::Other(anyhow::anyhow!(
                        "inconsistent interop logs at {position:?}"
                    )));
                }
                if position > *old_position {
                    entry.insert((position, log));
                }
            }
        }
    }
    Ok(latest.into_values().map(|(_, log)| log).collect())
}

/// Decodes either `NewInteropRoot` form by topic0; legacy events decode with a zero timestamp.
fn decode_new_interop_root(
    log: &Log,
) -> Result<(alloy::primitives::U256, InteropRoot), alloy::sol_types::Error> {
    if log.inner.topics().first() == Some(&NewInteropRootLegacy::SIGNATURE_HASH) {
        let event = NewInteropRootLegacy::decode_log(&log.inner)?.data;
        return Ok((
            event.logId,
            InteropRoot {
                chainId: event.chainId,
                blockOrBatchNumber: event.blockNumber,
                timestamp: alloy::primitives::U256::ZERO,
                sides: event.sides,
            },
        ));
    }
    let event = NewInteropRoot::decode_log(&log.inner)?.data;
    Ok((
        event.logId,
        InteropRoot {
            chainId: event.chainId,
            blockOrBatchNumber: event.blockNumber,
            timestamp: event.timestamp,
            sides: event.sides,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Address, B256, U256};

    fn event(id: u64, index: u64, root: u8) -> Log {
        let data = NewInteropRoot {
            chainId: U256::from(57),
            blockNumber: U256::from(90),
            logId: U256::from(id),
            timestamp: U256::from(1234),
            sides: vec![B256::repeat_byte(root)],
        }
        .encode_log_data();
        Log {
            inner: alloy::primitives::Log {
                address: Address::ZERO,
                data,
            },
            block_number: Some(90),
            block_hash: Some(B256::repeat_byte(90)),
            log_index: Some(index),
            ..Default::default()
        }
    }

    #[test]
    fn finalized_log_positions_determine_import_order_and_replacements() {
        let last = event(8, 3, 3);
        let first = event(7, 0, 1);
        assert_eq!(
            ordered_latest_roots(vec![last.clone(), event(8, 2, 2), first.clone()]).unwrap(),
            vec![first, last]
        );
        assert!(ordered_latest_roots(vec![event(7, 0, 1), event(7, 0, 2)]).is_err());
        assert!(ordered_latest_roots(vec![Log::default()]).is_err());
        let mut pending = event(8, 3, 3);
        pending.block_number = None;
        assert!(ordered_latest_roots(vec![pending]).is_err());
    }
    #[async_trait::async_trait]
    impl EventSink<IndexedInteropRoot> for std::sync::mpsc::Sender<u64> {
        async fn push(&mut self, root: IndexedInteropRoot) {
            self.send(root.log_id).unwrap();
        }
    }

    #[tokio::test]
    async fn verify_message_root_state_before_advancing_the_cursor() {
        use alloy::network::EthereumWallet;
        use alloy::primitives::Bytes;
        use alloy::providers::ProviderBuilder;
        use alloy::sol_types::SolValue;
        use alloy::transports::mock::Asserter;
        let calls = Asserter::new();
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(calls.clone()),
        )
        .await
        .unwrap()
        .with_required_finalized_tag();
        let (tx, rx) = std::sync::mpsc::channel::<u64>();
        let mut watcher = InteropWatcher {
            next_id: 7,
            source_chain: 57,
            sink: Box::new(tx),
        };
        let mut block: alloy::rpc::types::Block = Default::default();
        block.header.inner.number = 90;
        block.header.hash = B256::repeat_byte(90);
        let confirm = |count: u64, root: u8, time: u64| {
            calls.push_success(&block);
            calls.push_success(&Bytes::from(U256::from(count).abi_encode()));
            calls.push_success(&Bytes::from(
                (B256::repeat_byte(root), U256::from(time)).abi_encode(),
            ));
        };
        let item = event(7, 1, 3);
        // Restart scans the previous block inclusively. Older IDs never need another read.
        watcher
            .process_raw_event(&provider, event(6, 0, 1))
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
        for (count, root, time) in [(6, 3, 1234), (7, 4, 1234), (7, 3, 1235)] {
            confirm(count, root, time);
            assert!(
                watcher
                    .process_raw_event(&provider, item.clone())
                    .await
                    .is_err()
            );
            assert!(rx.try_recv().is_err());
            assert!(calls.read_q().is_empty());
        }
        let mut wrong_height = item.clone();
        wrong_height.block_number = Some(91);
        let mut missing_hash = item.clone();
        missing_hash.block_hash = None;
        for invalid in [wrong_height, missing_hash, event(8, 2, 4)] {
            assert!(watcher.process_raw_event(&provider, invalid).await.is_err());
            assert!(rx.try_recv().is_err());
        }
        let mut orphan = item.clone();
        orphan.block_hash = Some(B256::ZERO);
        calls.push_success(&block);
        assert!(watcher.process_raw_event(&provider, orphan).await.is_err());
        assert!(rx.try_recv().is_err());
        confirm(7, 3, 1234);
        let logs = watcher
            .filter_events(vec![item.clone(), event(7, 0, 1)])
            .unwrap();
        for log in logs {
            watcher.process_raw_event(&provider, log).await.unwrap();
        }
        watcher.process_raw_event(&provider, item).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [7]);
        assert!(calls.read_q().is_empty());

        let legacy = Log {
            inner: alloy::primitives::Log {
                address: Address::ZERO,
                data: NewInteropRootLegacy {
                    chainId: U256::from(57),
                    blockNumber: U256::from(89),
                    logId: U256::from(1),
                    sides: vec![B256::repeat_byte(1)],
                }
                .encode_log_data(),
            },
            block_number: Some(89),
            block_hash: Some(B256::repeat_byte(89)),
            log_index: Some(0),
            ..Default::default()
        };
        block.header.inner.number = 89;
        block.header.hash = B256::repeat_byte(89);
        watcher.next_id = 0;
        calls.push_success(&block);
        calls.push_success(&Bytes::from(U256::from(1).abi_encode()));
        watcher.process_raw_event(&provider, legacy).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [1]);
        assert!(calls.read_q().is_empty());
    }
}
