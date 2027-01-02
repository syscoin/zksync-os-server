use crate::util;
use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, BlockNumber, TxHash};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, Header, Log};
use alloy::sol_types::SolEvent;
use anyhow::Context;
use futures::stream::{self, StreamExt};
use rangemap::RangeInclusiveMap;
use reth_tasks::Runtime;
use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::time::sleep;
use zksync_os_batch_types::DiscoveredCommittedBatch;
use zksync_os_contract_interface::IExecutor;
use zksync_os_contract_interface::IExecutor::ReportCommittedBatchRangeZKsyncOS;
use zksync_os_contract_interface::ZkChain;
use zksync_os_contract_interface::l1_discovery::L1State;
use zksync_os_contract_interface::models::StoredBatchInfo;
use zksync_os_provider::NodeProvider;

const INIT_MAX_PARALLEL_BATCH_FETCHES: usize = 10;
const WAIT_FOR_BATCH_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// In-memory store of committed batches discovered on startup and by the live commit watcher.
///
/// This component provides a single lookup / wait API for committed batch metadata regardless of
/// whether the batch came from startup catch-up or from the live `L1CommitWatcher`.
///
/// Depended on by:
/// - `L1ExecuteWatcher`, which waits for a committed batch before marking it executed;
/// - `Batcher`, which replays existing L1 batches before creating new ones;
/// - `PriorityTreeManager`, which reconstructs / advances the priority tree using committed batch
///   boundaries.
///
/// Construct it with [`Self::new`], which locates every startup batch's commit with a single
/// `eth_getLogs` sweep and eagerly loads the startup frontier batches needed by startup
/// bookkeeping. The remaining historical committed range is populated by a background task while
/// consumers use [`Self::wait_for_batch`] to block until a specific batch becomes available.
#[derive(Debug, Clone)]
pub struct CommittedBatchProvider {
    inner: Arc<RwLock<Inner>>,
    /// L1 diamond proxy used to look up committed batches.
    diamond_proxy_l1: ZkChain<NodeProvider>,
}

#[derive(Debug, Default)]
struct Inner {
    batches: HashMap<u64, DiscoveredCommittedBatch>,
    block_range_index: RangeInclusiveMap<BlockNumber, u64>,
    /// L1 block where each batch's commit was observed during the startup sweep. Not populated
    /// for batches inserted by live watchers — no consumer needs those.
    // SYSCOIN: the same height may be occupied by a different block after startup.
    commit_locations: HashMap<u64, (BlockNumber, B256)>,
}

impl CommittedBatchProvider {
    #[cfg(test)]
    pub(crate) fn empty_for_tests(diamond_proxy_l1: ZkChain<NodeProvider>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Inner::default())),
            diamond_proxy_l1,
        }
    }

    /// Creates a provider, inserts the genesis batch if needed, and eagerly loads the startup
    /// frontier batches used by startup bookkeeping.
    pub async fn new(
        runtime: &Runtime,
        l1_state: &L1State,
        max_l1_blocks_per_logs_query: u64,
        load_genesis_batch_info: impl AsyncFnOnce() -> StoredBatchInfo,
    ) -> anyhow::Result<Self> {
        let provider = Self {
            inner: Arc::new(RwLock::new(Inner::default())),
            diamond_proxy_l1: l1_state.diamond_proxy_l1.clone(),
        };
        // Special case for genesis
        if l1_state.last_executed_batch == 0 {
            let batch_info = load_genesis_batch_info().await;
            let batch_hash_l1 = l1_state
                .diamond_proxy_l1
                .stored_batch_hash(0, BlockId::latest())
                .await?;
            anyhow::ensure!(
                batch_hash_l1 == batch_info.hash(),
                "genesis batch hash mismatch: L1 {}, local {}",
                batch_hash_l1,
                batch_info.hash(),
            );
            provider.insert(DiscoveredCommittedBatch {
                batch_info,
                block_range: 0..=0,
            });
        }

        let (prioritized_batch_numbers, remaining_batch_numbers) = startup_batch_numbers(
            l1_state.last_committed_batch,
            l1_state.last_proved_batch,
            l1_state.last_executed_batch,
            l1_state.last_finalized_executed_batch,
        );
        // One sweep covers both load phases: the prioritized set contains the extremes of the
        // startup range (finalized executed = min, committed = max), so the swept window spans
        // every startup batch's live commit.
        let swept = Arc::new(
            sweep_startup_commits(
                &provider.diamond_proxy_l1,
                max_l1_blocks_per_logs_query,
                prioritized_batch_numbers
                    .iter()
                    .chain(&remaining_batch_numbers)
                    .copied(),
            )
            .await?,
        );
        provider
            .load_swept_batches(&swept, prioritized_batch_numbers)
            .await?;

        let provider_for_init = provider.clone();
        runtime.spawn_critical_task("committed batch provider init", async move {
            provider_for_init
                .load_swept_batches(&swept, remaining_batch_numbers)
                .await
                .expect("failed to initialize CommittedBatchProvider");
        });

        Ok(provider)
    }

    pub(crate) fn insert(&self, batch: DiscoveredCommittedBatch) {
        let mut inner = self.inner.write().expect("lock poisoned");
        inner.insert(batch);
    }

    fn insert_with_commit_location(
        &self,
        batch: DiscoveredCommittedBatch,
        commit_l1_block: (BlockNumber, B256),
    ) {
        let mut inner = self.inner.write().expect("lock poisoned");
        inner
            .commit_locations
            .insert(batch.number(), commit_l1_block);
        inner.insert(batch);
    }

    /// L1 block in which `batch_number`'s commit was observed during the startup sweep.
    pub fn commit_l1_block(&self, batch_number: u64) -> Option<BlockNumber> {
        self.commit_anchor(batch_number).map(|(height, _)| height)
    }

    pub(crate) fn commit_anchor(&self, batch_number: u64) -> Option<(BlockNumber, B256)> {
        let inner = self.inner.read().expect("lock poisoned");
        inner.commit_locations.get(&batch_number).copied()
    }

    /// Waits until the requested batch is available in memory.
    ///
    /// Startup initialization and live L1 watchers both populate this provider, so callers can use
    /// a single API regardless of whether the batch is historical or just arrived from L1.
    pub async fn wait_for_batch(&self, batch_number: u64) -> DiscoveredCommittedBatch {
        let mut logged_wait = false;
        loop {
            let batch = {
                let inner = self.inner.read().expect("lock poisoned");
                inner.batches.get(&batch_number).cloned()
            };
            if let Some(batch) = batch {
                tracing::info!("returning batch {batch_number} from CommittedBatchProvider");
                return batch;
            }
            if !logged_wait {
                tracing::info!("waiting for committed batch {batch_number} to load");
                logged_wait = true;
            }
            sleep(WAIT_FOR_BATCH_POLL_INTERVAL).await;
        }
    }

    /// Returns `DiscoveredCommittedBatch` from in-memory map if available.
    pub fn get(&self, batch_number: u64) -> Option<DiscoveredCommittedBatch> {
        let inner = self.inner.read().expect("lock poisoned");
        inner.batches.get(&batch_number).cloned()
    }

    /// Assembles and stores a batch set from swept commit events with bounded concurrency: per
    /// batch only the commit transaction (for its calldata) and a `storedBatchHash` liveness
    /// check remain to be fetched.
    async fn load_swept_batches(
        &self,
        swept: &StartupCommits,
        batch_numbers: Vec<u64>,
    ) -> anyhow::Result<()> {
        let Some(&last_batch) = batch_numbers.iter().max() else {
            return Ok(());
        };
        let tip = swept
            .tip
            .as_ref()
            .context("missing startup commit snapshot")?;
        let anchor = util::commit_read_block(&self.diamond_proxy_l1, tip);
        let mut verified = tip.clone();
        let mut groups = stream::iter(batch_numbers)
            .map(|batch_number| async move {
                let swept_commit = swept.commits.get(&batch_number).with_context(|| {
                    format!(
                        "batch {batch_number} not found in the L1 commit sweep \
                         (reverted after startup state was read?)"
                    )
                })?;
                let calldata = util::fetch_commit_batch_info(
                    &self.diamond_proxy_l1,
                    swept_commit.tx_hash,
                    swept_commit.l1_block_number,
                    swept_commit.l1_block_hash,
                    batch_number,
                )
                .await?;
                let batch_info = swept_commit.events.checked_batch(calldata)?.into_stored();
                // The event sweep determines liveness. The on-chain hash independently
                // checks the decoded calldata and commitment.
                let live_hash = self
                    .diamond_proxy_l1
                    .stored_batch_hash(batch_number, anchor)
                    .await?;
                anyhow::ensure!(
                    batch_info.hash() == live_hash,
                    "batch {batch_number} reconstructed from the L1 commit sweep does not hash \
                     to the live `storedBatchHash` value {live_hash}",
                );
                tracing::info!(
                    batch_number,
                    "discovered committed batch {batch_number} on startup"
                );
                anyhow::Ok((
                    DiscoveredCommittedBatch {
                        batch_info,
                        block_range: swept_commit.block_range.clone(),
                    },
                    (swept_commit.l1_block_number, swept_commit.l1_block_hash),
                ))
            })
            .buffer_unordered(INIT_MAX_PARALLEL_BATCH_FETCHES)
            .chunks(INIT_MAX_PARALLEL_BATCH_FETCHES);
        while let Some(group) = groups.next().await {
            let group = group.into_iter().collect::<anyhow::Result<Vec<_>>>()?;
            verified = util::advance_commit_snapshot(
                &self.diamond_proxy_l1,
                &verified,
                last_batch,
                swept.window,
            )
            .await?;
            for (batch, location) in group {
                self.insert_with_commit_location(batch, location);
            }
        }
        Ok(())
    }
}

struct StartupCommits {
    commits: HashMap<u64, SweptCommit>,
    tip: Option<Header>,
    window: u64,
}

/// Locates the live commits of all `batch_numbers` with one predicate search and one chunked
/// `eth_getLogs` sweep.
///
/// The swept window starts at a commitment of the oldest requested batch. A long
/// execution/finalization stall can therefore delay node startup
/// proportionally (see [`sweep_committed_batch_events`] for the cost model).
async fn sweep_startup_commits(
    diamond_proxy_l1: &ZkChain<NodeProvider>,
    max_blocks_per_query: u64,
    batch_numbers: impl Iterator<Item = u64>,
) -> anyhow::Result<StartupCommits> {
    let (Some(min_batch), Some(max_batch)) = batch_numbers.fold((None, None), |(min, max), n| {
        (Some(n.min(min.unwrap_or(n))), Some(n.max(max.unwrap_or(n))))
    }) else {
        return Ok(StartupCommits {
            commits: HashMap::new(),
            tip: None,
            window: max_blocks_per_query,
        });
    };

    let tip = util::commit_search_tip(diamond_proxy_l1).await?;
    let latest = tip.number;
    let anchor = util::commit_read_block(diamond_proxy_l1, &tip);
    let total_committed = diamond_proxy_l1.get_total_batches_committed(anchor).await?;
    anyhow::ensure!(
        total_committed >= max_batch,
        "batch {max_batch} is not committed on L1 \
         (batches committed as of block {latest}: {total_committed})",
    );
    // Any counter transition for the oldest batch is a valid lower bound. The single
    // forward sweep applies every later revert and replacement for all requested batches.
    let deployment = diamond_proxy_l1.deployment_block().await?;
    let from_block = util::find_first_true_block(deployment, latest, |height| async move {
        Ok(diamond_proxy_l1
            .get_total_batches_committed(height.into())
            .await?
            >= min_batch)
    })
    .await?;
    let commits =
        sweep_committed_batch_events(diamond_proxy_l1, from_block, max_blocks_per_query, &tip)
            .await?;
    Ok(StartupCommits {
        commits,
        tip: Some(tip),
        window: max_blocks_per_query,
    })
}

/// The surviving commit and its metadata within the swept range.
struct SweptCommit {
    /// Range of L2 blocks that belong to this batch.
    block_range: RangeInclusive<BlockNumber>,
    events: util::CommitEvents,
    /// Transaction that committed the batch.
    tx_hash: TxHash,
    /// Settlement-layer block the commit was observed in.
    l1_block_number: BlockNumber,
    l1_block_hash: B256,
}

/// Collects the latest matching commit events per batch in `[from_block, latest]` with a
/// single chunked `eth_getLogs` pass. A revert removes all metadata for reverted batches
/// even when a replacement shares its block.
///
/// Runtime is linear in the swept range (one sequential `eth_getLogs` per `max_blocks_per_query`
/// blocks), so this can take minutes when `from_block` lags days behind the L1 tip.
async fn sweep_committed_batch_events(
    zk_chain: &ZkChain<NodeProvider>,
    from_block: BlockNumber,
    max_blocks_per_query: u64,
    tip: &alloy::rpc::types::Header,
) -> anyhow::Result<HashMap<u64, SweptCommit>> {
    anyhow::ensure!(max_blocks_per_query > 0, "zero L1 log query window");
    let provider = zk_chain.provider().clone().without_logs_cache();
    tracing::info!(
        from_block,
        latest = tip.number,
        "sweeping L1 for committed batch events"
    );
    let mut sweep = CommitSweep::default();
    let mut start = from_block;
    while start <= tip.number {
        let end = tip
            .number
            .min(start.saturating_add(max_blocks_per_query - 1));
        let filter = Filter::new()
            .address(*zk_chain.address())
            .event_signature(vec![
                ReportCommittedBatchRangeZKsyncOS::SIGNATURE_HASH,
                IExecutor::BlockCommit::SIGNATURE_HASH,
                IExecutor::ReportCommittedBatchProtocolVersion::SIGNATURE_HASH,
                IExecutor::BlocksRevert::SIGNATURE_HASH,
            ])
            .from_block(start)
            .to_block(end);
        sweep.apply(
            provider.get_logs(&filter).await?,
            *zk_chain.address(),
            start..=end,
        )?;
        if end == tip.number {
            break;
        }
        start = end + 1;
    }
    util::ensure_commit_anchor(zk_chain, tip).await?;
    sweep.finish()
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct CommitLocation {
    tx: TxHash,
    block: BlockNumber,
    hash: B256,
}

#[derive(Default)]
struct CommitSweep {
    reports: HashMap<u64, (RangeInclusive<BlockNumber>, CommitLocation)>,
    commitments: HashMap<u64, (IExecutor::BlockCommit, CommitLocation)>,
    protocols: HashMap<
        u64,
        (
            IExecutor::ReportCommittedBatchProtocolVersion,
            CommitLocation,
        ),
    >,
}

impl CommitSweep {
    fn apply(
        &mut self,
        mut logs: Vec<Log>,
        emitter: Address,
        window: RangeInclusive<BlockNumber>,
    ) -> anyhow::Result<()> {
        logs.sort_unstable_by_key(|log| (log.block_number, log.log_index));
        let mut previous = None;
        for log in logs {
            let block = log.block_number.context("commit sweep log without block")?;
            let index = log.log_index.context("commit sweep log without index")?;
            let tx = log
                .transaction_hash
                .context("commit sweep log without transaction")?;
            anyhow::ensure!(
                log.address() == emitter
                    && !log.removed
                    && window.contains(&block)
                    && previous != Some((block, index)),
                "invalid log in L1 commit sweep"
            );
            previous = Some((block, index));
            let location = CommitLocation {
                tx,
                block,
                hash: log
                    .block_hash
                    .context("commit sweep log without block hash")?,
            };
            match log.topic0() {
                Some(topic) if *topic == ReportCommittedBatchRangeZKsyncOS::SIGNATURE_HASH => {
                    let report = ReportCommittedBatchRangeZKsyncOS::decode_log(&log.inner)?.data;
                    self.reports.insert(
                        report.batchNumber,
                        (report.firstBlockNumber..=report.lastBlockNumber, location),
                    );
                }
                Some(topic) if *topic == IExecutor::BlockCommit::SIGNATURE_HASH => {
                    let commit = IExecutor::BlockCommit::decode_log(&log.inner)?.data;
                    self.commitments
                        .insert(u64::try_from(commit.batchNumber)?, (commit, location));
                }
                Some(topic)
                    if *topic == IExecutor::ReportCommittedBatchProtocolVersion::SIGNATURE_HASH =>
                {
                    let protocol =
                        IExecutor::ReportCommittedBatchProtocolVersion::decode_log(&log.inner)?
                            .data;
                    self.protocols
                        .insert(protocol.batchNumber, (protocol, location));
                }
                Some(topic) if *topic == IExecutor::BlocksRevert::SIGNATURE_HASH => {
                    let kept = u64::try_from(
                        IExecutor::BlocksRevert::decode_log(&log.inner)?.totalBatchesCommitted,
                    )?;
                    self.reports.retain(|batch, _| *batch <= kept);
                    self.commitments.retain(|batch, _| *batch <= kept);
                    self.protocols.retain(|batch, _| *batch <= kept);
                }
                topic => anyhow::bail!("unexpected event topic in commit sweep: {topic:?}"),
            }
        }
        Ok(())
    }

    fn finish(mut self) -> anyhow::Result<HashMap<u64, SweptCommit>> {
        self.reports
            .into_iter()
            .map(|(batch, (block_range, location))| {
                let (commit, other) = self
                    .commitments
                    .remove(&batch)
                    .with_context(|| format!("missing BlockCommit for batch {batch}"))?;
                anyhow::ensure!(
                    location == other,
                    "commit events disagree on transaction for batch {batch}"
                );
                let protocol = match self.protocols.remove(&batch) {
                    Some((report, source)) => {
                        anyhow::ensure!(
                            location == source,
                            "commit protocol event disagrees on transaction for batch {batch}"
                        );
                        Some(report)
                    }
                    None => None,
                };
                Ok((
                    batch,
                    SweptCommit {
                        block_range,
                        events: util::CommitEvents { commit, protocol },
                        tx_hash: location.tx,
                        l1_block_number: location.block,
                        l1_block_hash: location.hash,
                    },
                ))
            })
            .collect()
    }
}

impl Inner {
    fn insert(&mut self, batch: DiscoveredCommittedBatch) {
        self.block_range_index
            .insert(batch.block_range.clone(), batch.number());
        self.batches.insert(batch.number(), batch);
    }
}

/// Returns startup frontier batches first, then the remaining committed startup range.
///
/// The prioritized vector contains every batch needed for immediate startup bookkeeping:
/// committed, proved, operational executed, and finalized executed.
fn startup_batch_numbers(
    last_committed_batch: u64,
    last_proved_batch: u64,
    last_executed_batch: u64,
    last_finalized_executed_batch: u64,
) -> (Vec<u64>, Vec<u64>) {
    let prioritized = [
        last_committed_batch,
        last_proved_batch,
        last_executed_batch,
        last_finalized_executed_batch,
    ];
    let (prioritized_in_range, remaining_batch_numbers): (Vec<_>, Vec<_>) =
        (last_finalized_executed_batch.max(1)..=last_committed_batch)
            .partition(|batch_number| prioritized.contains(batch_number));
    (prioritized_in_range, remaining_batch_numbers)
}

/// Resolves the currently live (non-reverted) commit of `batch_number` from L1,
/// returning the discovered batch together with the hash of the transaction that committed it
/// (not to be confused with the batch header hash itself). See
/// [`util::find_l1_commit_block_by_batch_number`] for how liveness is established.
pub async fn fetch_live_committed_batch(
    diamond_proxy: &ZkChain<NodeProvider>,
    batch_number: u64,
    max_blocks_per_query: u64,
) -> anyhow::Result<(DiscoveredCommittedBatch, TxHash)> {
    let tip = util::commit_search_tip(diamond_proxy).await?;
    let (l1_block_with_commit, live_hash) =
        util::find_l1_commit_block_at(diamond_proxy, batch_number, max_blocks_per_query, &tip)
            .await
            .with_context(|| {
                format!("failed to find live L1 commit block for batch {batch_number}")
            })?;

    let (batch, commit_tx_hash) =
        util::fetch_stored_batch_data(diamond_proxy, l1_block_with_commit, batch_number)
            .await?
            .with_context(|| format!("failed to find committed batch {batch_number} on L1"))?;
    // A mismatch means the commit events in `l1_block_with_commit` disagree with
    // `storedBatchHash` (e.g. a revert landed mid-lookup) — fail rather than return stale data.
    anyhow::ensure!(
        batch.batch_info.hash() == live_hash,
        "batch {batch_number} reconstructed from L1 block {l1_block_with_commit} does not hash \
         to the live `storedBatchHash` value {live_hash}",
    );
    util::advance_commit_snapshot(diamond_proxy, &tip, batch_number, max_blocks_per_query).await?;
    Ok((batch, commit_tx_hash))
}

#[cfg(test)]
mod tests {
    use super::startup_batch_numbers;

    #[test]
    fn startup_sweep_preserves_only_the_live_commit_event_pair() {
        use super::*;
        let emitter = Address::repeat_byte(7);
        let event = |data, height, index, transaction: u8| Log {
            inner: alloy::primitives::Log {
                address: emitter,
                data,
            },
            block_number: Some(height),
            block_hash: Some(B256::repeat_byte(height as u8)),
            transaction_hash: Some(B256::repeat_byte(transaction)),
            log_index: Some(index),
            ..Default::default()
        };
        let report = ReportCommittedBatchRangeZKsyncOS {
            batchNumber: 1,
            firstBlockNumber: 1,
            lastBlockNumber: 5,
        }
        .encode_log_data();
        let commit = IExecutor::BlockCommit {
            batchNumber: alloy::primitives::U256::from(1),
            batchHash: B256::ZERO,
            commitment: B256::repeat_byte(99),
        }
        .encode_log_data();
        let protocol = |upgrade| {
            IExecutor::ReportCommittedBatchProtocolVersion {
                batchNumber: 1,
                protocolVersion: zksync_os_types::ProtocolSemanticVersion::new(0, 33, 2)
                    .packed()
                    .unwrap(),
                upgradeTxHash: B256::repeat_byte(upgrade),
            }
            .encode_log_data()
        };
        let rollback = IExecutor::BlocksRevert {
            totalBatchesCommitted: alloy::primitives::U256::ZERO,
            totalBatchesVerified: alloy::primitives::U256::ZERO,
            totalBatchesExecuted: alloy::primitives::U256::ZERO,
        }
        .encode_log_data();
        let mut sweep = CommitSweep::default();
        sweep
            .apply(
                vec![
                    event(commit.clone(), 10, 1, 1),
                    event(report.clone(), 10, 0, 1),
                    event(protocol(1), 10, 2, 1),
                ],
                emitter,
                9..=10,
            )
            .unwrap();
        sweep
            .apply(
                vec![
                    event(commit.clone(), 11, 2, 3),
                    event(rollback.clone(), 11, 0, 2),
                    event(report.clone(), 11, 1, 3),
                    event(protocol(3), 11, 3, 3),
                ],
                emitter,
                11..=12,
            )
            .unwrap();
        let remaining = sweep.finish().unwrap();
        assert_eq!(remaining[&1].tx_hash, B256::repeat_byte(3));
        assert_eq!(remaining[&1].l1_block_number, 11);
        assert_eq!(remaining[&1].l1_block_hash, B256::repeat_byte(11));
        assert_eq!(
            remaining[&1]
                .events
                .protocol
                .as_ref()
                .unwrap()
                .upgradeTxHash,
            B256::repeat_byte(3)
        );
        let mut unrelated = CommitSweep::default();
        unrelated
            .apply(
                vec![
                    event(report.clone(), 11, 0, 1),
                    event(commit.clone(), 11, 1, 1),
                    event(protocol(2), 11, 2, 2),
                ],
                emitter,
                11..=11,
            )
            .unwrap();
        assert!(unrelated.finish().is_err());
        let mut mixed = CommitSweep::default();
        let mut orphan = event(report.clone(), 11, 1, 3);
        orphan.block_hash = Some(B256::repeat_byte(99));
        mixed
            .apply(
                vec![event(commit.clone(), 11, 0, 3), orphan],
                emitter,
                11..=12,
            )
            .unwrap();
        assert!(mixed.finish().is_err());
        let mut sweep = CommitSweep::default();
        sweep
            .apply(
                vec![
                    event(report.clone(), 10, 0, 1),
                    event(commit.clone(), 10, 1, 1),
                    event(rollback, 10, 2, 2),
                ],
                emitter,
                10..=10,
            )
            .unwrap();
        assert!(sweep.finish().unwrap().is_empty());
        let mut sweep = CommitSweep::default();
        sweep
            .apply(
                vec![event(report, 10, 0, 1), event(commit, 10, 1, 2)],
                emitter,
                10..=10,
            )
            .unwrap();
        assert!(sweep.finish().is_err());
    }

    #[test]
    fn prioritizes_frontier_batches_once() {
        assert_eq!(startup_batch_numbers(10, 8, 8, 8), (vec![8, 10], vec![9]));
    }

    #[test]
    fn excludes_prioritized_batches_from_remaining_range() {
        assert_eq!(
            startup_batch_numbers(10, 8, 6, 4),
            (vec![4, 6, 8, 10], vec![5, 7, 9])
        );
    }
}
