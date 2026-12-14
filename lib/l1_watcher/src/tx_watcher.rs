use crate::watcher::{L1WatcherError, StartResolver};
use crate::{EventSink, L1WatcherConfig, ProcessL1Event, util};
use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::BlockNumber;
use alloy::rpc::types::Log;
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

        let resolve_start = move |next_l1_priority_id: u64| async move {
            let next_l1_block =
                find_l1_block_by_priority_id(&zk_chain, next_l1_priority_id).await?;
            tracing::info!(next_l1_block, "resolved on L1");
            let processor = Self {
                next_l1_priority_id,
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

// SYSCOIN: A restart scan includes the block containing the previous priority ID.
// Replaying that prefix is expected, but jumping over a new ID breaks FIFO execution.
fn is_next_priority(next: u64, id: u64) -> Result<bool, L1WatcherError> {
    if id > next {
        return Err(L1WatcherError::Other(anyhow::anyhow!(
            "missing priority transaction {next}, received {id}"
        )));
    }
    Ok(id == next)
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
        _provider: &NodeProvider,
        tx: L1PriorityEnvelope,
        _log: Log,
    ) -> Result<(), L1WatcherError> {
        if !is_next_priority(self.next_l1_priority_id, tx.priority_id())? {
            tracing::debug!(
                priority_id = tx.priority_id(),
                hash = ?tx.hash(),
                "skipping already processed priority transaction",
            );
        } else {
            if let Some(total_priority_ops) = self.cached_total_priority_ops_resp
                && total_priority_ops > tx.priority_id()
            {
                // tx is visible at the latest L1 block, we can proceed with inserting it to subpool
            } else {
                tracing::debug!(
                    priority_id = tx.priority_id(),
                    hash = ?tx.hash(),
                    "waiting for tx to be visible at the latest L1 block"
                );
                let mut timer = tokio::time::interval(Duration::from_secs(10));
                loop {
                    timer.tick().await;
                    let total_priority_ops = self
                        .zk_chain
                        .get_total_priority_txs_at_block(BlockId::Number(BlockNumberOrTag::Latest))
                        .await?;
                    self.cached_total_priority_ops_resp = Some(total_priority_ops);
                    if total_priority_ops > tx.priority_id() {
                        break;
                    }
                }
            };
            self.next_l1_priority_id = tx.priority_id() + 1;
            tracing::debug!(
                priority_id = tx.priority_id(),
                hash = ?tx.hash(),
                "sending new priority transaction for processing",
            );
            self.sink.push(Arc::new(tx)).await;
        }
        Ok(())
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
    fn priority_scan_accepts_restart_overlap_but_never_skips_a_gap() {
        assert!(!is_next_priority(2, 1).unwrap());
        assert!(is_next_priority(2, 2).unwrap());
        assert!(is_next_priority(2, 3).is_err());
    }
}
