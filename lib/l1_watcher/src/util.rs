use crate::watcher::L1WatcherError;
use alloy::consensus::Transaction;
use alloy::eips::BlockId;
use alloy::network::TransactionResponse;
use alloy::primitives::{Address, B256, BlockNumber, Log, TxHash, U256};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, Header, Log as RpcLog, Topic};
use alloy::sol_types::SolEvent;
use anyhow::Context;
use backon::{ConstantBuilder, Retryable};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use zksync_os_batch_types::{CommittedBatchInfo, DiscoveredCommittedBatch, PendingBatchInfo};
use zksync_os_contract_interface::IExecutor::ReportCommittedBatchRangeZKsyncOS;
use zksync_os_contract_interface::calldata::{CommitCalldata, V33_ENCODING_VERSION};
use zksync_os_contract_interface::models::{CommitBatchInfo, DACommitmentScheme};
use zksync_os_contract_interface::{Bridgehub, IExecutor, MessageRoot, ZkChain};
use zksync_os_provider::NodeProvider;
use zksync_os_types::ProtocolSemanticVersion;

/// Retry policy for data that can transiently lag right after a commit is observed on a
/// load-balanced RPC.
const COMMIT_DATA_RETRY_POLICY: ConstantBuilder = ConstantBuilder::new()
    .with_delay(Duration::from_millis(200))
    .with_max_times(50);

/// Distance of the first downward gallop probe from the latest block.
///
/// Startup searches almost always target transitions within the last few hundred L1 blocks (the
/// unfinalized frontier), so bracketing from the tip costs O(log(distance-from-tip)) probes at
/// recent — and therefore warm — state instead of O(log(range)) probes at deep-history blocks,
/// which archive RPCs serve much more slowly.
const GALLOP_INITIAL_DISTANCE: u64 = 1_000;

/// Searches `[start_block_number, latest]` for the first block at which `predicate` returns
/// `true`. The predicate must be monotonic over the search range (caller's responsibility).
///
/// Postcondition relied upon by callers: `predicate(result) == true`, and either
/// `predicate(result - 1) == false` or `result == start_block_number`.
///
/// **Caller must ensure `start_block_number >= contract.deployment_block`** — the predicate is
/// invoked without a code-presence guard, so calling it at blocks where the contract is not yet
/// deployed will produce undefined results (typically an RPC error or a `false`-returning revert).
pub async fn find_l1_block_by_predicate<Fut: Future<Output = anyhow::Result<bool>>>(
    provider: &NodeProvider,
    start_block_number: BlockNumber,
    predicate: impl Fn(BlockNumber) -> Fut,
) -> anyhow::Result<BlockNumber> {
    let latest = provider.get_block_number().await?;

    // Ensure the predicate is true by the upper bound, or bail early.
    if !predicate(latest).await? {
        anyhow::bail!(
            "Condition not satisfied up to latest block: contract not deployed yet \
             or target not reached.",
        );
    }

    find_first_true_block(start_block_number, latest, predicate).await
}

/// Core of [`find_l1_block_by_predicate`]: gallop from the tip, then binary-search the bracket.
///
/// Requires `predicate(latest) == true` (checked by the caller). Far-from-tip transitions cost up
/// to ~log2(range / initial distance) extra probes over a plain binary search.
pub(crate) async fn find_first_true_block<Fut: Future<Output = anyhow::Result<bool>>>(
    start_block_number: BlockNumber,
    latest: BlockNumber,
    predicate: impl Fn(BlockNumber) -> Fut,
) -> anyhow::Result<BlockNumber> {
    // Gallop: probe latest-d, latest-2d, latest-4d, ... until the predicate is false or the
    // probe clamps at `start_block_number`.
    let (mut lo, mut hi) = (start_block_number, latest);
    let mut distance = GALLOP_INITIAL_DISTANCE;
    while lo < hi {
        let probe = latest.saturating_sub(distance).max(lo);
        if predicate(probe).await? {
            hi = probe;
            if probe == lo {
                break;
            }
            distance = distance.saturating_mul(2);
        } else {
            lo = probe + 1;
            break;
        }
    }

    // Binary search on [lo, hi] for the first block where the predicate is true.
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if predicate(mid).await? {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }

    Ok(lo)
}

/// A revert leaves the stored batch hash in the diamond. Even an identical recommit
/// has a new transaction, so the live incarnation is determined by the commit counter
/// and the last revert that removed this batch.
pub(crate) async fn find_l1_commit_block_by_batch_number(
    zk_chain: &ZkChain<NodeProvider>,
    batch_number: u64,
    max_blocks_per_query: u64,
) -> anyhow::Result<(BlockNumber, B256)> {
    let tip = commit_search_tip(zk_chain).await?;
    find_l1_commit_block_at(zk_chain, batch_number, max_blocks_per_query, &tip).await
}

pub(crate) async fn commit_search_tip(chain: &ZkChain<NodeProvider>) -> anyhow::Result<Header> {
    Ok(chain
        .provider()
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Latest)
        .await?
        .context("missing settlement tip for commit search")?
        .header)
}

pub(crate) fn commit_read_block(chain: &ZkChain<NodeProvider>, header: &Header) -> BlockId {
    if chain.provider().requires_finalized_tag() {
        BlockId::hash_canonical(header.hash)
    } else {
        header.number.into()
    }
}

pub(crate) async fn ensure_commit_anchor(
    chain: &ZkChain<NodeProvider>,
    tip: &Header,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        chain
            .provider()
            .get_block_by_number(tip.number.into())
            .await?
            .is_some_and(|block| block.header.hash == tip.hash),
        "settlement anchor changed during commit lookup"
    );
    Ok(())
}

pub(crate) async fn find_l1_commit_block_at(
    zk_chain: &ZkChain<NodeProvider>,
    batch_number: u64,
    max_blocks_per_query: u64,
    tip: &Header,
) -> anyhow::Result<(BlockNumber, B256)> {
    anyhow::ensure!(max_blocks_per_query > 0, "zero L1 log query window");
    let provider = zk_chain.provider().clone().without_logs_cache();
    let anchor = commit_read_block(zk_chain, tip);
    let total_committed = zk_chain.get_total_batches_committed(anchor).await?;
    anyhow::ensure!(
        total_committed >= batch_number,
        "batch {batch_number} is not committed on L1 (batches committed at {}: {total_committed})",
        tip.number
    );
    let live_hash = zk_chain.stored_batch_hash(batch_number, anchor).await?;
    let deployment = zk_chain.deployment_block().await?;
    if batch_number == 0 {
        return Ok((deployment, live_hash));
    }
    let committed_at = |height: u64| async move {
        Ok(zk_chain.get_total_batches_committed(height.into()).await? >= batch_number)
    };
    let height = live_commit_height(
        deployment,
        tip.number,
        max_blocks_per_query,
        committed_at,
        |start, end| last_batch_revert(&provider, *zk_chain.address(), batch_number, start, end),
    )
    .await?;
    ensure_commit_anchor(zk_chain, tip).await?;
    Ok((height, live_hash))
}

async fn last_batch_revert(
    provider: &NodeProvider,
    diamond: Address,
    batch: u64,
    start: u64,
    end: u64,
) -> anyhow::Result<Option<u64>> {
    let filter = Filter::new()
        .address(diamond)
        .event_signature(IExecutor::BlocksRevert::SIGNATURE_HASH)
        .from_block(start)
        .to_block(end);
    let mut latest = None;
    for log in provider.get_logs(&filter).await? {
        let height = log.block_number.context("revert log without height")?;
        anyhow::ensure!(
            !log.removed && log.address() == diamond && (start..=end).contains(&height),
            "revert outside requested canonical logs"
        );
        let reverted = IExecutor::BlocksRevert::decode_log(&log.inner)?.data;
        if reverted.totalBatchesCommitted < batch {
            latest = Some(height.max(latest.unwrap_or(height)));
        }
    }
    Ok(latest)
}

/// A new block can replace an identical commitment while the old snapshot remains canonical.
pub(crate) async fn advance_commit_snapshot(
    chain: &ZkChain<NodeProvider>,
    previous: &Header,
    last_batch: u64,
    window: u64,
) -> anyhow::Result<Header> {
    anyhow::ensure!(window > 0, "zero L1 log query window");
    let provider = chain.provider().clone().without_logs_cache();
    let mut checked = previous.clone();
    // A long log query may itself span new blocks. Take another head observation before
    // returning, and fail closed if repeated extensions outrun this lookup.
    for _ in 0..4 {
        let current = commit_search_tip(chain).await?;
        ensure_commit_anchor(chain, &checked).await?;
        anyhow::ensure!(
            current.number >= checked.number,
            "settlement tip moved backwards"
        );
        if current.number == checked.number {
            anyhow::ensure!(
                current.hash == checked.hash,
                "settlement anchor changed during commit lookup"
            );
            return Ok(current);
        }
        let mut start = checked.number + 1;
        loop {
            let end = current.number.min(start.saturating_add(window - 1));
            anyhow::ensure!(
                last_batch_revert(&provider, *chain.address(), last_batch, start, end)
                    .await?
                    .is_none(),
                "batch {last_batch} was reverted after the commit snapshot; retry with the new history"
            );
            if end == current.number {
                break;
            }
            start = end + 1;
        }
        checked = current;
    }
    anyhow::bail!("settlement tip kept advancing during commit lookup; retry with the new history")
}

async fn live_commit_height<C, R>(
    deployment: u64,
    tip: u64,
    window: u64,
    committed_at: impl Fn(u64) -> C,
    revert_in: impl Fn(u64, u64) -> R,
) -> anyhow::Result<u64>
where
    C: Future<Output = anyhow::Result<bool>>,
    R: Future<Output = anyhow::Result<Option<u64>>>,
{
    anyhow::ensure!(
        window > 0 && deployment <= tip,
        "invalid L1 commit search bounds"
    );
    // The first probe need only find a committed block. The counter may have crossed
    // the threshold more than once. The last affecting revert makes the suffix monotone.
    let candidate = find_first_true_block(deployment, tip, &committed_at).await?;
    let mut end = tip;
    while end > candidate {
        let start = end.saturating_sub(window - 1).max(candidate + 1);
        if let Some(revert) = revert_in(start, end).await? {
            return find_first_true_block(revert, tip, committed_at).await;
        }
        end = start - 1;
    }
    Ok(candidate)
}

/// Finds first L1 block that contains batch execution event on L1 matching requested batch.
///
/// Returns latest L1 block is there is none.
pub async fn find_l1_execute_block_by_batch_number(
    zk_chain: &ZkChain<NodeProvider>,
    batch_number: u64,
) -> anyhow::Result<BlockNumber> {
    // Execution cannot be reverted, so a plain total-count predicate is safe here, unlike for
    // commits (see `find_l1_commit_block_by_batch_number`).
    let deployment_block = zk_chain.deployment_block().await?;
    find_l1_block_by_predicate(
        zk_chain.provider(),
        deployment_block,
        move |block| async move {
            let res = zk_chain.get_total_batches_executed(block.into()).await?;
            Ok(res >= batch_number)
        },
    )
    .await
}

// MessageRoot increments before emitting. The persisted cursor names the next
// root, which can still be in the future when we restart at the tip.
fn interop_cursor_reached(last_emitted: u64, next_to_import: u64) -> bool {
    last_emitted >= next_to_import.saturating_sub(1)
}

/// Resume at the last imported root's block. A fresh chain starts at block zero.
pub async fn find_l1_block_by_interop_root_id(
    bridgehub: Bridgehub<NodeProvider>,
    next_interop_root_id: u64,
) -> anyhow::Result<BlockNumber> {
    if next_interop_root_id == 0 {
        return Ok(0);
    }
    let message_root_address = bridgehub.message_root_address().await?;
    let message_root = Arc::new(MessageRoot::new(
        message_root_address,
        bridgehub.provider().clone(),
    ));
    let deployment_block = message_root.deployment_block().await?;
    find_l1_block_by_predicate(bridgehub.provider(), deployment_block, move |block| {
        let message_root = message_root.clone();
        async move {
            let res = message_root.interop_root_log_id(block.into()).await?;
            Ok(interop_cursor_reached(res, next_interop_root_id))
        }
    })
    .await
}

/// Fetches and decodes stored batch data for batch `batch_number` that is expected to have been
/// committed in `l1_block_number`, returning it together with the commit transaction hash.
/// Returns `None` if requested batch has not been committed in the given L1 block.
pub async fn fetch_stored_batch_data(
    zk_chain: &ZkChain<NodeProvider>,
    l1_block_number: BlockNumber,
    batch_number: u64,
) -> anyhow::Result<Option<(DiscoveredCommittedBatch, TxHash)>> {
    let commit_block = zk_chain
        .provider()
        .get_block_by_number(l1_block_number.into())
        .await?
        .context("missing canonical L1 commit block")?
        .header;
    let Some((commit_log, tx_hash)) = find_commit_log(
        zk_chain,
        commit_read_block(zk_chain, &commit_block),
        batch_number,
    )
    .await?
    else {
        return Ok(None);
    };
    let committed = fetch_committed_batch_data(
        zk_chain,
        tx_hash,
        l1_block_number,
        commit_block.hash,
        batch_number,
    )
    .await?;
    if committed.commit_info.first_block_number.is_some()
        || committed.commit_info.last_block_number.is_some()
    {
        validate_commit_report(&committed.commit_info, &commit_log)?;
    }
    let batch_info = committed.into_stored();

    Ok(Some((
        DiscoveredCommittedBatch {
            batch_info,
            block_range: commit_log.firstBlockNumber..=commit_log.lastBlockNumber,
        },
        tx_hash,
    )))
}

/// Resolves the executed range from the last canonical commit before execution. A
/// revert can replace a range even when the contract's stored batch hash is unchanged.
pub async fn reported_executed_batch(
    chain: &ZkChain<NodeProvider>,
    batch: u64,
    execution_height: u64,
    anchor: BlockId,
    max_blocks_to_process: u64,
) -> anyhow::Result<Option<DiscoveredCommittedBatch>> {
    let strict = chain.provider().requires_finalized_tag();
    let version = ProtocolSemanticVersion::try_from(
        chain
            .get_raw_protocol_version(execution_height.into())
            .await?,
    )?;
    if version < ProtocolSemanticVersion::new(0, 30, 0)
        || (!strict && version < ProtocolSemanticVersion::new(0, 33, 0))
    {
        return Ok(None);
    }
    let chain = ZkChain::new(
        *chain.address(),
        chain.provider().clone().without_logs_cache(),
    );
    let filter = Filter::new()
        .address(*chain.address())
        .event_signature(ReportCommittedBatchRangeZKsyncOS::SIGNATURE_HASH)
        .topic1(U256::from(batch));
    anyhow::ensure!(max_blocks_to_process > 0, "zero L1 log query window");
    let mut end = execution_height;
    let height = loop {
        let start = end.saturating_sub(max_blocks_to_process.saturating_sub(1));
        let logs = chain
            .provider()
            .get_logs(&filter.clone().from_block(start).to_block(end))
            .await?;
        let mut last = None;
        for log in logs {
            let height = log.block_number.context("commit report without height")?;
            anyhow::ensure!(
                !log.removed
                    && log.address() == *chain.address()
                    && (start..=end).contains(&height),
                "commit report outside requested range"
            );
            last = Some(height.max(last.unwrap_or(height)));
        }
        if let Some(height) = last {
            break height;
        }
        anyhow::ensure!(
            start > 0,
            "no canonical commit range for executed batch {batch}"
        );
        end = start - 1;
    };
    let header = chain
        .provider()
        .get_block_by_number(height.into())
        .await?
        .context("missing canonical block for executed commit")?
        .header;
    let (report, tx) = find_commit_log(&chain, commit_read_block(&chain, &header), batch)
        .await?
        .context("no surviving commit for executed batch")?;
    let committed = fetch_committed_batch_data(&chain, tx, height, header.hash, batch).await?;
    require_poda_finality(strict, committed.commit_info.l2_da_commitment_scheme)?;
    if !strict {
        // The batch used the network's previous DA scheme. Its existing finality policy applies.
        return Ok(None);
    }
    validate_commit_report(&committed.commit_info, &report)?;
    let stored = committed.into_stored();
    anyhow::ensure!(
        chain.stored_batch_hash(batch, anchor).await? == stored.hash(),
        "canonical commit for executed batch {batch} disagrees with settlement"
    );
    Ok(Some(DiscoveredCommittedBatch {
        batch_info: stored,
        block_range: report.firstBlockNumber..=report.lastBlockNumber,
    }))
}

pub(crate) fn validate_commit_report(
    commit: &CommitBatchInfo,
    report: &ReportCommittedBatchRangeZKsyncOS,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        commit.batch_number == report.batchNumber
            && report.firstBlockNumber <= report.lastBlockNumber
            && commit.first_block_number == Some(report.firstBlockNumber)
            && commit.last_block_number == Some(report.lastBlockNumber),
        "committed calldata and reported block range disagree for batch {}",
        commit.batch_number
    );
    Ok(())
}

pub(crate) fn require_poda_finality(
    strict: bool,
    scheme: DACommitmentScheme,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        strict || scheme != DACommitmentScheme::SyscoinPoDA,
        "Syscoin PoDA batch requires certified settlement finality; restart with the direct provider"
    );
    Ok(())
}

pub(crate) fn validate_execution_event(
    batch: &DiscoveredCommittedBatch,
    event: &IExecutor::BlockExecution,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        U256::from(batch.number()) == event.batchNumber
            && batch.batch_info.state_commitment == event.batchHash
            && batch.batch_info.commitment == event.commitment,
        "execute event disagrees with committed batch {}",
        batch.number()
    );
    Ok(())
}

pub async fn execution_counts_at(
    chain: &ZkChain<NodeProvider>,
    height: u64,
    hash: B256,
) -> anyhow::Result<(u64, u64)> {
    let header = chain
        .provider()
        .get_block_by_number(height.into())
        .await?
        .context("missing execution block")?
        .header;
    anyhow::ensure!(
        header.number == height && header.hash == hash,
        "noncanonical execution anchor at height {height}"
    );
    let parent = BlockId::hash_canonical(header.parent_hash);
    let before = if height == 0 || !chain.code_exists_at_block(parent).await? {
        0
    } else {
        chain.get_total_batches_executed(parent).await?
    };
    let after = chain
        .get_total_batches_executed(BlockId::hash_canonical(hash))
        .await?;
    Ok((before, after))
}

/// Check a complete execution-log window before changing the frontier or cursor. The
/// settlement provider must serve one coherent history; these checks detect observable
/// inconsistencies, including an empty log response despite a certified counter change.
pub async fn check_certified_execution_scan(
    chain: &ZkChain<NodeProvider>,
    from: u64,
    to: u64,
    certified: (u64, B256),
    logs: &[alloy::rpc::types::Log],
) -> anyhow::Result<()> {
    let (tip, tip_hash) = certified;
    anyhow::ensure!(
        from <= to && to <= tip,
        "execution scan outside certified history"
    );
    let mut expected = BTreeMap::from([(tip, tip_hash)]);
    let mut previous_position = None;
    for log in logs {
        let height = log.block_number.context("missing settlement log height")?;
        let hash = log.block_hash.context("missing settlement log hash")?;
        let position = (height, log.log_index.context("missing mined log index")?);
        anyhow::ensure!(
            previous_position.is_none_or(|prior| prior < position),
            "out-of-order or duplicate settlement log position"
        );
        previous_position = Some(position);
        anyhow::ensure!(
            !log.removed && (from..=to).contains(&height) && log.address() == *chain.address(),
            "invalid settlement log in certified scan"
        );
        if let Some(previous) = expected.insert(height, hash) {
            anyhow::ensure!(
                previous == hash,
                "conflicting block hashes at settlement height {height}"
            );
        }
    }
    let canonical_hash = async |height: u64| -> anyhow::Result<B256> {
        Ok(chain
            .provider()
            .get_block_by_number(height.into())
            .await?
            .context("missing settlement block")?
            .header
            .hash)
    };
    for (&height, &hash) in &expected {
        anyhow::ensure!(
            canonical_hash(height).await? == hash,
            "settlement RPC disagrees with certified scan at height {height}"
        );
    }
    let executed = async |height: u64| -> anyhow::Result<u64> {
        let hash = match expected.get(&height) {
            Some(hash) => *hash,
            None => canonical_hash(height).await?,
        };
        let anchor = BlockId::hash_canonical(hash);
        if !chain.code_exists_at_block(anchor).await? {
            return Ok(0);
        }
        Ok(chain.get_total_batches_executed(anchor).await?)
    };
    let mut count = if from == 0 {
        0
    } else {
        executed(from - 1).await?
    };
    let mut executions_at_height = BTreeMap::new();
    for log in logs
        .iter()
        .filter(|log| log.topic0() == Some(&IExecutor::BlockExecution::SIGNATURE_HASH))
    {
        count = count.checked_add(1).context("execution count overflow")?;
        let event = IExecutor::BlockExecution::decode_log(&log.inner)?.data;
        anyhow::ensure!(
            event.batchNumber == U256::from(count),
            "missing or reordered execution event for batch {count}"
        );
        let height = log.block_number.expect("already checked");
        executions_at_height
            .entry(height)
            .or_insert((count, count))
            .1 = count;
    }
    anyhow::ensure!(
        count == executed(to).await?,
        "execution logs disagree with the certified batch count at block {to}"
    );
    for (height, (first, last)) in executions_at_height {
        let (before, after) = execution_counts_at(chain, height, expected[&height]).await?;
        anyhow::ensure!(
            before == first - 1 && after == last,
            "execution events do not match their reported block {height}"
        );
    }
    Ok(())
}

/// Finds the `ReportCommittedBatchRangeZKsyncOS` commit event for `batch_number` in
/// `l1_block`, returning the decoded event together with the hash of the transaction that
/// emitted it, or `None` if no matching event is present in that block.
pub(crate) async fn find_commit_log(
    zk_chain: &ZkChain<NodeProvider>,
    l1_block: BlockId,
    batch_number: u64,
) -> anyhow::Result<Option<(Log<ReportCommittedBatchRangeZKsyncOS>, TxHash)>> {
    let filter = Filter::new().address(*zk_chain.address()).event_signature(
        Topic::default()
            .extend(ReportCommittedBatchRangeZKsyncOS::SIGNATURE_HASH)
            .extend(IExecutor::BlocksRevert::SIGNATURE_HASH),
    );
    let filter = match l1_block {
        BlockId::Hash(hash) => filter.at_block_hash(hash.block_hash),
        BlockId::Number(number) => filter.from_block(number).to_block(number),
    };
    let logs = zk_chain
        .provider()
        .clone()
        .without_logs_cache()
        .get_logs(&filter)
        .await?;
    surviving_commit_log(logs, *zk_chain.address(), l1_block, batch_number)
}

fn surviving_commit_log(
    mut logs: Vec<RpcLog>,
    address: Address,
    l1_block: BlockId,
    batch_number: u64,
) -> anyhow::Result<Option<(Log<ReportCommittedBatchRangeZKsyncOS>, TxHash)>> {
    // Revert and replacement can share a transaction, so the block-wide log index determines
    // which commit survived. Reverting higher batch numbers leaves this batch intact.
    logs.sort_unstable_by_key(|log| log.log_index);
    anyhow::ensure!(
        logs.iter().all(|log| log.log_index.is_some())
            && logs
                .windows(2)
                .all(|pair| pair[0].log_index != pair[1].log_index),
        "settlement events have missing or duplicate log positions"
    );
    for log in logs.iter().rev() {
        anyhow::ensure!(
            !log.removed && log.address() == address,
            "removed settlement log or unexpected emitter"
        );
        if let BlockId::Hash(hash) = l1_block {
            anyhow::ensure!(
                log.block_hash == Some(hash.block_hash),
                "settlement log returned for a different block than requested"
            );
        }
        if let BlockId::Number(alloy::eips::BlockNumberOrTag::Number(height)) = l1_block {
            anyhow::ensure!(
                log.block_number == Some(height),
                "settlement log returned for a different height than requested"
            );
        }
        match log.topic0() {
            Some(signature) if *signature == IExecutor::BlocksRevert::SIGNATURE_HASH => {
                if IExecutor::BlocksRevert::decode_log(&log.inner)?.totalBatchesCommitted
                    < batch_number
                {
                    return Ok(None);
                }
            }
            Some(signature) if *signature == ReportCommittedBatchRangeZKsyncOS::SIGNATURE_HASH => {
                let batch_log = ReportCommittedBatchRangeZKsyncOS::decode_log(&log.inner)?;
                if batch_log.batchNumber == batch_number {
                    let tx_hash = log
                        .transaction_hash
                        .context("indexed log without tx hash")?;
                    return Ok(Some((batch_log, tx_hash)));
                }
            }
            _ => anyhow::bail!("unexpected settlement event signature"),
        }
    }
    Ok(None)
}

/// Resolves a batch from the commit transaction and its matching L1 events.
/// Retries if the transaction is pending (exists but has no block number yet) or not yet visible.
pub async fn fetch_committed_batch_data(
    zk_chain: &ZkChain<NodeProvider>,
    tx_hash: TxHash,
    l1_block_number: BlockNumber,
    l1_block_hash: B256,
    batch_number: u64,
) -> Result<CommittedBatchInfo, L1WatcherError> {
    // Transaction and logs can lag independently behind a load-balanced RPC.
    let tx_fut = fetch_commit_batch_info(
        zk_chain,
        tx_hash,
        l1_block_number,
        l1_block_hash,
        batch_number,
    );

    // Recover the upgrade hash from this commit, even if a different upgrade is now active.
    let log_fut = fetch_commit_events(
        zk_chain,
        tx_hash,
        l1_block_number,
        l1_block_hash,
        batch_number,
    );

    let (calldata, events) = tokio::try_join!(tx_fut, log_fut)?;
    events
        .checked_batch(calldata)
        .map_err(L1WatcherError::Other)
}

pub(crate) struct CommitEvents {
    pub commit: IExecutor::BlockCommit,
    pub protocol: Option<IExecutor::ReportCommittedBatchProtocolVersion>,
}

impl CommitEvents {
    pub(crate) fn checked_batch(
        &self,
        calldata: CommitCalldata,
    ) -> anyhow::Result<CommittedBatchInfo> {
        let commit_info = calldata.commit_batch_info;
        let number = commit_info.batch_number;
        anyhow::ensure!(
            self.commit.batchNumber == U256::from(number)
                && self.commit.batchHash == commit_info.new_state_commitment,
            "BlockCommit disagrees with calldata for batch {number}"
        );

        // Older deployments may have no protocol event and store only the output hash.
        if calldata.encoding_version != V33_ENCODING_VERSION {
            if let Some(report) = &self.protocol {
                anyhow::ensure!(
                    ProtocolSemanticVersion::try_from(report.protocolVersion)?.minor < 33,
                    "legacy commit encoding for batch {number} with a config-bound protocol"
                );
            }
            return Ok(CommittedBatchInfo {
                commit_info,
                commitment: self.commit.commitment,
            });
        }

        let report = self.protocol.as_ref().with_context(|| {
            format!("missing ReportCommittedBatchProtocolVersion for batch {number}")
        })?;
        let protocol_version = ProtocolSemanticVersion::try_from(report.protocolVersion)?;
        anyhow::ensure!(
            report.batchNumber == number && protocol_version.minor == 33,
            "inconsistent protocol report for config-bound batch {number}"
        );
        // The decoder already checked the local config. Rebuild the full statement from
        // the decoded parent and the historical upgrade, without hashing BlockCommit twice.
        let batch = PendingBatchInfo {
            commit_info,
            upgrade_tx_hash: (!report.upgradeTxHash.is_zero()).then_some(report.upgradeTxHash),
            protocol_version,
        }
        .into_committed(calldata.stored_batch_info.state_commitment);
        anyhow::ensure!(
            batch.commitment == self.commit.commitment,
            "config-bound commitment mismatch for batch {number}"
        );
        Ok(batch)
    }
}

async fn fetch_commit_events(
    zk_chain: &ZkChain<NodeProvider>,
    tx_hash: TxHash,
    l1_block_number: BlockNumber,
    l1_block_hash: B256,
    batch_number: u64,
) -> Result<CommitEvents, L1WatcherError> {
    // SYSCOIN: A cached numeric range can still describe the old branch after the report is
    // read from the new branch. Fetch the nested event from that report's exact block instead.
    let filter = Filter::new()
        .address(*zk_chain.address())
        .event_signature(vec![
            IExecutor::BlockCommit::SIGNATURE_HASH,
            IExecutor::ReportCommittedBatchProtocolVersion::SIGNATURE_HASH,
        ])
        .topic1(U256::from(batch_number))
        .at_block_hash(l1_block_hash);
    (|| async {
        let mut logs = zk_chain.provider().uncached_mined_logs(&filter).await?;
        logs.sort_unstable_by_key(|log| log.log_index);
        let mut commit = None;
        let mut protocol = None;
        // Recommits in the same block can carry a different upgrade hash.
        for log in logs.into_iter().filter(|log| {
            log.transaction_hash == Some(tx_hash)
                && log.block_number == Some(l1_block_number)
                && log.block_hash == Some(l1_block_hash)
                && log.log_index.is_some()
        }) {
            match log.topic0() {
                Some(topic) if *topic == IExecutor::BlockCommit::SIGNATURE_HASH => {
                    commit = Some(IExecutor::BlockCommit::decode_log(&log.inner)?.data);
                }
                Some(topic) if *topic == IExecutor::ReportCommittedBatchProtocolVersion::SIGNATURE_HASH => {
                    protocol = Some(IExecutor::ReportCommittedBatchProtocolVersion::decode_log(&log.inner)?.data);
                }
                topic => return Err(L1WatcherError::Other(anyhow::anyhow!(
                    "unexpected event topic in commit lookup: {topic:?}"
                ))),
            }
        }
        let commit = commit.ok_or_else(|| {
            L1WatcherError::Other(anyhow::anyhow!(
                "`BlockCommit` event for batch {batch_number} from commit tx {tx_hash} not found in L1 block {l1_block_number} ({l1_block_hash})"
            ))
        })?;
        Ok::<_, L1WatcherError>(CommitEvents { commit, protocol })
    })
    .retry(COMMIT_DATA_RETRY_POLICY)
    .await
}

/// Reads the mined commit and its parent from the same calldata. Retries while the
/// transaction is pending or not yet visible.
pub(crate) async fn fetch_commit_batch_info(
    zk_chain: &ZkChain<NodeProvider>,
    tx_hash: TxHash,
    l1_block_number: BlockNumber,
    l1_block_hash: B256,
    batch_number: u64,
) -> Result<CommitCalldata, L1WatcherError> {
    let tx = (|| async {
        let tx = zk_chain
            .provider()
            .get_transaction_by_hash(tx_hash)
            .await
            .map_err(|e| L1WatcherError::Other(e.into()))?
            .ok_or_else(|| {
                L1WatcherError::Other(anyhow::anyhow!("commit tx {tx_hash} not found"))
            })?;
        if tx.tx_hash() != tx_hash
            || tx.block_number != Some(l1_block_number)
            || tx.block_hash != Some(l1_block_hash)
        {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "commit tx {tx_hash} is not mined in the reported block {l1_block_number} ({l1_block_hash})"
            )));
        }
        Ok::<_, L1WatcherError>(tx)
    })
    .retry(COMMIT_DATA_RETRY_POLICY)
    .await?;

    let calldata = CommitCalldata::decode(tx.input()).map_err(L1WatcherError::Other)?;
    let chain_address = calldata.chain_address;
    let commit_batch_info = &calldata.commit_batch_info;
    // SYSCOIN: the outer transaction can target a validator that serves many chains.
    if chain_address != *zk_chain.address() {
        return Err(L1WatcherError::Other(anyhow::anyhow!(
            "commit tx {tx_hash} encodes chain {chain_address} but {} was expected",
            zk_chain.address()
        )));
    }
    if commit_batch_info.batch_number != batch_number {
        return Err(L1WatcherError::Other(anyhow::anyhow!(
            "commit tx {tx_hash} encodes batch {} but batch {batch_number} was expected",
            commit_batch_info.batch_number
        )));
    }
    Ok(calldata)
}

#[cfg(test)]
mod tests {
    use super::{
        Address, B256, BlockId, IExecutor, ReportCommittedBatchRangeZKsyncOS, RpcLog, SolEvent,
        U256, find_first_true_block, live_commit_height, surviving_commit_log,
    };

    #[tokio::test]
    async fn nested_commit_ignores_old_branch_at_the_same_height_and_tx() {
        use super::fetch_commit_events;
        use alloy::network::EthereumWallet;
        use alloy::providers::ProviderBuilder;
        use alloy::transports::mock::Asserter;
        use zksync_os_contract_interface::ZkChain;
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
        let emitter = Address::repeat_byte(7);
        let chain = ZkChain::new(emitter, provider);
        let tx = B256::repeat_byte(8);
        let old_hash = B256::repeat_byte(9);
        let new_hash = B256::repeat_byte(10);
        let event = |hash, commitment| RpcLog {
            inner: alloy::primitives::Log {
                address: emitter,
                data: IExecutor::BlockCommit {
                    batchNumber: U256::from(3),
                    batchHash: B256::ZERO,
                    commitment,
                }
                .encode_log_data(),
            },
            block_number: Some(42),
            block_hash: Some(hash),
            transaction_hash: Some(tx),
            log_index: Some(1),
            ..RpcLog::default()
        };
        let old = event(old_hash, B256::repeat_byte(11));
        let current = event(new_hash, B256::repeat_byte(12));
        calls.push_success(&vec![old]);
        calls.push_success(&vec![current]);

        let matched = fetch_commit_events(&chain, tx, 42, new_hash, 3)
            .await
            .unwrap();
        assert_eq!(matched.commit.commitment, B256::repeat_byte(12));
        assert!(calls.read_q().is_empty());
    }

    #[test]
    fn interop_restart_does_not_require_a_future_root() {
        use super::interop_cursor_reached;
        assert!(interop_cursor_reached(0, 0));
        assert!(interop_cursor_reached(0, 1));
        assert!(!interop_cursor_reached(1, 3));
        assert!(interop_cursor_reached(2, 3));
        assert!(interop_cursor_reached(3, 3));
    }

    #[test]
    fn same_block_commit_revert_and_recommit_selects_only_the_surviving_range() {
        let block_hash = B256::repeat_byte(1);
        let tx_hash = B256::repeat_byte(2);
        let log = |data, index| RpcLog {
            inner: alloy::primitives::Log {
                address: Address::ZERO,
                data,
            },
            block_hash: Some(block_hash),
            transaction_hash: Some(tx_hash),
            log_index: Some(index),
            ..RpcLog::default()
        };
        let commit = |first, last, index| {
            log(
                ReportCommittedBatchRangeZKsyncOS {
                    batchNumber: 7,
                    firstBlockNumber: first,
                    lastBlockNumber: last,
                }
                .encode_log_data(),
                index,
            )
        };
        let revert = |kept: u64, index| {
            log(
                IExecutor::BlocksRevert {
                    totalBatchesCommitted: U256::from(kept),
                    totalBatchesVerified: U256::ZERO,
                    totalBatchesExecuted: U256::ZERO,
                }
                .encode_log_data(),
                index,
            )
        };
        let select = |logs| {
            surviving_commit_log(logs, Address::ZERO, BlockId::hash_canonical(block_hash), 7)
        };
        let original = commit(70, 79, 3);
        let rollback = revert(6, 5);
        let mut replacement = commit(80, 95, 7);
        let replacement_tx = B256::repeat_byte(3);
        replacement.transaction_hash = Some(replacement_tx);
        let higher_batch_rollback = revert(7, 9);

        let (matched, hash) = select(vec![
            replacement.clone(),
            higher_batch_rollback,
            rollback.clone(),
            original.clone(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            (matched.firstBlockNumber, matched.lastBlockNumber, hash),
            (80, 95, replacement_tx)
        );
        assert!(select(vec![rollback, original]).unwrap().is_none());
        assert!(
            select(vec![replacement.clone(), revert(6, 8)])
                .unwrap()
                .is_none()
        );
        assert!(select(vec![replacement, revert(6, 7)]).is_err());
    }

    #[tokio::test]
    async fn finds_current_commit_across_window_boundaries() {
        use std::cell::RefCell;
        let query = RefCell::new(Vec::new());
        // B1 first committed at 10, withdrawn at 80, identically committed again at 90.
        let resolved = live_commit_height(
            1,
            110,
            10,
            |height| std::future::ready(Ok((10..80).contains(&height) || height >= 90)),
            |start, end| {
                query.borrow_mut().push((start, end));
                std::future::ready(Ok((start..=end).contains(&80).then_some(80)))
            },
        )
        .await
        .unwrap();
        assert_eq!(resolved, 90);
        assert!(
            query
                .borrow()
                .iter()
                .all(|(start, end)| start <= end && end - start < 10)
        );
        assert_eq!(query.borrow()[0], (101, 110));
        assert!(query.borrow().contains(&(71, 80)));
        let simple = live_commit_height(
            1,
            110,
            10,
            |height| std::future::ready(Ok(height >= 10)),
            |_, _| std::future::ready(Ok(None)),
        )
        .await
        .unwrap();
        assert_eq!(simple, 10);
    }

    use std::sync::Mutex;

    /// Runs the search against a synthetic monotonic predicate (`block >= first_true`) and
    /// returns the result along with every probed block.
    fn search_with_probes(start: u64, latest: u64, first_true: u64) -> (u64, Vec<u64>) {
        let probes = Mutex::new(Vec::new());
        let result = futures::executor::block_on(find_first_true_block(start, latest, |block| {
            probes.lock().unwrap().push(block);
            async move { Ok(block >= first_true) }
        }))
        .unwrap();
        (result, probes.into_inner().unwrap())
    }

    #[test]
    fn finds_transition_near_tip_with_few_shallow_probes() {
        let (result, probes) = search_with_probes(9_200_000, 11_270_000, 11_269_900);
        assert_eq!(result, 11_269_900);
        // Bracketing from the tip must beat a full-range binary search (~21 probes here) and
        // stay within recent blocks.
        assert!(
            probes.len() <= 15,
            "took {} probes: {probes:?}",
            probes.len()
        );
        assert!(probes.iter().all(|&block| block >= 11_260_000));
    }

    #[test]
    fn finds_deep_transition() {
        let (result, probes) = search_with_probes(0, 11_270_000, 42);
        assert_eq!(result, 42);
        assert!(probes.iter().all(|&block| block <= 11_270_000));
    }

    #[test]
    fn returns_start_when_predicate_true_everywhere() {
        let (result, _) = search_with_probes(9_200_000, 11_270_000, 0);
        assert_eq!(result, 9_200_000);
    }

    #[test]
    fn returns_latest_when_transition_at_latest() {
        let (result, _) = search_with_probes(0, 11_270_000, 11_270_000);
        assert_eq!(result, 11_270_000);
    }

    #[test]
    fn probes_never_go_below_start() {
        let (result, probes) = search_with_probes(11_269_000, 11_270_000, 11_269_500);
        assert_eq!(result, 11_269_500);
        assert!(probes.iter().all(|&block| block >= 11_269_000));
    }

    #[test]
    fn handles_start_equal_to_latest() {
        let (result, probes) = search_with_probes(5, 5, 3);
        assert_eq!(result, 5);
        assert!(probes.is_empty());
    }
}
