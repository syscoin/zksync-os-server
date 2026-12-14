use crate::watcher::{L1WatcherError, StartResolver};
use crate::{EventSink, L1WatcherConfig, ProcessL1Event, util};
use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::BlockNumber;
use alloy::rpc::types::{Filter, Log};
use alloy::sol_types::SolEvent;
use std::sync::Arc;
use std::time::Duration;
use zksync_os_contract_interface::IMailbox::NewPriorityRequest;
use zksync_os_contract_interface::ZkChain;
use zksync_os_provider::NodeProvider;
use zksync_os_types::L1PriorityEnvelope;

/// Watches L1 priority transaction events and feeds them into the L1 transaction subpool.
///
/// This component reads `NewPriorityRequest` events from the L1 mailbox, waits until the same
/// priority request is visible at the latest L1 block, and then inserts the corresponding
/// `L1PriorityEnvelope` into its sink.
pub struct L1TxWatcher {
    next_l1_priority_id: u64,
    next_position: (BlockNumber, u64),
    max_blocks: u64,
    zk_chain: ZkChain<NodeProvider>,
    cached_total_priority_ops_resp: Option<u64>,
    sink: Box<dyn EventSink<Arc<L1PriorityEnvelope>>>,
}

impl L1TxWatcher {
    pub async fn create_watcher(
        config: L1WatcherConfig,
        zk_chain: ZkChain<NodeProvider>,
        sink: impl EventSink<Arc<L1PriorityEnvelope>>,
    ) -> anyhow::Result<StartResolver<u64, Self>> {
        tracing::info!(
            config.max_blocks_to_process,
            ?config.poll_interval,
            zk_chain_address = ?zk_chain.address(),
            "initializing L1 transaction watcher"
        );

        let provider = zk_chain.provider().clone();
        let address = (*zk_chain.address()).into();

        let max_blocks = config.max_blocks_to_process.max(1);
        let resolve_start = move |next_l1_priority_id: u64| async move {
            let next_l1_block =
                find_l1_block_by_priority_id(&zk_chain, next_l1_priority_id).await?;
            tracing::info!(next_l1_block, "resolved on L1");
            let processor = Self {
                next_l1_priority_id,
                next_position: (next_l1_block, 0),
                max_blocks,
                zk_chain,
                cached_total_priority_ops_resp: None,
                sink: Box::new(sink),
            };
            Ok((next_l1_block, processor))
        };

        Ok(StartResolver::new(
            config,
            provider,
            address,
            None,
            resolve_start,
        ))
    }
}

async fn find_l1_block_by_priority_id(
    zk_chain: &ZkChain<NodeProvider>,
    next_l1_priority_id: u64,
) -> anyhow::Result<BlockNumber> {
    let deployment_block = zk_chain.deployment_block().await?;
    util::find_l1_block_by_predicate(
        zk_chain.provider(),
        deployment_block,
        move |block| async move {
            let res = zk_chain
                .get_total_priority_txs_at_block(block.into())
                .await?;
            Ok(res >= next_l1_priority_id)
        },
    )
    .await
}

fn position(log: &Log) -> Result<(BlockNumber, u64), L1WatcherError> {
    log.block_number
        .zip(log.log_index)
        .ok_or_else(|| L1WatcherError::Other(anyhow::anyhow!("unmined priority log")))
}

fn trigger_present(logs: &[Log], trigger: &Log) -> Result<bool, L1WatcherError> {
    let seen = logs
        .iter()
        .find(|log| log.block_number == trigger.block_number && log.log_index == trigger.log_index);
    if let Some(log) = seen
        && log != trigger
    {
        return Err(L1WatcherError::Other(anyhow::anyhow!(
            "priority trigger changed during recovery"
        )));
    }
    Ok(seen.is_some())
}

impl L1TxWatcher {
    // SYSCOIN: The missing ID may be in a window that already returned an incomplete
    // or empty response. Only a successfully delivered request is a safe lower bound.
    async fn recover_gap(
        &mut self,
        provider: &NodeProvider,
        trigger: &Log,
        target: u64,
    ) -> Result<(), L1WatcherError> {
        let stop = position(trigger)?;
        if stop < self.next_position {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "priority gap behind the delivered prefix"
            )));
        }
        let mut delay = Duration::from_millis(200);
        loop {
            let missing = self.next_l1_priority_id;
            let mut from = self.next_position.0;
            if missing == target {
                from = stop.0;
            } else if stop.0.saturating_sub(from) >= self.max_blocks {
                // Bound historical lookups after long idle periods by the observed trigger.
                let chain = &self.zk_chain;
                from = util::find_first_true_block(from, stop.0, |block| async move {
                    Ok(chain.get_total_priority_txs_at_block(block.into()).await? > missing)
                })
                .await
                .map_err(L1WatcherError::Other)?;
            }
            let to = stop.0.min(from.saturating_add(self.max_blocks - 1));
            let filter = Filter::new()
                .address(*self.zk_chain.address())
                .event_signature(NewPriorityRequest::SIGNATURE_HASH)
                .from_block(from)
                .to_block(to);
            let logs = match provider.uncached_mined_logs(&filter).await {
                Ok(logs) => Self::order_events(logs)?,
                Err(err)
                    if err.as_transport_err().is_some_and(|e| e.is_retry_err())
                        || err.as_error_resp().is_some_and(|e| e.is_retry_err()) =>
                {
                    Vec::new()
                }
                Err(err) => return Err(err.into()),
            };
            let still_present = trigger_present(&logs, trigger)?;
            for log in logs {
                let pos = position(&log)?;
                if pos >= stop {
                    break;
                }
                let event = NewPriorityRequest::decode_log(&log.inner)?.data;
                let tx = L1PriorityEnvelope::try_from(event)
                    .map_err(|e| L1WatcherError::Convert(e.into()))?;
                if tx.priority_id() > self.next_l1_priority_id {
                    break;
                }
                if tx.priority_id() == target {
                    return Err(L1WatcherError::Other(anyhow::anyhow!(
                        "duplicate priority trigger"
                    )));
                }
                self.enqueue(tx, pos).await?;
            }
            if still_present && self.next_l1_priority_id == target {
                return Ok(());
            }
            if self.next_l1_priority_id == missing {
                tracing::warn!(missing, target, from, to, ?delay, "priority gap");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        }
    }

    async fn enqueue(
        &mut self,
        tx: L1PriorityEnvelope,
        pos: (BlockNumber, u64),
    ) -> Result<(), L1WatcherError> {
        let id = tx.priority_id();
        if id < self.next_l1_priority_id {
            return Ok(());
        }
        if id != self.next_l1_priority_id
            || pos < self.next_position
            || id == u64::MAX
            || pos.1 == u64::MAX
        {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "out-of-order priority transaction {id} at {pos:?}"
            )));
        }
        while self
            .cached_total_priority_ops_resp
            .is_none_or(|total| total <= id)
        {
            let total = self
                .zk_chain
                .get_total_priority_txs_at_block(BlockId::Number(BlockNumberOrTag::Latest))
                .await?;
            self.cached_total_priority_ops_resp = Some(total);
            if total <= id {
                tracing::debug!(priority_id = id, hash = ?tx.hash(), "waiting for tx to be visible at the latest L1 block");
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
        tracing::debug!(priority_id = id, hash = ?tx.hash(), "sending new priority transaction for processing");
        self.sink.push(Arc::new(tx)).await;
        self.next_l1_priority_id = id + 1;
        self.next_position = (pos.0, pos.1 + 1);
        Ok(())
    }
}

#[async_trait::async_trait]
impl ProcessL1Event for L1TxWatcher {
    const NAME: &'static str = "priority_tx";

    type SolEvent = NewPriorityRequest;
    type WatchedEvent = L1PriorityEnvelope;

    fn order_events(logs: Vec<Log>) -> Result<Vec<Log>, L1WatcherError> {
        crate::traits::ordered_mined_logs(logs)
    }

    async fn process_event(
        &mut self,
        provider: &NodeProvider,
        tx: L1PriorityEnvelope,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        if tx.priority_id() > self.next_l1_priority_id {
            self.recover_gap(provider, &log, tx.priority_id()).await?;
        }
        self.enqueue(tx, position(&log)?).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_scan_uses_mined_order_across_and_within_blocks() {
        let log = |block, index| Log {
            block_number: Some(block),
            log_index: Some(index),
            ..Log::default()
        };
        let ordered = vec![log(10, 2), log(10, 5), log(11, 2)];
        let shuffled = ordered.iter().rev().cloned().collect();
        assert_eq!(L1TxWatcher::order_events(shuffled).unwrap(), ordered);
        assert!(L1TxWatcher::order_events(vec![log(10, 2), log(10, 2)]).is_err());
        assert!(L1TxWatcher::order_events(vec![Log::default()]).is_err());
    }

    #[test]
    fn recovery_requires_the_same_trigger_even_after_the_gap_closes() {
        let trigger = Log {
            block_number: Some(12),
            log_index: Some(3),
            ..Log::default()
        };
        assert!(!trigger_present(&[], &trigger).unwrap());
        assert!(trigger_present(std::slice::from_ref(&trigger), &trigger).unwrap());
        let changed = Log {
            block_hash: Some(alloy::primitives::B256::ZERO),
            ..trigger.clone()
        };
        assert!(trigger_present(&[changed], &trigger).is_err());
    }

    #[async_trait::async_trait]
    impl EventSink<Arc<L1PriorityEnvelope>> for std::sync::mpsc::Sender<u64> {
        async fn push(&mut self, item: Arc<L1PriorityEnvelope>) {
            self.send(item.priority_id()).unwrap();
        }
    }

    #[tokio::test]
    async fn retry_priority_gap_without_skipping_or_repeating_the_prefix() {
        use crate::ProcessRawEvents;
        use alloy::network::EthereumWallet;
        use alloy::primitives::{Address, B256, U256, keccak256};
        use alloy::providers::ProviderBuilder;
        use alloy::sol_types::SolValue;
        use alloy::transports::mock::Asserter;
        use zksync_os_contract_interface::L2CanonicalTransaction;

        let priority = |id: u64| {
            let zero = U256::ZERO;
            let transaction = L2CanonicalTransaction {
                txType: U256::from(127),
                from: zero,
                to: zero,
                gasLimit: U256::from(200_000),
                gasPerPubdataByteLimit: U256::from(800),
                maxFeePerGas: zero,
                maxPriorityFeePerGas: zero,
                paymaster: zero,
                nonce: U256::from(id),
                value: zero,
                reserved: [zero; 4],
                data: Default::default(),
                signature: Default::default(),
                factoryDeps: vec![],
                paymasterInput: Default::default(),
                reservedDynamic: Default::default(),
            };
            let event = NewPriorityRequest {
                txId: transaction.nonce,
                txHash: keccak256(transaction.abi_encode()),
                expirationTimestamp: 0,
                transaction,
                factoryDeps: vec![],
            };
            let block = if id < 3 { 9 } else { 10 };
            Log {
                inner: alloy::primitives::Log {
                    address: Address::ZERO,
                    data: event.encode_log_data(),
                },
                block_number: Some(block),
                block_hash: Some(B256::repeat_byte(block as u8)),
                log_index: Some(id),
                ..Log::default()
            }
        };
        let mock = Asserter::new();
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(mock.clone()),
        )
        .await
        .unwrap();
        let (sink, rx) = std::sync::mpsc::channel::<u64>();
        let mut watcher = L1TxWatcher {
            next_l1_priority_id: 2,
            next_position: (9, 0),
            max_blocks: 5,
            zk_chain: ZkChain::new(Address::ZERO, provider.clone()),
            cached_total_priority_ops_resp: Some(5),
            sink: Box::new(sink),
        };
        // The first read still omits ID 2. The second stops at ID 2, and the third
        // includes both the restart overlap and the already delivered prefix.
        mock.push_success(&[priority(3), priority(4)]);
        mock.push_success(&[priority(4), priority(2)]);
        mock.push_success(&[priority(4), priority(1), priority(3), priority(2)]);
        watcher
            .process_raw_event(&provider, priority(4))
            .await
            .unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [2, 3, 4]);
        assert_eq!(watcher.next_l1_priority_id, 5);
        assert!(mock.read_q().is_empty());
    }
}
