use crate::watcher::{L1WatcherError, StartResolver, require_anchor};
use crate::{CommittedBatchProvider, L1WatcherConfig, ProcessL1Event, util};
use alloy::primitives::B256;
use alloy::providers::Provider;
use alloy::rpc::types::Log;
use std::sync::Arc;
use std::time::Duration;
use zksync_os_contract_interface::IExecutor::BlockExecution;
use zksync_os_contract_interface::ZkChain;
use zksync_os_provider::NodeProvider;
use zksync_os_storage_api::{ReadBatch, WriteFinality};
use zksync_os_types::ProtocolSemanticVersion;

/// Watches L1 execution events and advances the executed finality frontier.
///
/// This component reads `BlockExecution` events, waits until the corresponding committed batch is
/// available in `CommittedBatchProvider`, and then updates `WriteFinality` with the latest
/// executed batch / block numbers.
///
/// Depends on `CommittedBatchProvider` to resolve the executed batch back to its committed block range;
///
/// Depended on by:
/// - `PriorityTreeManager`, which replays and caches priority operations up to the executed
///   frontier;
/// - startup / replay code that reads executed finality to decide where block processing resumes;
/// - RPC-facing storage initialization, which uses executed progress as part of node recovery.
pub struct L1ExecuteWatcher<Finality> {
    inner: ExecuteWatcherState<Finality>,
}

pub struct L1FinalizedExecuteWatcher<Finality> {
    inner: ExecuteWatcherState<Finality>,
    history: Arc<dyn ReadBatch>,
}

struct ExecuteWatcherState<Finality> {
    next_batch_number: u64,
    committed_batch_provider: CommittedBatchProvider,
    finality: Finality,
}

const CONFIRMED_EXECUTION_WAIT_RECHECK_INTERVAL: Duration = Duration::from_secs(5);

impl<Finality: WriteFinality> L1ExecuteWatcher<Finality> {
    pub async fn create_watcher(
        config: L1WatcherConfig,
        zk_chain: ZkChain<NodeProvider>,
        committed_batch_provider: CommittedBatchProvider,
        finality: Finality,
    ) -> anyhow::Result<StartResolver<(), Self>> {
        tracing::info!(
            config.max_blocks_to_process,
            ?config.poll_interval,
            zk_chain_address = ?zk_chain.address(),
            "initializing L1 execute watcher"
        );

        let provider = zk_chain.provider().clone();
        let address = (*zk_chain.address()).into();

        let resolve_start = move |()| async move {
            let current_l1_block = zk_chain.provider().get_block_number().await?;
            let last_executed_batch = finality.get_finality_status().last_executed_batch;
            let last_l1_block =
                util::find_l1_execute_block_by_batch_number(&zk_chain, last_executed_batch).await?;
            tracing::info!(
                current_l1_block,
                last_executed_batch,
                last_l1_block,
                "resolved on L1"
            );

            let processor = Self {
                inner: ExecuteWatcherState {
                    next_batch_number: last_executed_batch + 1,
                    committed_batch_provider,
                    finality,
                },
            };
            // We start from the last L1 block as it may contain more executed batches apart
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

impl<Finality: WriteFinality> L1FinalizedExecuteWatcher<Finality> {
    pub async fn create_finalized_watcher(
        config: L1WatcherConfig,
        zk_chain: ZkChain<NodeProvider>,
        committed_batch_provider: CommittedBatchProvider,
        finality: Finality,
        history: Arc<dyn ReadBatch>,
    ) -> anyhow::Result<StartResolver<(), Self>> {
        tracing::info!(
            config.max_blocks_to_process,
            ?config.poll_interval,
            zk_chain_address = ?zk_chain.address(),
            "initializing finalized L1 execute watcher"
        );

        let provider = zk_chain.provider().clone();
        let address = (*zk_chain.address()).into();

        let resolve_start = move |()| async move {
            let current_l1_block = zk_chain.provider().get_block_number().await?;
            let last_finalized_executed_batch =
                finality.get_finality_status().last_finalized_executed_batch;
            let last_l1_block = util::find_l1_execute_block_by_batch_number(
                &zk_chain,
                last_finalized_executed_batch,
            )
            .await?;
            tracing::info!(
                current_l1_block,
                last_finalized_executed_batch,
                last_l1_block,
                "resolved on L1"
            );

            let processor = Self {
                inner: ExecuteWatcherState {
                    next_batch_number: last_finalized_executed_batch + 1,
                    committed_batch_provider,
                    finality,
                },
                history,
            };
            Ok((last_l1_block, processor))
        };

        Ok(StartResolver::new_finalized(
            config,
            provider,
            address,
            None,
            resolve_start,
        ))
    }
}

impl<Finality: WriteFinality> ExecuteWatcherState<Finality> {
    async fn process_execution(
        &mut self,
        batch_execute: BlockExecution,
        update_finality: impl FnOnce(&Finality, u64, u64),
        frontier: &'static str,
        confirmed_anchor: Option<(&NodeProvider, (u64, B256))>,
    ) -> Result<(), L1WatcherError> {
        let batch_number = batch_execute.batchNumber.to::<u64>();
        let batch_hash = batch_execute.batchHash;
        let batch_commitment = batch_execute.commitment;
        if batch_number < self.next_batch_number {
            tracing::debug!(
                batch_number,
                ?batch_hash,
                ?batch_commitment,
                frontier,
                "skipping already processed executed batch",
            );
        } else {
            let wait = self.committed_batch_provider.wait_for_batch(batch_number);
            let discovered_batch = match confirmed_anchor {
                Some((provider, anchor)) => {
                    wait_for_canonical_execution(
                        provider,
                        anchor,
                        wait,
                        CONFIRMED_EXECUTION_WAIT_RECHECK_INTERVAL,
                    )
                    .await?
                }
                None => wait.await,
            };
            let last_executed_block = discovered_batch.last_block_number();
            update_finality(&self.finality, batch_number, last_executed_block);
            tracing::info!(
                "discovered executed batch {batch_number}, hash {batch_hash:?}, commitment {batch_commitment:?},\
                last_executed_block {last_executed_block}, frontier {frontier}",
            );
        }
        Ok(())
    }
}

async fn wait_for_canonical_execution<T>(
    provider: &NodeProvider,
    anchor: (u64, B256),
    wait: impl Future<Output = T>,
    recheck_interval: Duration,
) -> Result<T, L1WatcherError> {
    let mut wait = std::pin::pin!(wait);
    // SYSCOIN: A replaced execution can wait forever for a commit that no longer exists.
    // Check while waiting, and before publishing the ordinary executed frontier.
    let mut recheck = tokio::time::interval_at(
        tokio::time::Instant::now() + recheck_interval,
        recheck_interval,
    );
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            batch = &mut wait => {
                require_anchor(provider, anchor).await?;
                return Ok(batch);
            }
            _ = recheck.tick() => require_anchor(provider, anchor).await?,
        }
    }
}

fn update_executed_finality<Finality: WriteFinality>(
    finality: &Finality,
    batch_number: u64,
    last_executed_block: u64,
) {
    finality.update_finality_status(|finality| {
        assert!(
            batch_number > finality.last_executed_batch,
            "non-monotonous executed batch"
        );
        assert!(
            last_executed_block > finality.last_executed_block,
            "non-monotonous executed block"
        );
        finality.last_executed_batch = batch_number;
        finality.last_executed_block = last_executed_block;
    });
}

fn update_finalized_executed_finality<Finality: WriteFinality>(
    finality: &Finality,
    batch_number: u64,
    last_executed_block: u64,
) {
    finality.update_finality_status(|finality| {
        assert!(
            batch_number > finality.last_finalized_executed_batch,
            "non-monotonous finalized executed batch"
        );
        assert!(
            last_executed_block > finality.last_finalized_executed_block,
            "non-monotonous finalized executed block"
        );
        finality.last_finalized_executed_batch = batch_number;
        finality.last_finalized_executed_block = last_executed_block;
    });
}

#[async_trait::async_trait]
impl<Finality: WriteFinality> ProcessL1Event for L1ExecuteWatcher<Finality> {
    const NAME: &'static str = "block_execution";

    type SolEvent = BlockExecution;
    type WatchedEvent = BlockExecution;

    fn anchor_confirmed_scan(&self) -> bool {
        true
    }

    async fn process_event(
        &mut self,
        provider: &NodeProvider,
        batch_execute: BlockExecution,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        let anchor = log.block_number.zip(log.block_hash).ok_or_else(|| {
            L1WatcherError::Other(anyhow::anyhow!("execution log has no mined block hash"))
        })?;
        self.inner
            .process_execution(
                batch_execute,
                update_executed_finality,
                "normal",
                Some((provider, anchor)),
            )
            .await
    }
}

#[async_trait::async_trait]
impl<Finality: WriteFinality> ProcessL1Event for L1FinalizedExecuteWatcher<Finality> {
    const NAME: &'static str = "finalized_block_execution";

    type SolEvent = BlockExecution;
    type WatchedEvent = BlockExecution;

    async fn process_event(
        &mut self,
        provider: &NodeProvider,
        batch_execute: BlockExecution,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        let number = batch_execute.batchNumber.to::<u64>();
        if number < self.inner.next_batch_number {
            return Ok(());
        }
        let height = log
            .block_number
            .expect("indexed execute log without height");
        let diamond = ZkChain::new(log.address(), provider.clone());
        let strict = provider.requires_finalized_tag();
        let block_id = if strict {
            alloy::eips::BlockId::hash_canonical(
                log.block_hash.expect("indexed log without block hash"),
            )
        } else {
            height.into()
        };
        let version =
            ProtocolSemanticVersion::try_from(diamond.get_raw_protocol_version(block_id).await?)
                .map_err(|e| L1WatcherError::Other(e.into()))?;
        if strict && version < ProtocolSemanticVersion::new(0, 30, 0) {
            // Historical v29 contracts did not report an executed L2 block range.
            return Ok(());
        }
        if strict || version >= ProtocolSemanticVersion::new(0, 33, 0) {
            // The durable watcher reconstructs each canonical commit once in forward order,
            // including when many executions arrive together after a long proving backlog.
            let batch = loop {
                if let Some(batch) = self
                    .history
                    .get_batch_by_number(number)
                    .map_err(L1WatcherError::Other)?
                {
                    break batch;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            if provider.requires_finalized_tag()
                && (batch.execute_sl_block_number != Some(height)
                    || batch.execute_sl_block_hash != log.block_hash)
            {
                return Err(L1WatcherError::Other(anyhow::anyhow!(
                    "execution anchor for batch {number} disagrees with the certified index"
                )));
            }
            util::validate_execution_event(&batch, &batch_execute)
                .map_err(L1WatcherError::Other)?;
            update_finalized_executed_finality(
                &self.inner.finality,
                number,
                batch.last_block_number(),
            );
            return Ok(());
        }
        self.inner
            .process_execution(
                batch_execute,
                update_finalized_executed_finality,
                "finalized",
                None,
            )
            .await
    }
}

#[cfg(test)]
mod confirmed_scan_tests {
    use super::*;
    use alloy::network::EthereumWallet;
    use alloy::providers::ProviderBuilder;
    use alloy::transports::mock::Asserter;

    #[tokio::test]
    async fn execution_wait_rechecks_log_before_advancing_frontier() {
        let calls = Asserter::new();
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(calls.clone()),
        )
        .await
        .unwrap();
        let (ready, pending) = tokio::sync::oneshot::channel::<u64>();
        let old = B256::repeat_byte(10);
        let replacement = B256::repeat_byte(11);
        let wait = wait_for_canonical_execution(
            &provider,
            (100, old),
            async { pending.await.expect("batch arrived") },
            Duration::from_secs(5),
        );
        tokio::pin!(wait);
        assert!(matches!(
            futures::poll!(wait.as_mut()),
            std::task::Poll::Pending
        ));
        let mut block: alloy::rpc::types::Block = Default::default();
        block.header.inner.number = 100;
        block.header.hash = replacement;
        calls.push_success(&block);
        ready.send(7).unwrap();
        assert!(
            wait.await
                .unwrap_err()
                .to_string()
                .contains("reconcile before restart")
        );
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn orphaned_execution_fails_while_commit_is_still_missing() {
        let calls = Asserter::new();
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(calls.clone()),
        )
        .await
        .unwrap();
        let mut replacement: alloy::rpc::types::Block = Default::default();
        replacement.header.inner.number = 100;
        replacement.header.hash = B256::repeat_byte(11);
        calls.push_success(&replacement);

        let error = tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_canonical_execution(
                &provider,
                (100, B256::repeat_byte(10)),
                std::future::pending::<u64>(),
                Duration::from_millis(10),
            ),
        )
        .await
        .expect("periodic canonical check must finish")
        .unwrap_err();
        assert!(error.to_string().contains("reconcile before restart"));
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn ready_commit_only_checks_anchor_once() {
        let calls = Asserter::new();
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(calls.clone()),
        )
        .await
        .unwrap();
        let mut canonical: alloy::rpc::types::Block = Default::default();
        canonical.header.inner.number = 100;
        canonical.header.hash = B256::repeat_byte(10);
        calls.push_success(&canonical);
        let batch = wait_for_canonical_execution(
            &provider,
            (100, canonical.header.hash),
            async { 7u64 },
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(batch, 7);
        assert!(calls.read_q().is_empty());
    }
}
