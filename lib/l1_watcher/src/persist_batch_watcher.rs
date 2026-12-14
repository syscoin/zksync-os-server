use crate::traits::ProcessRawEvents;
use crate::watcher::{L1WatcherError, StartResolver};
use crate::{L1WatcherConfig, util};
use alloy::eips::BlockId;
use alloy::providers::Provider;
use alloy::rpc::types::{Log, Topic};
use alloy::sol_types::SolEvent;
use anyhow::Context;
use std::collections::HashMap;
use zksync_os_batch_types::DiscoveredCommittedBatch;
use zksync_os_contract_interface::IExecutor::{
    BlockExecution, BlocksRevert, ReportCommittedBatchRangeZKsyncOS,
};
use zksync_os_contract_interface::ZkChain;
use zksync_os_provider::NodeProvider;
use zksync_os_storage_api::{PersistedBatch, WriteBatch};
use zksync_os_types::ProtocolSemanticVersion;

/// Watches finalized commit and execute events together and persists only irreversibly executed
/// batches.
///
/// This component keeps committed batches in memory until the matching `BlockExecution` event
/// arrives in a finalized settlement-layer block, and only then writes a `PersistedBatch` through
/// `WriteBatch`. That split avoids having to roll back persistent storage for batches that were
/// committed or executed but later reverted on L1.
///
/// Depended on by:
/// - `ExecutedBatchStorage`, which is the concrete persistent store typically passed into this
///   watcher;
/// - `RpcStorage` and RPC namespaces, which read persisted batch data to answer batch- and
///   proof-related requests;
pub struct L1PersistBatchWatcher<BatchStorage> {
    batch_storage: BatchStorage,
    committed_batches: HashMap<u64, DiscoveredCommittedBatch>,
    last_processed_commit_batch: u64,
    last_persisted_batch_on_start: u64,
}

impl<BatchStorage: WriteBatch> L1PersistBatchWatcher<BatchStorage> {
    /// Builds a finalized-boundary [`L1Watcher`](crate::L1Watcher) tailing the L1 diamond proxy.
    /// Block resolution happens lazily inside the resolver so the starting
    /// `last_persisted_batch` is read only once the watcher actually starts.
    pub fn create_watcher(
        config: L1WatcherConfig,
        zk_chain: ZkChain<NodeProvider>,
        batch_storage: BatchStorage,
    ) -> StartResolver<(), Self> {
        tracing::info!(
            config.max_blocks_to_process,
            ?config.poll_interval,
            "initializing L1 persist batch watcher"
        );

        let provider = zk_chain.provider().clone();
        let address = (*zk_chain.address()).into();

        let max_blocks = config.max_blocks_to_process;
        let resolve_start = move |()| async move {
            let last_persisted_batch = batch_storage.latest_batch();
            tracing::info!(
                last_persisted_batch,
                "resolving L1 persist batch watcher start block"
            );

            // Start at `last_persisted_batch` so we re-validate it on resume; at genesis batch 0
            // resolves to the deployment block, scanning the whole history.
            let start_block = if last_persisted_batch == 0 {
                zk_chain.deployment_block().await?
            } else {
                let persisted = batch_storage
                    .get_batch_by_number(last_persisted_batch)?
                    .context("latest persisted batch is missing")?;
                // Execution is irreversible. Reverts after execution cannot change this commit.
                let height = match persisted.execute_sl_block_number {
                    Some(height) => height,
                    None => {
                        util::find_l1_execute_block_by_batch_number(&zk_chain, last_persisted_batch)
                            .await?
                    }
                };
                let execution = zk_chain
                    .provider()
                    .get_block_by_number(height.into())
                    .await?
                    .context("missing block for persisted execution")?
                    .header;
                anyhow::ensure!(
                    persisted
                        .execute_sl_block_hash
                        .is_none_or(|hash| hash == execution.hash),
                    "persisted execution block differs from canonical history"
                );
                let executed = zk_chain
                    .get_total_batches_executed(util::commit_read_block(&zk_chain, &execution))
                    .await?;
                anyhow::ensure!(
                    executed >= last_persisted_batch,
                    "batch {last_persisted_batch} was not yet executed at its recorded height"
                );
                let (start, hash) = util::find_l1_commit_block_at(
                    &zk_chain,
                    last_persisted_batch,
                    max_blocks,
                    &execution,
                )
                .await
                .with_context(|| {
                    format!("failed to find L1 commit for persisted batch #{last_persisted_batch}")
                })?;
                anyhow::ensure!(
                    hash == persisted.hash(),
                    "persisted batch differs from settlement"
                );
                start
            };

            let processor = Self {
                batch_storage,
                committed_batches: HashMap::new(),
                last_processed_commit_batch: last_persisted_batch,
                last_persisted_batch_on_start: last_persisted_batch,
            };
            Ok((start_block, processor))
        };

        StartResolver::new_finalized(config, provider, address, None, resolve_start)
    }

    async fn parse_committed_batch(
        &self,
        provider: &NodeProvider,
        report: ReportCommittedBatchRangeZKsyncOS,
        log: Log,
    ) -> Result<DiscoveredCommittedBatch, L1WatcherError> {
        let tx_hash = log.transaction_hash.expect("indexed log without tx hash");
        let l1_block_number = log.block_number.expect("indexed log without block number");
        let zk_chain = ZkChain::new(log.address(), provider.clone());
        let committed = util::fetch_committed_batch_data(
            &zk_chain,
            tx_hash,
            l1_block_number,
            report.batchNumber,
        )
        .await?;
        util::require_poda_finality(
            provider.requires_finalized_tag(),
            committed.commit_info.l2_da_commitment_scheme,
        )
        .map_err(L1WatcherError::Other)?;
        if provider.requires_finalized_tag() {
            util::validate_commit_report(&committed.commit_info, &report)
                .map_err(L1WatcherError::Other)?;
        }

        Ok(DiscoveredCommittedBatch {
            batch_info: committed.into_stored(),
            block_range: report.firstBlockNumber..=report.lastBlockNumber,
        })
    }

    async fn process_commit(
        &mut self,
        provider: &NodeProvider,
        report: ReportCommittedBatchRangeZKsyncOS,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        let batch_number = report.batchNumber;
        let latest_processed_batch = self.last_processed_commit_batch;
        let stored_batch = self
            .batch_storage
            .get_batch_by_number(batch_number)
            .map_err(L1WatcherError::Other)?;
        if batch_number <= latest_processed_batch
            && let Some(stored_batch) = stored_batch
        {
            tracing::debug!(
                batch_number,
                "discovered already processed batch, validating"
            );
            let committed_batch = self.parse_committed_batch(provider, report, log).await?;
            if stored_batch.committed_batch != committed_batch {
                tracing::error!(
                    ?stored_batch,
                    ?committed_batch,
                    batch_number,
                    "discovered batch does not match stored batch"
                );
                return Err(L1WatcherError::Other(anyhow::anyhow!(
                    "discovered batch #{batch_number} does not match stored batch"
                )));
            }
        } else {
            if batch_number > latest_processed_batch + 1 {
                if latest_processed_batch == 0 {
                    // We did not have `ReportCommittedBatchRangeZKsyncOS` event on some of the older
                    // testnet chains (e.g. `stage`, `testnet-alpha`). These batches are considered to
                    // be legacy and are not persisted in batch storage. Users will not be able to
                    // generate L2->L1 log proofs for those batches through RPC.
                    tracing::warn!(
                        batch_number,
                        "first discovered batch #{batch_number} is not batch #1; assuming batches #1-#{} are legacy and skipping them",
                        batch_number - 1
                    );
                } else {
                    // This should only be possible if we skipped reverted batch previously and are now
                    // discovering more reverted batches.
                    tracing::warn!(
                        batch_number,
                        latest_processed_batch,
                        "non-sequential batch discovered; assuming revert and skipping"
                    );
                    return Ok(());
                }
            } else if batch_number <= latest_processed_batch {
                tracing::warn!(
                    "Found already committed batch #{batch_number}, but it is not present in batch storage; \
                    assuming previous operation was reverted and overwriting data"
                );
            }
            tracing::debug!(batch_number, "discovered committed batch");
            let committed_batch = self.parse_committed_batch(provider, report, log).await?;

            self.committed_batches.insert(batch_number, committed_batch);
            self.last_processed_commit_batch = batch_number;
        }
        Ok(())
    }
}

// SYSCOIN: Upstream fix. A restart reads the entire commit block, including any
// reports superseded by a revert before the final commitment in that block.
fn surviving_reports(mut logs: Vec<Log>) -> Result<Vec<Log>, L1WatcherError> {
    // SYSCOIN: Only certified scans have already checked the RPC ordering.
    // A log index is unique within a block, not across the entire poll window.
    let position = |log: &Log| log.block_number.zip(log.log_index);
    let mut previous = None;
    let mut ordered = true;
    let mut has_revert = false;
    for log in &logs {
        let current = position(log);
        if log.removed || current.is_none() {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "expected a mined settlement log with a block number and log index"
            )));
        }
        ordered &= previous < current;
        previous = current;
        has_revert |= log.topic0() == Some(&BlocksRevert::SIGNATURE_HASH);
    }
    if !ordered {
        logs.sort_unstable_by_key(position);
        if logs
            .windows(2)
            .any(|pair| position(&pair[0]) == position(&pair[1]))
        {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "duplicate settlement log position"
            )));
        }
    }
    if !has_revert {
        return Ok(logs);
    }

    let mut result = Vec::with_capacity(logs.len());
    let mut height = None;
    let mut kept = u64::MAX;
    for log in logs.into_iter().rev() {
        if log.block_number != height {
            height = log.block_number;
            kept = u64::MAX;
        }
        if log.topic0() == Some(&BlocksRevert::SIGNATURE_HASH) {
            let revert = BlocksRevert::decode_log(&log.inner)?;
            kept = kept.min(revert.totalBatchesCommitted.saturating_to::<u64>());
            continue;
        }
        if kept < u64::MAX
            && log.topic0() == Some(&ReportCommittedBatchRangeZKsyncOS::SIGNATURE_HASH)
            && ReportCommittedBatchRangeZKsyncOS::decode_log(&log.inner)?.batchNumber > kept
        {
            continue;
        }
        result.push(log);
    }
    result.reverse();
    Ok(result)
}

#[async_trait::async_trait]
impl<BatchStorage: WriteBatch> ProcessRawEvents for L1PersistBatchWatcher<BatchStorage> {
    fn name(&self) -> &'static str {
        "persist_batch"
    }

    fn event_signatures(&self) -> Topic {
        Topic::default()
            .extend(ReportCommittedBatchRangeZKsyncOS::SIGNATURE_HASH)
            .extend(BlockExecution::SIGNATURE_HASH)
            .extend(BlocksRevert::SIGNATURE_HASH)
    }

    fn filter_events(&self, logs: Vec<Log>) -> Result<Vec<Log>, L1WatcherError> {
        surviving_reports(logs)
    }

    async fn process_raw_event(
        &mut self,
        provider: &NodeProvider,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        let event_signature = log.topics()[0];
        match event_signature {
            s if s == ReportCommittedBatchRangeZKsyncOS::SIGNATURE_HASH => {
                let report = ReportCommittedBatchRangeZKsyncOS::decode_log(&log.inner)?.data;
                self.process_commit(provider, report, log).await?;
            }
            s if s == BlockExecution::SIGNATURE_HASH => {
                let execute = BlockExecution::decode_log(&log.inner)?.data;
                let batch_number = execute.batchNumber.to::<u64>();
                if batch_number > self.last_persisted_batch_on_start {
                    let batch_hash = execute.batchHash;
                    if let Some(committed_batch) = self.committed_batches.remove(&batch_number) {
                        if provider.requires_finalized_tag() {
                            util::validate_execution_event(&committed_batch, &execute)
                                .map_err(L1WatcherError::Other)?;
                            let chain = ZkChain::new(log.address(), provider.clone());
                            let anchor = BlockId::hash_canonical(
                                log.block_hash.expect("indexed execute log without hash"),
                            );
                            if chain.stored_batch_hash(batch_number, anchor).await?
                                != committed_batch.hash()
                            {
                                return Err(L1WatcherError::Other(anyhow::anyhow!(
                                    "persisted batch {batch_number} differs from its executed commitment"
                                )));
                            }
                        }
                        tracing::debug!(
                            batch_number,
                            ?batch_hash,
                            "discovered executed batch, persisting"
                        );
                        self.batch_storage.write(PersistedBatch {
                            committed_batch,
                            execute_sl_block_hash: provider
                                .requires_finalized_tag()
                                .then(|| log.block_hash.expect("indexed execute log without hash")),
                            execute_sl_block_number: Some(
                                log.block_number.expect("Missing block number in log"),
                            ),
                        });
                    } else if provider.requires_finalized_tag() && {
                        let chain = ZkChain::new(log.address(), provider.clone());
                        let anchor = BlockId::hash_canonical(
                            log.block_hash.expect("indexed execute log without hash"),
                        );
                        ProtocolSemanticVersion::try_from(
                            chain.get_raw_protocol_version(anchor).await?,
                        )
                        .map_err(|e| L1WatcherError::Other(e.into()))?
                            < ProtocolSemanticVersion::new(0, 30, 0)
                    } {
                        tracing::debug!(
                            batch_number,
                            "skipping execution from historical pre-range contract"
                        );
                    } else if !provider.requires_finalized_tag()
                        && self.last_processed_commit_batch == self.last_persisted_batch_on_start
                    {
                        // No `ReportCommittedBatchRangeZKsyncOS` event was processed yet, it is very likely that the batch is legacy
                        // i.e. block range was not reported for it. Skip this batch.
                        tracing::info!("assuming batch #{batch_number} is legacy and skipping it");
                    } else {
                        return Err(L1WatcherError::Other(anyhow::anyhow!(
                            "discovered executed batch #{batch_number} was not previously discovered as committed"
                        )));
                    }
                }
            }
            _ => {
                return Err(L1WatcherError::Other(anyhow::anyhow!(
                    "unexpected event topic"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Address, U256};

    #[test]
    fn restart_compares_only_the_surviving_same_block_commit() {
        let log = |data, height, index| Log {
            inner: alloy::primitives::Log {
                address: Address::ZERO,
                data,
            },
            block_number: Some(height),
            log_index: Some(index),
            ..Log::default()
        };
        let report = |batch, last, height, index| {
            log(
                ReportCommittedBatchRangeZKsyncOS {
                    batchNumber: batch,
                    firstBlockNumber: 1,
                    lastBlockNumber: last,
                }
                .encode_log_data(),
                height,
                index,
            )
        };
        let rollback = log(
            BlocksRevert {
                totalBatchesCommitted: U256::from(6),
                totalBatchesVerified: U256::ZERO,
                totalBatchesExecuted: U256::ZERO,
            }
            .encode_log_data(),
            42,
            2,
        );
        let execution = log(
            BlockExecution {
                batchNumber: U256::from(6),
                batchHash: Default::default(),
                commitment: Default::default(),
            }
            .encode_log_data(),
            42,
            4,
        );
        let across_blocks = surviving_reports(vec![
            report(7, 69, 41, 0),
            rollback.clone(),
            execution.clone(),
        ])
        .unwrap();
        assert_eq!(across_blocks, [report(7, 69, 41, 0), execution]);

        let old = report(7, 70, 42, 1);
        let replacement = report(7, 75, 42, 3);
        let logs = vec![
            report(6, 60, 42, 0),
            old.clone(),
            rollback.clone(),
            replacement.clone(),
        ];
        let retained = surviving_reports(logs.clone()).unwrap();
        assert_eq!(
            surviving_reports(logs.into_iter().rev().collect()).unwrap(),
            retained
        );
        let earlier = report(6, 60, 41, 3);
        assert_eq!(
            surviving_reports(vec![
                replacement.clone(),
                earlier.clone(),
                rollback.clone(),
                old.clone()
            ])
            .unwrap(),
            [earlier, replacement]
        );
        let mut duplicate = old.clone();
        duplicate.log_index = rollback.log_index;
        assert!(surviving_reports(vec![duplicate, rollback.clone()]).is_err());
        let mut missing = old.clone();
        missing.log_index = None;
        assert!(surviving_reports(vec![missing, rollback.clone()]).is_err());
        let mut missing = rollback.clone();
        missing.block_number = None;
        assert!(surviving_reports(vec![old.clone(), missing]).is_err());
        assert!(surviving_reports(vec![old.clone(), old.clone()]).is_err());
        let mut removed = old;
        removed.removed = true;
        assert!(surviving_reports(vec![removed]).is_err());
        let ranges = retained
            .iter()
            .map(|log| {
                let report = ReportCommittedBatchRangeZKsyncOS::decode_log(&log.inner).unwrap();
                (report.batchNumber, report.lastBlockNumber)
            })
            .collect::<Vec<_>>();
        assert_eq!(ranges, [(6, 60), (7, 75)]);
    }
}
