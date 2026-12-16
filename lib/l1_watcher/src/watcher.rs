use crate::metrics::METRICS;
use crate::{L1WatcherConfig, ProcessRawEvents};
use alloy::primitives::{Address, B256, BlockNumber};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, Log, ValueOrArray};
use alloy::sol_types::SolEvent;
use futures::future::BoxFuture;
use std::time::Duration;
use zksync_os_provider::NodeProvider;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockBoundary {
    Confirmed { confirmations: BlockNumber },
    Finalized,
    RequiredFinalized,
}

/// Boxed async closure that turns a starting point `S` into a concrete start block and the
/// processor `P` that consumes it.
type ResolveStartFn<S, P> =
    Box<dyn FnOnce(S) -> BoxFuture<'static, anyhow::Result<(BlockNumber, P)>> + Send + Sync>;

/// Deferred constructor for an [`L1Watcher`]: holds the watcher's static dependencies and turns
/// a starting point `S` into a ready-to-run watcher once that starting point is finally known.
///
/// Constructing a resolver only requires static dependencies; the provider-dependent binary
/// search that turns a starting point (a priority id, batch number, protocol version, …) into a
/// concrete `next_block` — together with the processor `P` that consumes the resolved start
/// point — is deferred into the `resolve_start` closure and invoked by
/// [`resolve`](Self::resolve). This lets watchers be created in one place and started in
/// another, once the first replayed block is known.
pub struct StartResolver<S, P> {
    provider: NodeProvider,
    address: ValueOrArray<Address>,
    /// `Some(eb)` makes the watcher exit once the cursor passes `eb`. `None` runs forever.
    end_block: Option<BlockNumber>,
    max_blocks_to_process: u64,
    block_boundary: BlockBoundary,
    resolve_start: ResolveStartFn<S, P>,
}

impl<S, P: ProcessRawEvents> StartResolver<S, P> {
    pub(crate) fn new<Fut>(
        config: L1WatcherConfig,
        provider: NodeProvider,
        address: ValueOrArray<Address>,
        end_block: Option<BlockNumber>,
        resolve_start: impl FnOnce(S) -> Fut + Send + Sync + 'static,
    ) -> Self
    where
        Fut: Future<Output = anyhow::Result<(BlockNumber, P)>> + Send + 'static,
    {
        Self {
            provider,
            address,
            end_block,
            max_blocks_to_process: config.max_blocks_to_process,
            block_boundary: BlockBoundary::Confirmed {
                confirmations: config.confirmations,
            },
            resolve_start: Box::new(move |start| Box::pin(resolve_start(start))),
        }
    }

    /// Like [`new`](Self::new), but tails the finalized boundary so the produced watcher only
    /// reacts to irreversibly observed events.
    pub(crate) fn new_finalized<Fut>(
        config: L1WatcherConfig,
        provider: NodeProvider,
        address: ValueOrArray<Address>,
        end_block: Option<BlockNumber>,
        resolve_start: impl FnOnce(S) -> Fut + Send + Sync + 'static,
    ) -> Self
    where
        Fut: Future<Output = anyhow::Result<(BlockNumber, P)>> + Send + 'static,
    {
        let block_boundary = if provider.requires_finalized_tag() {
            BlockBoundary::RequiredFinalized
        } else {
            BlockBoundary::Finalized
        };
        Self {
            provider,
            address,
            end_block,
            max_blocks_to_process: config.max_blocks_to_process,
            block_boundary,
            resolve_start: Box::new(move |start| Box::pin(resolve_start(start))),
        }
    }

    pub(crate) fn new_required_finalized<Fut>(
        config: L1WatcherConfig,
        provider: NodeProvider,
        address: ValueOrArray<Address>,
        resolve_start: impl FnOnce(S) -> Fut + Send + Sync + 'static,
    ) -> Self
    where
        Fut: Future<Output = anyhow::Result<(BlockNumber, P)>> + Send + 'static,
    {
        let mut resolver = Self::new_finalized(config, provider, address, None, resolve_start);
        resolver.block_boundary = BlockBoundary::RequiredFinalized;
        resolver
    }

    /// Resolves the starting point into a concrete start block and processor, producing a
    /// ready-to-run [`L1Watcher`].
    pub async fn resolve(self, start: S) -> anyhow::Result<L1Watcher<P>> {
        let Self {
            provider,
            address,
            end_block,
            max_blocks_to_process,
            block_boundary,
            resolve_start,
        } = self;
        let (next_block, processor) = resolve_start(start).await?;
        let provider = if block_boundary == BlockBoundary::RequiredFinalized {
            provider.without_logs_cache()
        } else {
            provider
        };
        Ok(L1Watcher {
            provider,
            address,
            next_block,
            end_block,
            max_blocks_to_process,
            block_boundary,
            processor,
        })
    }

    /// Resolves the starting point and runs the produced watcher. A failure to resolve the
    /// start block is fatal (panics), matching the previous behavior where resolution happened
    /// at construction.
    pub async fn run(self, start: S) {
        self.resolve(start)
            .await
            .expect("failed to resolve L1 watcher start block")
            .run()
            .await;
    }
}

/// An abstract watcher for events.
/// Handles polling for new blocks and extracting logs,
/// while delegating the actual event processing to the processor `P`.
///
/// Produced by [`StartResolver::resolve`] once the starting point has been resolved into a
/// concrete `next_block` and processor. May be run unbounded (live tail) or bounded by
/// `end_block`.
pub struct L1Watcher<P> {
    provider: NodeProvider,
    address: ValueOrArray<Address>,
    next_block: BlockNumber,
    /// `Some(eb)` makes the watcher exit `run` once `next_block > eb`. `None` runs forever.
    end_block: Option<BlockNumber>,
    max_blocks_to_process: u64,
    block_boundary: BlockBoundary,
    processor: P,
}

impl<P: ProcessRawEvents> L1Watcher<P> {
    /// Builds a watcher for a single pre-resolved segment, tailing the confirmed boundary
    /// (`latest - confirmations`). Unlike a finalized-boundary watcher, it reacts to an
    /// event within `confirmations` blocks instead of waiting out finality.
    pub(crate) fn new_confirmed(
        config: L1WatcherConfig,
        provider: NodeProvider,
        address: ValueOrArray<Address>,
        next_block: BlockNumber,
        end_block: Option<BlockNumber>,
        processor: P,
    ) -> Self {
        Self {
            provider,
            address,
            next_block,
            end_block,
            max_blocks_to_process: config.max_blocks_to_process,
            block_boundary: BlockBoundary::Confirmed {
                confirmations: config.confirmations,
            },
            processor,
        }
    }

    /// Polls for new events.
    ///
    /// For unbounded watchers (`end_block = None`) this never returns; for bounded watchers
    /// it returns once the cursor passes `end_block`.
    pub async fn run(mut self) {
        let mut headers = match self.block_boundary {
            BlockBoundary::Confirmed { .. } => self.provider.latest_header_watcher().await,
            BlockBoundary::Finalized => self.provider.finalized_header_watcher().await,
            BlockBoundary::RequiredFinalized => {
                self.provider.required_finalized_header_watcher().await
            }
        };

        let mut previous = None;
        loop {
            let header = headers.borrow_and_update().clone();
            let cap = match self.end_block {
                // Closed segment: `end_block` was already resolved against a finalized/executed
                // batch, so the confirmation/finalization window doesn't apply and we don't need
                // an additional RPC.
                Some(end_block) => end_block,
                None => {
                    let number = header.number;
                    match self.block_boundary {
                        BlockBoundary::Confirmed { confirmations } => {
                            number.saturating_sub(confirmations)
                        }
                        BlockBoundary::Finalized | BlockBoundary::RequiredFinalized => number,
                    }
                }
            };

            let certified = (self.block_boundary == BlockBoundary::RequiredFinalized)
                .then_some((header.number, header.hash));
            // SYSCOIN: a direct child preserves the previous prefix. A fork or a missed
            // notification can change an already delivered log even if the counts match.
            let linked = extends(previous, header.number, header.parent_hash);
            previous = Some((header.number, header.hash));
            if let Err(e) = self.poll(cap, certified, linked).await {
                tracing::error!("l1 watcher fatal error: {e}");
                panic!("watcher failed: {e}");
            }

            if let Some(end_block) = self.end_block
                && self.next_block > end_block
            {
                return;
            }

            if let Err(e) = headers.changed().await {
                tracing::error!("l1 watcher header watcher closed unexpectedly: {e}");
                panic!("l1 watcher header watcher closed unexpectedly: {e}");
            }
        }
    }

    pub(super) async fn poll(
        &mut self,
        mut cap: BlockNumber,
        certified: Option<(u64, B256)>,
        linked: bool,
    ) -> Result<(), L1WatcherError> {
        let mut uncached = self.block_boundary == BlockBoundary::RequiredFinalized;
        if !linked && let Some(anchor) = self.processor.delivered_block() {
            // The new head may have moved behind the scan cursor. Check even on idle polls.
            require_anchor(&self.provider, anchor).await?;
            uncached = true;
        }
        const INITIAL_BACKOFF: Duration = Duration::from_millis(200);
        let mut delay = INITIAL_BACKOFF;
        'windows: while self.next_block <= cap {
            let from_block = self.next_block;
            // Inspect up to `self.max_blocks_to_process` blocks at a time
            let to_block = cap.min(from_block + self.max_blocks_to_process - 1);

            let events = self
                .extract_logs_from_l1_blocks(from_block, to_block, uncached)
                .await?;
            if let Some(certified) = certified
                && let ValueOrArray::Value(address) = self.address
                && self.processor.event_signatures().matches(
                    &zksync_os_contract_interface::IExecutor::BlockExecution::SIGNATURE_HASH,
                )
                && self.processor.topic1_filter().is_none()
            {
                let chain =
                    zksync_os_contract_interface::ZkChain::new(address, self.provider.clone());
                crate::util::check_certified_execution_scan(
                    &chain, from_block, to_block, certified, &events,
                )
                .await
                .map_err(L1WatcherError::Other)?;
            }

            let events = self.processor.filter_events(events)?;

            METRICS.events_loaded[&self.processor.name()].inc_by(events.len() as u64);

            let mut through = to_block;
            let mut events = events.into_iter();
            while let Some(event) = events.next() {
                let height = event.block_number;
                match self
                    .processor
                    .process_raw_event(&self.provider, event)
                    .await
                {
                    Err(L1WatcherError::PriorityReorg(start)) => {
                        let BlockBoundary::Confirmed { confirmations } = self.block_boundary else {
                            return Err(L1WatcherError::PriorityReorg(start));
                        };
                        // The entire suffix and the optimistic logs cache belong to the old fork.
                        self.next_block = start;
                        self.provider = self.provider.clone().without_logs_cache();
                        let latest = self.provider.get_block_number().await?;
                        cap = cap.min(latest.saturating_sub(confirmations));
                        tracing::warn!(start, cap, "rescanning priority requests after L1 reorg");
                        continue 'windows;
                    }
                    result => result?,
                }
                if let Some(mut refresh) = self.processor.take_suffix_refresh() {
                    cap = cap.min(refresh.confirmed_through);
                    through = height.ok_or_else(|| {
                        L1WatcherError::Other(anyhow::anyhow!("unmined refresh log"))
                    })?;
                    uncached = true;
                    let tail = events.take_while(|log| log.block_number == height);
                    crate::traits::SuffixRefresh::merge(&mut refresh.same_block, tail);
                    events = self
                        .processor
                        .filter_events(refresh.same_block)?
                        .into_iter();
                }
            }

            if let Some((start, confirmed)) = self
                .processor
                .retry_window(from_block..=through, delay)
                .await?
            {
                uncached = true;
                self.next_block = start;
                cap = cap.min(confirmed);
                delay = (delay * 2).min(Duration::from_secs(30));
                continue;
            }
            delay = INITIAL_BACKOFF;
            METRICS.most_recently_scanned_l1_block[&self.processor.name()].set(through);
            self.next_block = through + 1;
        }

        Ok(())
    }

    /// Processes a range of L1 blocks for new events.
    ///
    /// Returns a list of new events as extracted from the L1 blocks.
    async fn extract_logs_from_l1_blocks(
        &self,
        from: BlockNumber,
        to: BlockNumber,
        uncached: bool,
    ) -> Result<Vec<Log>, L1WatcherError> {
        let mut filter = Filter::new()
            .from_block(from)
            .to_block(to)
            .event_signature(self.processor.event_signatures())
            .address(self.address.clone());
        if let Some(topic1) = self.processor.topic1_filter() {
            filter = filter.topic1(topic1);
        }
        let new_logs = if uncached {
            // The shared cache can still hold logs from the previous latest head after a reorg.
            self.provider.uncached_mined_logs(&filter).await?
        } else {
            self.provider.get_logs(&filter).await?
        };

        if new_logs.is_empty() {
            tracing::trace!(
                event_name = self.processor.name(),
                l1_block_from = from,
                l1_block_to = to,
                "no new events"
            );
        } else {
            tracing::info!(
                event_name = self.processor.name(),
                event_count = new_logs.len(),
                l1_block_from = from,
                l1_block_to = to,
                "received new events"
            );
        }

        Ok(new_logs)
    }
}

fn extends(previous: Option<(u64, B256)>, number: u64, parent: B256) -> bool {
    previous.is_some_and(|(height, hash)| number.checked_sub(1) == Some(height) && parent == hash)
}

pub(crate) fn retryable(err: &alloy::transports::TransportError) -> bool {
    err.as_transport_err().is_some_and(|e| e.is_retry_err())
        || err.as_error_resp().is_some_and(|e| e.is_retry_err())
}

pub(crate) async fn canonical_hash(
    provider: &NodeProvider,
    height: BlockNumber,
) -> Result<Option<B256>, L1WatcherError> {
    match provider.get_block_by_number(height.into()).await {
        Ok(Some(block)) if block.header.number == height => Ok(Some(block.header.hash)),
        Ok(Some(_)) => Err(L1WatcherError::Other(anyhow::anyhow!(
            "wrong settlement block height"
        ))),
        Ok(None) => Ok(None),
        Err(err) if retryable(&err) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

// SYSCOIN: an absent block is inconclusive. Only a different canonical hash
// warrants stopping a pipeline that cannot roll back its published prefix.
pub(crate) async fn require_anchor(
    provider: &NodeProvider,
    (height, expected): (BlockNumber, B256),
) -> Result<(), L1WatcherError> {
    let mut delay = Duration::from_millis(200);
    loop {
        if let Some(hash) = canonical_hash(provider, height).await? {
            if hash != expected {
                return Err(L1WatcherError::Other(anyhow::anyhow!(
                    "L1 delivery changed at block {height}; reconcile before restart"
                )));
            }
            return Ok(());
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(10));
    }
}

#[derive(Debug, thiserror::Error)]
pub enum L1WatcherError {
    #[error("priority chain changed; rescan from block {0}")]
    PriorityReorg(BlockNumber),
    #[error("L1 does not have any blocks")]
    NoL1Blocks,
    #[error(transparent)]
    Sol(#[from] alloy::sol_types::Error),
    #[error(transparent)]
    Transport(#[from] alloy::transports::TransportError),
    #[error(transparent)]
    Batch(anyhow::Error),
    #[error(transparent)]
    Convert(anyhow::Error),
    #[error(transparent)]
    Contract(#[from] zksync_os_contract_interface::Error),
    #[error(transparent)]
    Other(anyhow::Error),
    #[error(
        "batch {0} was committed on L1 but not submitted by this session; likely a pending tx from a prior crash"
    )]
    UnexpectedCommit(u64),
    #[error(
        "L1 batches were reverted on the settlement layer (new committed batch count = {0}); restarting to re-sync from the main node"
    )]
    L1Reverted(u64),
    #[error("output has been closed")]
    OutputClosed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_direct_child_can_skip_the_delivery_check() {
        let parent = B256::repeat_byte(10);
        let previous = Some((10, parent));
        assert!(extends(previous, 11, parent));
        assert!(!extends(previous, 11, B256::repeat_byte(20)));
        assert!(!extends(previous, 12, parent));
        assert!(!extends(previous, 10, parent));
        assert!(!extends(previous, 9, parent));
        assert!(!extends(None, 11, parent));
    }
}
