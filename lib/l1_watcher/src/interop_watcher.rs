//! L1 `MessageRoot` event ingestion for interop-root system transactions.
//!
//! Each `NewInteropRoot` carries a shared root that chains must import before they can verify
//! cross-chain proofs against it. This watcher resumes near the persisted interop cursor, drops
//! roots that were already imported, and forwards new roots to the mempool sink.

use alloy::primitives::ruint::FromUintError;
use alloy::rpc::types::{Log, Topic};
use alloy::sol_types::SolEvent;
use anyhow::Context;
use std::collections::BTreeMap;
use zksync_os_contract_interface::Bridgehub;
use zksync_os_contract_interface::IMessageRoot::NewInteropRoot;
use zksync_os_contract_interface::IMessageRootLegacy::NewInteropRoot as NewInteropRootLegacy;
use zksync_os_contract_interface::InteropRoot;
use zksync_os_provider::NodeProvider;
use zksync_os_types::IndexedInteropRoot;

use crate::util::find_l1_block_by_interop_root_id;
use crate::watcher::{L1WatcherError, StartResolver};
use crate::{EventSink, L1WatcherConfig, ProcessRawEvents};

/// Decodes confirmed `NewInteropRoot` logs for the shared [`L1Watcher`](crate::L1Watcher).
pub struct InteropWatcher {
    starting_interop_root_id: u64,
    sink: Box<dyn EventSink<IndexedInteropRoot>>,
}

impl InteropWatcher {
    /// Creates a resolver so startup can derive the scan block from the replayed interop cursor.
    ///
    /// The resolver resumes at the block containing the cursor, rather than the following block,
    /// so that later roots emitted in the same block are not skipped.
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
            let processor = Self {
                starting_interop_root_id,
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
        _provider: &NodeProvider,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        let (log_id, interop_root) = decode_new_interop_root(&log)?;
        let log_id: u64 = log_id
            .try_into()
            .map_err(|e: FromUintError<u64>| L1WatcherError::Other(e.into()))?;

        if log.inner.topics().first() == Some(&NewInteropRoot::SIGNATURE_HASH)
            && (interop_root.timestamp.is_zero()
                || interop_root.sides.len() != 1
                || interop_root.sides[0].is_zero())
        {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "invalid timestamped MessageRoot event for log {log_id}"
            )));
        }

        // Because startup rescans the block containing the cursor, only that first scanned L1 block
        // can contain roots that were already imported.
        if log_id < self.starting_interop_root_id {
            tracing::debug!(
                log_id,
                starting_interop_root_id = self.starting_interop_root_id,
                "skipping interop root event before starting id",
            );
            return Ok(());
        }
        self.sink
            .push(IndexedInteropRoot {
                log_id,
                root: interop_root,
            })
            .await;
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
}
