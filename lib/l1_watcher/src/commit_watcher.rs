use crate::committed_batch_provider::CommittedBatchProvider;
use crate::watcher::{L1WatcherError, StartResolver};
use crate::{L1WatcherConfig, ProcessL1Event, util};
use alloy::primitives::B256;
use alloy::rpc::types::Log;
use tokio::sync::watch;
use zksync_os_batch_types::DiscoveredCommittedBatch;
use zksync_os_contract_interface::IExecutor::ReportCommittedBatchRangeZKsyncOS;
use zksync_os_contract_interface::ZkChain;
use zksync_os_provider::NodeProvider;
use zksync_os_storage_api::WriteFinality;

/// Watches L1 commit events and advances the committed finality frontier.
///
/// This component reads `ReportCommittedBatchRangeZKsyncOS` events, resolves the committed batch
/// payload from L1 calldata, updates `WriteFinality`, and inserts the discovered batch into
/// `CommittedBatchProvider`.
///
/// Depended on by:
/// - `L1ExecuteWatcher`, which waits on the committed batches this watcher publishes;
/// - `Batcher` and `PriorityTreeManager`, which consume the same committed batch data during
///   startup replay and live operation;
/// - node startup / recovery logic, which relies on the committed frontier stored in finality.
pub struct L1CommitWatcher<Finality> {
    next_batch_number: u64,
    delivered: Option<(u64, B256)>,
    // SL tip used for finality initialization. Used to identify historical events during catch-up.
    l1_block_initial_finality_init_at: u64,
    // Last committed batch as of startup. Historical commits above this value are stale.
    startup_last_committed_batch: u64,
    committed_batch_provider: CommittedBatchProvider,
    finality: Finality,
    commit_submitted_rx: Option<watch::Receiver<u64>>,
}

impl<Finality: WriteFinality> L1CommitWatcher<Finality> {
    #[allow(clippy::too_many_arguments)]
    pub async fn create_watcher(
        config: L1WatcherConfig,
        zk_chain: ZkChain<NodeProvider>,
        committed_batch_provider: CommittedBatchProvider,
        finality: Finality,
        l1_block_initial_finality_init_at: u64,
        commit_submitted_rx: Option<watch::Receiver<u64>>,
    ) -> anyhow::Result<StartResolver<(), Self>> {
        tracing::info!(
            l1_block_initial_finality_init_at,
            config.max_blocks_to_process,
            ?config.poll_interval,
            zk_chain_address = ?zk_chain.address(),
            "initializing L1 commit watcher"
        );

        let provider = zk_chain.provider().clone();
        let address = (*zk_chain.address()).into();

        let max_blocks = config.max_blocks_to_process;
        let resolve_start = move |()| async move {
            let last_committed_batch = finality.get_finality_status().last_committed_batch;
            // The startup sweep in `CommittedBatchProvider` already resolved the live commit
            // block of the committed frontier batch; fall back to an L1 search when it is
            // unavailable (batch 0 at genesis).
            let delivered = committed_batch_provider.commit_anchor(last_committed_batch);
            let last_l1_block = match delivered {
                Some((block, _)) => block,
                None => {
                    util::find_l1_commit_block_by_batch_number(
                        &zk_chain,
                        last_committed_batch,
                        max_blocks,
                    )
                    .await?
                    .0
                }
            };
            tracing::info!(last_committed_batch, last_l1_block, "resolved on L1");

            let processor = Self {
                next_batch_number: last_committed_batch + 1,
                delivered,
                l1_block_initial_finality_init_at,
                startup_last_committed_batch: last_committed_batch,
                committed_batch_provider,
                finality,
                commit_submitted_rx,
            };
            // We start from the last L1 block as it may contain more committed batches apart
            // from the last one.
            Ok((last_l1_block, processor))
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

#[async_trait::async_trait]
impl<Finality: WriteFinality> ProcessL1Event for L1CommitWatcher<Finality> {
    const NAME: &'static str = "block_commit";

    type SolEvent = ReportCommittedBatchRangeZKsyncOS;
    type WatchedEvent = ReportCommittedBatchRangeZKsyncOS;

    fn delivered_block(&self) -> Option<(u64, B256)> {
        self.delivered
    }

    // SYSCOIN: A fork can add a commit to an already scanned empty block, behind this
    // watcher's monotone cursor and without changing the last delivered commit.
    fn anchor_confirmed_scan(&self) -> bool {
        true
    }

    async fn process_event(
        &mut self,
        provider: &NodeProvider,
        report: ReportCommittedBatchRangeZKsyncOS,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        let batch_number = report.batchNumber;
        // Startup-only guard: skip historical commits that are above the startup committed frontier.
        // This handles batches that were committed and reverted before the node started.
        if should_skip_historical_commit(
            self.l1_block_initial_finality_init_at,
            self.startup_last_committed_batch,
            batch_number,
            log.block_number,
        ) {
            tracing::warn!(
                batch_number,
                log_block_number = ?log.block_number,
                l1_block_initial_finality_init_at = self.l1_block_initial_finality_init_at,
                startup_last_committed_batch = self.startup_last_committed_batch,
                "skipping historical committed batch above startup frontier; likely reverted before startup",
            );
        } else if batch_number < self.next_batch_number {
            tracing::debug!(batch_number, "skipping already processed committed batch");
        } else {
            // Fast-fail if this batch was committed by a prior crashed session's pending tx.
            if should_restart_for_unexpected_commit(batch_number, self.commit_submitted_rx.as_ref())
            {
                return Err(L1WatcherError::UnexpectedCommit(batch_number));
            }

            tracing::debug!(batch_number, "discovered committed batch");
            let tx_hash = log.transaction_hash.expect("indexed log without tx hash");
            let l1_block_number = log.block_number.expect("indexed log without block number");
            let l1_block_hash = log.block_hash.expect("indexed log without block hash");
            let zk_chain = ZkChain::new(log.address(), provider.clone());
            let batch_info = util::fetch_committed_batch_data(
                &zk_chain,
                tx_hash,
                l1_block_number,
                l1_block_hash,
                batch_number,
            )
            .await?
            .into_stored();
            let committed_batch = DiscoveredCommittedBatch {
                batch_info,
                block_range: report.firstBlockNumber..=report.lastBlockNumber,
            };

            // SYSCOIN: metadata reads may have crossed a reorg. Check the observed
            // branch before advancing the monotonic frontier or releasing waiters.
            let anchor = checked_commit_block(provider, self.delivered, &log).await?;
            let last_committed_block = committed_batch.last_block_number();
            self.finality.update_finality_status(|finality| {
                assert!(
                    batch_number > finality.last_committed_batch,
                    "non-monotonous committed batch"
                );
                assert!(
                    last_committed_block > finality.last_committed_block,
                    "non-monotonous committed block"
                );
                finality.last_committed_batch = batch_number;
                finality.last_committed_block = last_committed_block;
            });
            self.committed_batch_provider.insert(committed_batch);
            self.delivered = Some(anchor);
        }
        Ok(())
    }
}

async fn checked_commit_block(
    provider: &NodeProvider,
    delivered: Option<(u64, B256)>,
    log: &Log,
) -> Result<(u64, B256), L1WatcherError> {
    let current = log.block_number.zip(log.block_hash).ok_or_else(|| {
        L1WatcherError::Other(anyhow::anyhow!("missing committed block coordinates"))
    })?;
    if let Some(previous) = delivered
        && previous != current
    {
        crate::watcher::require_anchor(provider, previous).await?;
    }
    crate::watcher::require_anchor(provider, current).await?;
    Ok(current)
}

/// Returns true if the commit event is for a batch that this session's pipeline has not yet
/// submitted to L1 — indicating a pending tx from a prior crashed session just landed.
fn should_restart_for_unexpected_commit(
    batch_number: u64,
    commit_submitted_rx: Option<&watch::Receiver<u64>>,
) -> bool {
    commit_submitted_rx.is_some_and(|rx| batch_number > *rx.borrow())
}

/// Returns true if the commit event belongs to startup catch-up range and is above the startup
/// committed frontier.
fn should_skip_historical_commit(
    l1_block_initial_finality_init_at: u64,
    startup_last_committed_batch: u64,
    batch_number: u64,
    log_block_number: Option<u64>,
) -> bool {
    log_block_number.is_some_and(|log_block_number| {
        log_block_number <= l1_block_initial_finality_init_at
            && batch_number > startup_last_committed_batch
    })
}

#[cfg(test)]
mod tests {
    #[derive(Clone)]
    struct NoFinality;

    impl zksync_os_storage_api::ReadFinality for NoFinality {
        fn get_finality_status(&self) -> zksync_os_storage_api::FinalityStatus {
            unreachable!("an empty commit window does not update finality")
        }

        fn subscribe(&self) -> tokio::sync::watch::Receiver<zksync_os_storage_api::FinalityStatus> {
            unreachable!("an empty commit window does not subscribe to finality")
        }
    }

    impl zksync_os_storage_api::WriteFinality for NoFinality {
        fn update_finality_status(
            &self,
            _f: impl FnOnce(&mut zksync_os_storage_api::FinalityStatus),
        ) {
            unreachable!("an empty commit window does not update finality")
        }
    }

    #[tokio::test]
    async fn empty_confirmed_commit_window_detects_replacement_before_next_commit() {
        use super::*;
        use crate::watcher::L1Watcher;
        use alloy::network::EthereumWallet;
        use alloy::primitives::{Address, B256};
        use alloy::providers::ProviderBuilder;
        use alloy::rpc::types::{Block, Log};
        use alloy::transports::mock::Asserter;
        use std::time::Duration;

        let calls = Asserter::new();
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(calls.clone()),
        )
        .await
        .unwrap();
        let config = L1WatcherConfig {
            max_blocks_to_process: 5,
            confirmations: 2,
            poll_interval: Duration::from_secs(1),
            finalized_poll_interval: Duration::from_secs(1),
            logs_cache_capacity: 0,
        };
        let chain = ZkChain::new(Address::ZERO, provider.clone());
        let processor = L1CommitWatcher {
            next_batch_number: 7,
            delivered: None,
            l1_block_initial_finality_init_at: 99,
            startup_last_committed_batch: 6,
            committed_batch_provider: CommittedBatchProvider::empty_for_tests(chain),
            finality: NoFinality,
            commit_submitted_rx: None,
        };
        let mut scan =
            L1Watcher::new_confirmed(config, provider, Address::ZERO.into(), 100, None, processor);
        let block = |hash| {
            let mut b: Block = Default::default();
            b.header.inner.number = 100;
            b.header.hash = hash;
            b
        };
        let old = B256::repeat_byte(10);
        let replacement = B256::repeat_byte(11);
        calls.push_success(&block(old));
        calls.push_success(&Vec::<Log>::new());
        calls.push_success(&block(old));
        calls.push_success(&block(old));
        scan.poll(100, None, true).await.unwrap();
        assert!(calls.read_q().is_empty());

        scan.poll(100, None, true).await.unwrap();
        assert!(calls.read_q().is_empty());

        // SYSCOIN: With no higher commit, the old cursor would otherwise stay past block 100.
        calls.push_success(&block(replacement));
        assert!(
            scan.poll(100, None, false)
                .await
                .unwrap_err()
                .to_string()
                .contains("reconcile before restart")
        );
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn verify_both_commit_blocks_before_advancing_finality() {
        use super::checked_commit_block;
        use alloy::network::EthereumWallet;
        use alloy::primitives::B256;
        use alloy::providers::ProviderBuilder;
        use alloy::rpc::types::{Block, Log};
        use alloy::transports::mock::Asserter;
        use zksync_os_provider::NodeProvider;
        let calls = Asserter::new();
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(calls.clone()),
        )
        .await
        .unwrap();
        let block = |number, hash| {
            let mut b: Block = Default::default();
            b.header.inner.number = number;
            b.header.hash = hash;
            b
        };
        let first = B256::repeat_byte(7);
        let second = B256::repeat_byte(10);
        let prev = Some((7, first));
        let log = Log {
            block_number: Some(10),
            block_hash: Some(second),
            ..Default::default()
        };
        calls.push_success(&block(7, first));
        calls.push_success(&block(10, second));
        assert_eq!(
            checked_commit_block(&provider, prev, &log).await.unwrap(),
            (10, second)
        );
        calls.push_success(&block(7, B256::ZERO));
        assert!(checked_commit_block(&provider, prev, &log).await.is_err());
        calls.push_success(&block(7, first));
        calls.push_success(&block(10, B256::ZERO));
        assert!(checked_commit_block(&provider, prev, &log).await.is_err());
        calls.push_success(&block(10, second));
        assert!(
            checked_commit_block(&provider, Some((10, second)), &log)
                .await
                .is_ok()
        );
        assert!(
            checked_commit_block(&provider, prev, &Log::default())
                .await
                .is_err()
        );
        assert!(calls.read_q().is_empty());
    }

    use super::should_restart_for_unexpected_commit;
    use super::should_skip_historical_commit;
    use tokio::sync::watch;

    #[test]
    fn skips_historical_batch_above_startup_frontier() {
        assert!(should_skip_historical_commit(100, 10, 11, Some(99)));
        assert!(should_skip_historical_commit(100, 10, 11, Some(100)));
    }

    #[test]
    fn does_not_skip_batch_after_startup_block() {
        assert!(!should_skip_historical_commit(100, 10, 11, Some(101)));
    }

    #[test]
    fn does_not_skip_batch_within_startup_committed_frontier() {
        assert!(!should_skip_historical_commit(100, 10, 10, Some(50)));
        assert!(!should_skip_historical_commit(100, 10, 9, Some(50)));
    }

    #[test]
    fn does_not_skip_when_log_has_no_block_number() {
        assert!(!should_skip_historical_commit(100, 10, 11, None));
    }

    #[test]
    fn restarts_when_batch_exceeds_submitted() {
        let (_tx, rx) = watch::channel(5u64);
        assert!(should_restart_for_unexpected_commit(6, Some(&rx)));
    }

    #[test]
    fn no_restart_when_batch_equals_submitted() {
        let (_tx, rx) = watch::channel(5u64);
        assert!(!should_restart_for_unexpected_commit(5, Some(&rx)));
    }

    #[test]
    fn no_restart_when_batch_below_submitted() {
        let (_tx, rx) = watch::channel(5u64);
        assert!(!should_restart_for_unexpected_commit(4, Some(&rx)));
    }

    #[test]
    fn no_restart_when_rx_is_none() {
        assert!(!should_restart_for_unexpected_commit(100, None));
    }

    #[test]
    fn no_restart_after_pipeline_updates_submitted() {
        let (tx, rx) = watch::channel(5u64);
        tx.send(6).unwrap();
        assert!(!should_restart_for_unexpected_commit(6, Some(&rx)));
    }
}
