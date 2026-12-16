use crate::watcher::L1WatcherError;
use alloy::primitives::B256;
use alloy::rpc::types::{Log, Topic};
use alloy::sol_types::SolEvent;
use zksync_os_provider::NodeProvider;

/// Limits a slow poll to the refreshed confirmation boundary. A repair can
/// also reveal later entries missing from the original response for this block.
pub struct SuffixRefresh {
    pub confirmed_through: u64,
    pub same_block: Vec<Log>,
}

impl SuffixRefresh {
    pub(crate) fn merge(entries: &mut Vec<Log>, tail: impl Iterator<Item = Log>) {
        let len = entries.len();
        entries.extend(tail);
        if len > 0 && entries.len() != len {
            // Leave conflicting entries for the normal position check.
            entries.sort_by_key(|log| log.log_index);
            entries.dedup();
        }
    }
}

/// A "raw" event processor that works with decoded logs.
/// Provides more flexibility compared to [`ProcessL1Event`], but requires the author
/// to handle log decoding manually.
///
/// This trait is what is actually used by [`L1Watcher`], although any type that implements
/// [`ProcessL1Event`] implements it automatically.
///
/// For simple use cases where you need to process a single type of event from a single contract,
/// prefer implementing [`ProcessL1Event`] instead.
///
/// This type is object-safe and can be used as a trait object.
#[async_trait::async_trait]
pub trait ProcessRawEvents: Send + Sync + 'static {
    /// The name of this processor, used for metrics and logging.
    fn name(&self) -> &'static str;

    /// Returns the combined `Topic` for _all_ the event signatures this processor is interested in.
    /// See [`alloy::rpc::types::Filter`] documentation for more details.
    fn event_signatures(&self) -> Topic;

    fn filter_events(&self, logs: Vec<Log>) -> Result<Vec<Log>, L1WatcherError> {
        Ok(logs)
    }

    /// Optional filter on topic1 (the first indexed event parameter) to include in the
    /// `eth_getLogs` query. When `Some`, the RPC node filters logs server-side.
    fn topic1_filter(&self) -> Option<B256> {
        None
    }

    /// Return the rescan start and updated confirmation limit if the window is incomplete.
    /// This also runs for an empty log response.
    async fn retry_window(
        &mut self,
        _range: std::ops::RangeInclusive<u64>,
        _delay: std::time::Duration,
    ) -> Result<Option<(u64, u64)>, L1WatcherError> {
        Ok(None)
    }

    /// SYSCOIN: Reconcile an already scanned confirmed cursor when the head changes without advancing it.
    async fn retry_quiet_head_change(
        &mut self,
        _through: u64,
        _retreated: bool,
        _delay: std::time::Duration,
    ) -> Result<Option<(u64, u64)>, L1WatcherError> {
        Ok(None)
    }

    /// After a slow recovery, keep the checked block but refetch later blocks.
    fn take_suffix_refresh(&mut self) -> Option<SuffixRefresh> {
        None
    }

    /// SYSCOIN: downstream consumers cannot replace events that already entered a local block.
    fn delivered_block(&self) -> Option<(u64, B256)> {
        None
    }

    /// SYSCOIN: Confirmed execution and revert scans must retain even an empty window: a fork can
    /// insert an event behind the cursor without producing a later matching log.
    fn anchor_confirmed_scan(&self) -> bool {
        false
    }

    /// Invoked each time a new log matching the filter is found.
    ///
    /// `provider` is the settlement-layer provider the [`L1Watcher`](crate::L1Watcher) used to
    /// fetch the log. Processors can
    /// use it to fetch additional data (e.g. commit calldata) against the right SL without
    /// storing a stale provider reference; single-SL processors can ignore it.
    async fn process_raw_event(
        &mut self,
        provider: &NodeProvider,
        event: Log,
    ) -> Result<(), L1WatcherError>;
}

// SYSCOIN: A shuffled RPC result must not advance a watcher past an earlier event.
pub(crate) fn ordered_mined_logs(mut logs: Vec<Log>) -> Result<Vec<Log>, L1WatcherError> {
    // A log index is unique within a block, not across the entire poll window.
    let position = |log: &Log| log.block_number.zip(log.log_index);
    let mut previous = None;
    let mut ordered = true;
    for log in &logs {
        let current = position(log);
        if log.removed || current.is_none() {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "expected a mined settlement log with a block number and log index"
            )));
        }
        ordered &= previous < current;
        previous = current;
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
    Ok(logs)
}

/// Blanket implementation of `ProcessRawEvents` for any type implementing `ProcessL1Event`.
#[async_trait::async_trait]
impl<T> ProcessRawEvents for T
where
    T: ProcessL1Event + Send + Sync + 'static,
{
    fn name(&self) -> &'static str {
        T::NAME
    }

    fn event_signatures(&self) -> Topic {
        // A single event per processor.
        T::SolEvent::SIGNATURE_HASH.into()
    }

    fn filter_events(&self, logs: Vec<Log>) -> Result<Vec<Log>, L1WatcherError> {
        T::order_events(logs)
    }

    fn topic1_filter(&self) -> Option<B256> {
        ProcessL1Event::topic1_filter(self)
    }

    async fn retry_window(
        &mut self,
        range: std::ops::RangeInclusive<u64>,
        delay: std::time::Duration,
    ) -> Result<Option<(u64, u64)>, L1WatcherError> {
        ProcessL1Event::retry_window(self, range, delay).await
    }

    async fn retry_quiet_head_change(
        &mut self,
        through: u64,
        retreated: bool,
        delay: std::time::Duration,
    ) -> Result<Option<(u64, u64)>, L1WatcherError> {
        ProcessL1Event::retry_quiet_head_change(self, through, retreated, delay).await
    }

    fn take_suffix_refresh(&mut self) -> Option<SuffixRefresh> {
        ProcessL1Event::take_suffix_refresh(self)
    }

    fn delivered_block(&self) -> Option<(u64, B256)> {
        ProcessL1Event::delivered_block(self)
    }

    fn anchor_confirmed_scan(&self) -> bool {
        ProcessL1Event::anchor_confirmed_scan(self)
    }

    async fn process_raw_event(
        &mut self,
        provider: &NodeProvider,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        let sol_event = T::SolEvent::decode_log(&log.inner)?.data;
        let watched_event =
            T::WatchedEvent::erased_try_from(sol_event).map_err(L1WatcherError::Convert)?;
        self.process_event(provider, watched_event, log).await?;
        Ok(())
    }
}

/// A typesafe implementation of an L1 event processor.
/// Defines a single contract and single event type to process,
/// and expects the event to be already decoded.
#[async_trait::async_trait]
pub trait ProcessL1Event {
    const NAME: &'static str;

    /// What kind of Solidity event this processor looks for.
    type SolEvent: SolEvent + Send + Sync + 'static;
    /// What do we want to process; must be convertible from `SolEvent`.
    type WatchedEvent: ErasedTryFrom<Self::SolEvent> + Send + Sync + 'static;

    fn order_events(logs: Vec<Log>) -> Result<Vec<Log>, L1WatcherError> {
        Ok(logs)
    }

    /// Optional filter on topic1 (the first indexed event parameter). When `Some`, only logs
    /// where topic1 equals the given value are forwarded to [`Self::process_event`].
    fn topic1_filter(&self) -> Option<B256> {
        None
    }

    /// Return the rescan start and updated confirmation limit if the window is incomplete.
    /// This also runs for an empty log response.
    async fn retry_window(
        &mut self,
        _range: std::ops::RangeInclusive<u64>,
        _delay: std::time::Duration,
    ) -> Result<Option<(u64, u64)>, L1WatcherError> {
        Ok(None)
    }

    /// SYSCOIN: Reconcile a changed head while the cursor is beyond its confirmed boundary.
    async fn retry_quiet_head_change(
        &mut self,
        _through: u64,
        _retreated: bool,
        _delay: std::time::Duration,
    ) -> Result<Option<(u64, u64)>, L1WatcherError> {
        Ok(None)
    }

    /// After a slow recovery, keep the checked block but refetch later blocks.
    fn take_suffix_refresh(&mut self) -> Option<SuffixRefresh> {
        None
    }

    /// SYSCOIN: downstream consumers cannot replace events that already entered a local block.
    fn delivered_block(&self) -> Option<(u64, B256)> {
        None
    }

    /// SYSCOIN: Retain and verify the hash of each scanned confirmed window, including empty ones.
    fn anchor_confirmed_scan(&self) -> bool {
        false
    }

    /// Invoked each time a new event is found.
    ///
    /// `provider` is the settlement-layer provider that produced the log; see
    /// [`ProcessRawEvents::process_raw_event`].
    async fn process_event(
        &mut self,
        provider: &NodeProvider,
        event: Self::WatchedEvent,
        log: Log,
    ) -> Result<(), L1WatcherError>;
}

/// Implementation of `TryFrom` that erases the error type to `anyhow::Error`.
/// This is useful to make `L1WatcherError` not depend on the specific error types of each
/// processor.
pub trait ErasedTryFrom<T>: Sized {
    /// `TryFrom::try_from`, but with erased error type.
    fn erased_try_from(value: T) -> Result<Self, anyhow::Error>;
}

impl<T, U, E> ErasedTryFrom<T> for U
where
    U: TryFrom<T, Error = E>,
    E: Into<anyhow::Error>,
{
    fn erased_try_from(value: T) -> Result<Self, anyhow::Error> {
        U::try_from(value).map_err(Into::into)
    }
}
