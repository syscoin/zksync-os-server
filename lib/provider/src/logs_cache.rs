use crate::metrics::{LogsCacheLabels, METRICS};
use alloy::eips::BlockNumberOrTag;
use alloy::network::{Ethereum, Network};
use alloy::primitives::{B256, Bloom};
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::{Filter, Log};
use alloy::transports::{TransportErrorKind, TransportResult};
use futures::future::BoxFuture;
use std::{collections::VecDeque, mem, sync::Arc};
use tokio::sync::{RwLock, watch};

const MAX_CACHED_LOG_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug)]
struct CachedBlockLogs {
    hash: B256,
    logs: Vec<Log>,
    approx_bytes: usize,
}

impl CachedBlockLogs {
    fn new(hash: B256, logs: Vec<Log>) -> Self {
        let approx_bytes = mem::size_of::<Self>()
            + logs.capacity() * mem::size_of::<Log>()
            + logs
                .iter()
                .map(|log| mem::size_of_val(log.topics()) + log.data().data.len())
                .sum::<usize>();
        Self {
            hash,
            logs,
            approx_bytes,
        }
    }
}

/// In-memory cache for logs from recent blocks.
/// Logs from `capacity` most recent blocks are stored.
/// New blocks are added with `push_head`.
/// For reorg handling & detection `cached_hash` function is provided.
#[derive(Debug)]
struct RecentLogs {
    /// The maximum number of blocks to store in the cache.
    capacity: usize,
    max_bytes: usize,
    /// The chain head current cache corresponds to.
    synced_with_hash: B256,
    first_block: Option<u64>,
    /// Logs & block hashes for blocks from `first_block` to `first_block + blocks.len() - 1`
    blocks: VecDeque<CachedBlockLogs>,
    /// Approximate retained size of cached log payloads in bytes.
    approx_bytes: usize,
}

impl RecentLogs {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            max_bytes: MAX_CACHED_LOG_BYTES,
            synced_with_hash: B256::ZERO,
            first_block: None,
            blocks: VecDeque::new(),
            approx_bytes: 0,
        }
    }

    /// If the cache contains all blocks from `from_block` to `to_block`.
    /// Returns an iterator over the logs from these blocks
    /// Otherwise returns `None`
    fn cached_logs_in_range(
        &self,
        from_block: u64,
        to_block: u64,
    ) -> Option<impl Iterator<Item = &Log>> {
        if !self.contains_range(from_block, to_block) {
            return None;
        }

        let first_block = self.first_block?;
        let from_offset = (from_block - first_block) as usize;
        let to_offset = (to_block - first_block) as usize;

        Some(
            self.blocks
                .range(from_offset..=to_offset)
                .flat_map(|cached_block| cached_block.logs.iter()),
        )
    }

    /// Returns the hash of the block at depth `block_number` according to the cache, if present.
    ///
    /// Can differ from current canonical chain. This is used for reorg handling.
    fn cached_hash(&self, block_number: u64) -> Option<B256> {
        let first_block = self.first_block?;
        let offset = block_number.checked_sub(first_block)? as usize;
        self.blocks.get(offset).map(|block| block.hash)
    }

    /// Adds information about a new block to the cache.
    /// If the cache contains blocks with height at least `number` they will be discarded/reverted.
    /// Returns an error if after reverts adding this block results in non-continuous block numbers.
    ///
    /// This function does not verify that previous block's hash matches the parent_hash of the new
    /// one. This should be done by the user.
    fn push_head(&mut self, number: u64, hash: B256, logs: Vec<Log>) -> TransportResult<()> {
        if self.capacity == 0 {
            return Ok(());
        }
        while self
            .latest_block()
            .is_some_and(|latest_block| latest_block >= number)
        {
            let removed = self
                .blocks
                .pop_back()
                .expect("cache tail must exist when latest_block() is present");
            self.approx_bytes -= removed.approx_bytes;
        }
        if let Some(latest_block) = self.latest_block()
            && latest_block.checked_add(1) != Some(number)
        {
            return Err(TransportErrorKind::custom_str(
                "recent logs cache cannot append a non-contiguous block",
            ));
        }

        if self.blocks.is_empty() {
            self.first_block = Some(number);
        }
        let cached_block = CachedBlockLogs::new(hash, logs);
        // A single oversized block creates a gap. Range queries spanning it
        // must fall back to the RPC rather than return an incomplete result.
        if cached_block.approx_bytes > self.max_bytes {
            self.blocks.clear();
            self.first_block = None;
            self.approx_bytes = 0;
            return Ok(());
        }
        self.approx_bytes += cached_block.approx_bytes;
        self.blocks.push_back(cached_block);
        while self.blocks.len() > self.capacity || self.approx_bytes > self.max_bytes {
            let removed = self
                .blocks
                .pop_front()
                .expect("cache head must exist when capacity eviction runs");
            self.approx_bytes -= removed.approx_bytes;
            *self
                .first_block
                .as_mut()
                .expect("first_block must be present when cache contains blocks") += 1;
        }
        Ok(())
    }

    /// Largest `block_number` that is present in the cache.
    fn latest_block(&self) -> Option<u64> {
        Some(self.first_block? + (self.blocks.len().checked_sub(1)? as u64))
    }

    /// Check if all blocks in the range are present in the cache.
    fn contains_range(&self, from_block: u64, to_block: u64) -> bool {
        let (Some(first), Some(last)) = (self.first_block, self.latest_block()) else {
            return false;
        };
        from_block <= to_block && from_block >= first && to_block <= last
    }
}

/// This structure exposes get_logs with signature identical to provider.get_logs.
/// And should be used by watchers to get recent blocks instead of the provider. As it reduces the
/// number of RPC calls/RPC cost.
///
/// Currently, it reads all the logs for new blocks in one call.
/// Both the block count and the retained log payload size bound the cache.
#[derive(Clone)]
pub(crate) struct LogsCache {
    latest_blocks: watch::Receiver<<Ethereum as Network>::HeaderResponse>,
    metric_labels: LogsCacheLabels,
    recent: Arc<RwLock<RecentLogs>>,
}

impl LogsCache {
    pub(crate) fn new(
        latest_blocks: watch::Receiver<<Ethereum as Network>::HeaderResponse>,
        capacity: usize,
        chain_id: u64,
    ) -> Self {
        Self {
            latest_blocks,
            metric_labels: LogsCacheLabels(chain_id),
            recent: Arc::new(RwLock::new(RecentLogs::new(capacity))),
        }
    }

    /// Identical to alloy's get_logs but with caching optimizations.
    pub async fn get_logs(
        &self,
        provider: &RootProvider<Ethereum>,
        filter: &Filter,
    ) -> TransportResult<Vec<Log>> {
        if let Err(err) = self.synchronize_if_needed(provider).await {
            tracing::warn!(
                ?err,
                "Recent logs cache synchronization failed; Clearing cache & not using it for this request."
            );
            let mut recent = self.recent.write().await;
            let capacity = recent.capacity;
            *recent = RecentLogs::new(capacity);
            METRICS[&self.metric_labels].approx_memory.set(0);
        }

        let cached_logs = if let (Some(from_block), Some(to_block)) = filter.extract_block_range() {
            self.recent
                .read()
                .await
                .cached_logs_in_range(from_block, to_block)
                .map(|logs| {
                    logs.filter(|log| filter.rpc_matches(log))
                        .cloned()
                        .collect()
                })
        } else {
            None
        };

        if let Some(cached_logs) = cached_logs {
            METRICS[&self.metric_labels].hits.inc();
            Ok(cached_logs)
        } else {
            METRICS[&self.metric_labels].fallbacks.inc();
            provider.get_logs(filter).await
        }
    }

    /// If the chain head has changed, check for reorgs & add new blocks.
    async fn synchronize_if_needed(
        &self,
        provider: &RootProvider<Ethereum>,
    ) -> TransportResult<()> {
        let latest_snapshot = self.latest_blocks.borrow().clone();

        let latest_hash = latest_snapshot.hash;
        if self.recent.read().await.synced_with_hash == latest_hash {
            return Ok(());
        }

        let mut recent = self.recent.write().await;
        if recent.synced_with_hash != latest_hash && recent.capacity > 0 {
            let target_head = latest_snapshot.number;
            // On a cold cache, start from the current head instead of backfilling `capacity`
            // historical blocks
            let floor = if recent.first_block.is_none() {
                target_head
            } else {
                target_head.saturating_sub(recent.capacity as u64 - 1)
            };
            self.update_block(
                provider,
                &mut recent,
                target_head,
                floor,
                Some(latest_snapshot),
            )
            .await?;
        }
        recent.synced_with_hash = latest_hash;
        Ok(())
    }

    /// Recursive helper that adds new blocks to the recent logs cache & handles reorgs.
    fn update_block<'a>(
        &'a self,
        provider: &'a RootProvider<Ethereum>,
        recent: &'a mut RecentLogs,
        block_number: u64,
        floor: u64,
        header_hint: Option<<Ethereum as Network>::HeaderResponse>,
    ) -> BoxFuture<'a, TransportResult<()>> {
        Box::pin(async move {
            if block_number < floor {
                return Ok(());
            }

            // Ensure the parent block is cached before fetching this one.
            let has_parent = block_number > floor;
            if has_parent && recent.cached_hash(block_number - 1).is_none() {
                self.update_block(provider, recent, block_number - 1, floor, None)
                    .await?;
            }

            let header = if let Some(header) = header_hint {
                header
            } else {
                provider
                    .get_block_by_number(BlockNumberOrTag::Number(block_number))
                    .await?
                    .ok_or_else(|| TransportErrorKind::custom_str("block not found"))?
                    .header
            };
            if header.number != block_number {
                return Err(TransportErrorKind::custom_str(
                    "RPC returned a different header height",
                ));
            }
            let logs = provider
                .get_logs(&Filter::new().at_block_hash(header.hash))
                .await?;
            if logs.iter().any(|log| {
                log.removed
                    || log.block_number != Some(block_number)
                    || log.block_hash != Some(header.hash)
            }) {
                return Err(TransportErrorKind::custom_str(
                    "RPC returned logs outside the requested block",
                ));
            }
            // A very rare corner case is introduced here.
            // We get `header`. Reorg happens before we get `logs`. Some RPCs would return
            // empty list(instead of proper logs) or an error.
            if logs.is_empty() && header.logs_bloom != Bloom::ZERO {
                return Err(TransportErrorKind::custom_str(
                    "RPC returned empty logs, but the block has logs. Most likely due to reorg.",
                ));
            }

            // Reorg check: our cached parent hash doesn't match the block's parent_hash.
            let parent_hash_mismatch = has_parent
                && recent
                    .cached_hash(block_number - 1)
                    .is_some_and(|hash| hash != header.parent_hash);
            if parent_hash_mismatch {
                self.update_block(provider, recent, block_number - 1, floor, None)
                    .await?;
            }

            recent.push_head(block_number, header.hash, logs)?;
            METRICS[&self.metric_labels].blocks_loaded.inc();
            METRICS[&self.metric_labels]
                .approx_memory
                .set(recent.approx_bytes);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use alloy::providers::ProviderBuilder;
    use alloy::rpc::types::Block;
    use alloy::transports::mock::Asserter;

    #[tokio::test]
    async fn numeric_log_cache_can_lag_a_replaced_block() {
        let old_hash = B256::repeat_byte(1);
        let new_hash = B256::repeat_byte(2);
        let tx_hash = B256::repeat_byte(3);
        let log = |hash| Log {
            block_number: Some(42),
            block_hash: Some(hash),
            transaction_hash: Some(tx_hash),
            ..Log::default()
        };
        let mut old_head: Block = Block::default();
        old_head.header.inner.number = 42;
        old_head.header.hash = old_hash;
        let (_head_tx, head_rx) = watch::channel(old_head.header);
        let cache = LogsCache::new(head_rx, 4, 57);
        {
            let mut recent = cache.recent.write().await;
            recent.push_head(42, old_hash, vec![log(old_hash)]).unwrap();
            recent.synced_with_hash = old_hash;
        }
        let calls = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(calls.clone());

        // SYSCOIN: Before the header watcher notices the reorg, a numeric query can hit the
        // old branch even though the RPC already serves the new branch at that height.
        assert_eq!(
            cache
                .get_logs(provider.root(), &Filter::new().from_block(42).to_block(42))
                .await
                .unwrap(),
            vec![log(old_hash)]
        );
        calls.push_success(&vec![log(new_hash)]);
        assert_eq!(
            cache
                .get_logs(provider.root(), &Filter::new().at_block_hash(new_hash))
                .await
                .unwrap(),
            vec![log(new_hash)]
        );
        assert!(calls.read_q().is_empty());
    }

    #[test]
    fn payload_eviction_preserves_contiguous_coverage_and_recovers_after_a_gap() {
        let mut recent = RecentLogs::new(128);
        recent.max_bytes = 2 * CachedBlockLogs::new(B256::ZERO, vec![]).approx_bytes;
        for height in 1..=3 {
            recent.push_head(height, B256::ZERO, vec![]).unwrap();
        }
        assert!(!recent.contains_range(1, 3));
        assert!(recent.contains_range(2, 3));
        recent
            .push_head(4, B256::ZERO, vec![Log::default(); 3])
            .unwrap();
        assert!(recent.cached_logs_in_range(4, 4).is_none());
        assert_eq!(recent.approx_bytes, 0);
        recent.push_head(5, B256::ZERO, vec![]).unwrap();
        assert!(recent.contains_range(5, 5));
        assert!(!recent.contains_range(4, 5));
    }
}
