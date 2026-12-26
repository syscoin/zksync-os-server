use crate::traits::SuffixRefresh;
use crate::watcher::{L1WatcherError, StartResolver, canonical_hash, retryable};
use crate::{EventSink, L1WatcherConfig, ProcessL1Event, util};
use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::primitives::{B256, BlockNumber};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, Log};
use alloy::sol_types::SolEvent;
use std::sync::Arc;
use std::time::Duration;
use zksync_os_contract_interface::IMailbox::NewPriorityRequest;
use zksync_os_contract_interface::{Error as ContractError, ZkChain};
use zksync_os_provider::NodeProvider;
use zksync_os_types::L1PriorityEnvelope;

/// Watches L1 priority transaction events and feeds them into the L1 transaction subpool.
///
/// This component reads `NewPriorityRequest` events from the L1 mailbox, waits until the same
/// priority request is visible at the selected L1 boundary, and then inserts the corresponding
/// `L1PriorityEnvelope` into its sink.
pub struct L1TxWatcher {
    next_l1_priority_id: u64,
    next_position: (BlockNumber, u64),
    delivered_block_hash: Option<B256>,
    max_blocks: u64,
    zk_chain: ZkChain<NodeProvider>,
    cached_total_priority_ops_resp: Option<u64>,
    confirmations: u64,
    // SYSCOIN: the certified parent removes the pre-finality enqueue race.
    finalized_priority: bool,
    finalized_poll_interval: Duration,
    refresh_suffix: Option<SuffixRefresh>,
    sink: Box<dyn EventSink<Arc<L1PriorityEnvelope>>>,
}

impl L1TxWatcher {
    pub async fn create_watcher(
        config: L1WatcherConfig,
        zk_chain: ZkChain<NodeProvider>,
        finalized_priority: bool,
        sink: impl EventSink<Arc<L1PriorityEnvelope>>,
    ) -> anyhow::Result<StartResolver<u64, Self>> {
        tracing::info!(
            config.max_blocks_to_process,
            ?config.poll_interval,
            zk_chain_address = ?zk_chain.address(),
            "initializing L1 transaction watcher"
        );

        let provider = zk_chain.provider().clone();
        anyhow::ensure!(
            !finalized_priority || provider.requires_finalized_tag(),
            "finalized priority admission requires a certified settlement provider"
        );
        let address = (*zk_chain.address()).into();

        let max_blocks = config.max_blocks_to_process.max(1);
        let finalized_poll_interval = config.finalized_poll_interval;
        let resolve_start = move |next_l1_priority_id: u64| async move {
            let next_l1_block = find_l1_block_by_priority_id(
                &zk_chain,
                next_l1_priority_id,
                finalized_priority,
                finalized_poll_interval,
            )
            .await?;
            tracing::info!(next_l1_block, "resolved on L1");
            let processor = Self {
                next_l1_priority_id,
                next_position: (next_l1_block, 0),
                delivered_block_hash: None,
                max_blocks,
                zk_chain,
                cached_total_priority_ops_resp: None,
                confirmations: config.confirmations,
                finalized_priority,
                finalized_poll_interval,
                refresh_suffix: None,
                sink: Box::new(sink),
            };
            Ok((next_l1_block, processor))
        };

        if finalized_priority {
            Ok(StartResolver::new_required_finalized(
                config,
                provider,
                address,
                resolve_start,
            ))
        } else {
            Ok(StartResolver::new(
                config,
                provider,
                address,
                None,
                resolve_start,
            ))
        }
    }
}

async fn find_l1_block_by_priority_id(
    zk_chain: &ZkChain<NodeProvider>,
    next_l1_priority_id: u64,
    finalized_priority: bool,
    finalized_poll_interval: Duration,
) -> anyhow::Result<BlockNumber> {
    // SYSCOIN: an external node can receive a valid replay before its own finalized L1
    // view catches up. The shared deployment cache may still contain the pre-deploy zero
    // fallback. Search the certified prefix directly, including for cursor zero.
    let count_at = |height: BlockNumber| async move {
        match zk_chain
            .get_total_priority_txs_at_block(height.into())
            .await
        {
            Ok(total) => Ok(Some(total)),
            Err(ContractError::CallAtBlock(err, ..))
                if finalized_priority
                    && matches!(*err, alloy::contract::Error::ZeroData(..))
                    && !zk_chain.code_exists_at_block(height.into()).await? =>
            {
                Ok(None)
            }
            Err(err) => Err(anyhow::Error::from(err)),
        }
    };
    let reached = |total: Option<u64>| total.is_some_and(|n| n >= next_l1_priority_id);
    let predicate = |height| async move { Ok(reached(count_at(height).await?)) };
    if !finalized_priority {
        let deployment = zk_chain.deployment_block().await?;
        return util::find_l1_block_by_predicate(zk_chain.provider(), deployment, predicate).await;
    }

    let mut waits = 0u64;
    loop {
        let through = zk_chain.provider().required_finalized_header().await.number;
        let total = count_at(through).await?;
        if reached(total) {
            return util::find_first_true_block(0, through, predicate).await;
        }
        if waits == 0 {
            tracing::warn!(
                next_l1_priority_id,
                through,
                ?total,
                "waiting for finalized L1 to catch up to the priority replay cursor"
            );
        } else if waits.is_multiple_of(10) {
            tracing::error!(
                next_l1_priority_id,
                through,
                ?total,
                "priority ingestion stalled; check local L1 finality and reconcile the replay cursor"
            );
        }
        waits = waits.saturating_add(1);
        tokio::time::sleep(finalized_poll_interval.max(Duration::from_millis(100))).await;
    }
}

fn position(log: &Log) -> Result<(BlockNumber, u64), L1WatcherError> {
    log.block_number
        .zip(log.log_index)
        .ok_or_else(|| L1WatcherError::Other(anyhow::anyhow!("unmined priority log")))
}

fn block_hash(log: &Log) -> Result<B256, L1WatcherError> {
    log.block_hash
        .ok_or_else(|| L1WatcherError::Other(anyhow::anyhow!("missing priority block hash")))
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
    // A missing header alone says nothing about a fork. Only discard a poll after
    // seeing a different canonical hash. The sink may already have forwarded its prefix.
    async fn check_priority_anchor(
        &mut self,
        provider: &NodeProvider,
        height: BlockNumber,
        expected: B256,
    ) -> Result<bool, L1WatcherError> {
        let Some(hash) = canonical_hash(provider, height).await? else {
            return Ok(false);
        };
        // A new trigger may already be on the replacement chain when we first see it.
        if let Some(delivered) = self.delivered_block_hash {
            let anchor = if height == self.next_position.0 {
                hash
            } else if let Some(anchor) = canonical_hash(provider, self.next_position.0).await? {
                anchor
            } else {
                return Ok(false);
            };
            if anchor != delivered {
                return Err(L1WatcherError::Other(anyhow::anyhow!(
                    "priority reorg reached delivered requests at block {}; reconcile before restart",
                    self.next_position.0
                )));
            }
        }
        if hash == expected {
            return Ok(true);
        }
        if self.delivered_block_hash.is_none() {
            let start = find_l1_block_by_priority_id(
                &self.zk_chain,
                self.next_l1_priority_id,
                self.finalized_priority,
                self.finalized_poll_interval,
            )
            .await
            .map_err(L1WatcherError::Other)?;
            self.next_position = (start, 0);
        }
        self.cached_total_priority_ops_resp = None;
        Err(L1WatcherError::PriorityReorg(self.next_position.0))
    }

    async fn admission_height(
        &self,
        provider: &NodeProvider,
    ) -> Result<Option<BlockNumber>, L1WatcherError> {
        if self.finalized_priority {
            return Ok(Some(provider.required_finalized_header().await.number));
        }
        match provider.get_block_number().await {
            Ok(tip) => Ok(Some(tip.saturating_sub(self.confirmations))),
            Err(err) if retryable(&err) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    async fn checked_window(
        &mut self,
        provider: &NodeProvider,
        height: BlockNumber,
        expected: B256,
    ) -> Result<Option<SuffixRefresh>, L1WatcherError> {
        // A shorter head can leave both checked hashes unchanged. Sample the
        // confirmation boundary before the headers, never after them.
        let Some(confirmed_through) = self.admission_height(provider).await? else {
            return Ok(None);
        };
        if confirmed_through < height {
            // SYSCOIN: The old block may no longer have a header. Return to the outer
            // watcher so it can rescan from the delivered position.
            self.cached_total_priority_ops_resp = None;
            return Err(L1WatcherError::PriorityReorg(self.next_position.0));
        }
        if !self
            .check_priority_anchor(provider, height, expected)
            .await?
        {
            return Ok(None);
        }
        Ok(Some(SuffixRefresh {
            confirmed_through,
            same_block: Vec::new(),
        }))
    }

    async fn visible(&mut self, id: u64) -> Result<bool, L1WatcherError> {
        if self
            .cached_total_priority_ops_resp
            .is_some_and(|total| total > id)
        {
            return Ok(true);
        }
        let boundary = if self.finalized_priority {
            BlockNumberOrTag::Finalized
        } else {
            BlockNumberOrTag::Latest
        };
        let total = self
            .zk_chain
            .get_total_priority_txs_at_block(BlockId::Number(boundary))
            .await?;
        self.cached_total_priority_ops_resp = Some(total);
        Ok(total > id)
    }

    // After a long idle period, bound the rescan by the first increment of
    // the cumulative count. Both callers have observed an outstanding request.
    async fn first_missing_block(&self, stop: BlockNumber) -> Result<BlockNumber, L1WatcherError> {
        let from = self.next_position.0;
        if stop.saturating_sub(from) < self.max_blocks {
            return Ok(from);
        }
        let missing = self.next_l1_priority_id;
        util::find_first_true_block(from, stop, |block| async move {
            Ok(self
                .zk_chain
                .get_total_priority_txs_at_block(block.into())
                .await?
                > missing)
        })
        .await
        .map_err(L1WatcherError::Other)
    }

    async fn read_gap(
        &mut self,
        provider: &NodeProvider,
        stop: BlockNumber,
        target: u64,
    ) -> Result<Vec<Log>, L1WatcherError> {
        // Cover the entire gap before checking its headers. Otherwise a count wait
        // while enqueueing a missing ID can outlive the trigger on a later block.
        if !self.visible(target).await? {
            return Ok(Vec::new());
        }
        let from = if self.next_l1_priority_id == target {
            stop
        } else {
            self.first_missing_block(stop).await?
        };
        let to = stop.min(from.saturating_add(self.max_blocks - 1));
        let filter = Filter::new()
            .address(*self.zk_chain.address())
            .event_signature(NewPriorityRequest::SIGNATURE_HASH)
            .from_block(from)
            .to_block(to);
        match provider.uncached_mined_logs(&filter).await {
            Ok(logs) => Self::order_events(logs),
            Err(err) if retryable(&err) => Ok(Vec::new()),
            Err(err) => Err(err.into()),
        }
    }

    // SYSCOIN: The missing ID may be in a window that already returned an incomplete
    // or empty response. Only a successfully delivered request is a safe lower bound.
    async fn recover_gap(
        &mut self,
        provider: &NodeProvider,
        trigger: &Log,
        target: u64,
    ) -> Result<SuffixRefresh, L1WatcherError> {
        let stop = position(trigger)?;
        let expected = block_hash(trigger)?;
        if stop < self.next_position {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "priority gap behind the delivered prefix"
            )));
        }
        let mut same_block = Vec::new();
        let mut delay = Duration::from_millis(200);
        loop {
            let missing = self.next_l1_priority_id;
            // Even a historical count lookup can fail if the fork moved under it.
            let response = self.read_gap(provider, stop.0, target).await;
            // SYSCOIN: An empty response can mean the old trigger is now above
            // the confirmed head. Check the fresh cap before its old header.
            if let Some(mut refresh) = self.checked_window(provider, stop.0, expected).await? {
                let mut logs = response?;
                let still_present = trigger_present(&logs, trigger)?;
                if logs.iter().any(|log| {
                    log.block_number == trigger.block_number && log.block_hash != Some(expected)
                }) {
                    return Err(L1WatcherError::Other(anyhow::anyhow!(
                        "inconsistent priority block in repair"
                    )));
                }
                // Partial replies can omit either side of the trigger. Retain only
                // positions on its checked block and require a fresh trigger above.
                let first = logs.partition_point(|log| log.block_number < trigger.block_number);
                SuffixRefresh::merge(
                    &mut same_block,
                    logs.drain(first..).filter(|log| {
                        log.block_number == trigger.block_number
                            && log.log_index != trigger.log_index
                    }),
                );
                same_block = Self::order_events(same_block)?;
                for log in logs.iter().chain(&same_block) {
                    let pos = position(log)?;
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
                    self.enqueue(provider, tx, log).await?;
                }
                if still_present && self.next_l1_priority_id == target {
                    same_block.retain(|log| log.log_index > trigger.log_index);
                    refresh.same_block = same_block;
                    return Ok(refresh);
                }
            }
            if self.next_l1_priority_id == missing {
                tracing::warn!(missing, target, block = stop.0, ?delay, "priority gap");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        }
    }

    async fn enqueue(
        &mut self,
        provider: &NodeProvider,
        tx: L1PriorityEnvelope,
        log: &Log,
    ) -> Result<(), L1WatcherError> {
        let id = tx.priority_id();
        if id < self.next_l1_priority_id {
            return Ok(());
        }
        let pos = position(log)?;
        let hash = block_hash(log)?;
        if id != self.next_l1_priority_id
            || pos < self.next_position
            || id == u64::MAX
            || pos.1 == u64::MAX
        {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "out-of-order priority transaction {id} at {pos:?}"
            )));
        }
        let mut visible = self.visible(id).await?;
        if !visible {
            // A replacement can make the count sufficient for a different transaction
            // with this ID. Check the headers after the count, including on success.
            loop {
                if let Some(refresh) = self.checked_window(provider, pos.0, hash).await?
                    && visible
                {
                    self.refresh_suffix = Some(refresh);
                    break;
                }
                tracing::debug!(priority_id = id, "waiting for canonical priority request");
                tokio::time::sleep(Duration::from_secs(10)).await;
                visible = self.visible(id).await?;
            }
        }
        // SYSCOIN: A count or earlier header check can go stale while this event waits.
        // Check again for every delivery, including adjacent logs on one block.
        let mut delay = Duration::from_millis(200);
        loop {
            if let Some(checked) = self.checked_window(provider, pos.0, hash).await? {
                if let Some(refresh) = &mut self.refresh_suffix {
                    refresh.confirmed_through =
                        refresh.confirmed_through.min(checked.confirmed_through);
                }
                break;
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(10));
        }
        tracing::debug!(priority_id = id, hash = ?tx.hash(), "sending new priority transaction for processing");
        self.sink.push(Arc::new(tx)).await;
        self.next_l1_priority_id = id + 1;
        self.next_position = (pos.0, pos.1 + 1);
        self.delivered_block_hash = Some(hash);
        Ok(())
    }

    async fn retry_window_after_count(
        &mut self,
        from: BlockNumber,
        through: BlockNumber,
        mut delay: Duration,
        count: Result<u64, ContractError>,
    ) -> Result<Option<(BlockNumber, BlockNumber)>, L1WatcherError> {
        if matches!(count, Ok(n) if n == self.next_l1_priority_id) {
            return Ok(None);
        }
        tracing::warn!(
            through,
            ?count,
            expected = self.next_l1_priority_id,
            ?delay,
            "incomplete priority window"
        );
        self.cached_total_priority_ops_resp = None;
        let provider = self.zk_chain.provider().clone();
        loop {
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(30));
            let Some(confirmed) = self.admission_height(&provider).await? else {
                continue;
            };
            if let Some(hash) = self.delivered_block_hash
                && !self
                    .check_priority_anchor(&provider, self.next_position.0, hash)
                    .await?
            {
                continue;
            }
            // The original block can disappear during the count call.
            let start = match count {
                // SYSCOIN: A shorter head can expose a missed request before this window.
                // Keep the last delivered position so the next confirmed cap can scan it.
                _ if confirmed < through => self.next_position.0,
                Ok(n) if n > self.next_l1_priority_id => self.first_missing_block(through).await?,
                Ok(_) => from,
                Err(ContractError::CallAtBlock(err, ..)) if matches!(&*err, alloy::contract::Error::TransportError(e) if retryable(e)) => {
                    from
                }
                Err(err) => return Err(err.into()),
            };
            return Ok(Some((start, confirmed)));
        }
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

    async fn retry_window(
        &mut self,
        range: std::ops::RangeInclusive<BlockNumber>,
        delay: Duration,
    ) -> Result<Option<(BlockNumber, BlockNumber)>, L1WatcherError> {
        // SYSCOIN: A quiet queue has no next log to expose an omission. The latest
        // count can also include unconfirmed requests outside this window.
        let (from, through) = range.into_inner();
        let from = from.max(self.next_position.0);
        let count = self
            .zk_chain
            .get_total_priority_txs_at_block(through.into())
            .await;
        self.retry_window_after_count(from, through, delay, count)
            .await
    }

    async fn retry_quiet_head_change(
        &mut self,
        through: BlockNumber,
        retreated: bool,
        delay: Duration,
    ) -> Result<Option<(BlockNumber, BlockNumber)>, L1WatcherError> {
        // SYSCOIN: A shorter head can put the old delivered position outside the
        // confirmed boundary. It cannot contain the next request behind that position.
        if through < self.next_position.0 {
            return Ok(retreated.then_some((self.next_position.0, through)));
        }
        let count = self
            .zk_chain
            .get_total_priority_txs_at_block(through.into())
            .await;
        if let Ok(n) = count {
            if n < self.next_l1_priority_id {
                return Err(L1WatcherError::Other(anyhow::anyhow!(
                    "priority count below delivered prefix at block {through}"
                )));
            }
            if n == self.next_l1_priority_id {
                // SYSCOIN: A retreat can unconfirm a request between the new cap
                // and the old cursor. Keep that suffix for the next head advance.
                return Ok(retreated.then_some((through.saturating_add(1), through)));
            }
        }
        self.retry_window_after_count(self.next_position.0, through, delay, count)
            .await
    }

    fn delivered_block(&self) -> Option<(u64, B256)> {
        self.delivered_block_hash
            .map(|hash| (self.next_position.0, hash))
    }

    fn take_suffix_refresh(&mut self) -> Option<SuffixRefresh> {
        self.refresh_suffix.take()
    }

    async fn process_event(
        &mut self,
        provider: &NodeProvider,
        tx: L1PriorityEnvelope,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        self.refresh_suffix = if tx.priority_id() > self.next_l1_priority_id {
            Some(self.recover_gap(provider, &log, tx.priority_id()).await?)
        } else {
            None
        };
        self.enqueue(provider, tx, &log).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct RecordingTransport {
        mock: alloy::transports::mock::MockTransport,
        requests: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    impl tower::Service<alloy::rpc::json_rpc::RequestPacket> for RecordingTransport {
        type Response = alloy::rpc::json_rpc::ResponsePacket;
        type Error = alloy::transports::TransportError;
        type Future = alloy::transports::TransportFut<'static>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, packet: alloy::rpc::json_rpc::RequestPacket) -> Self::Future {
            let mut requests = self.requests.lock().unwrap();
            match &packet {
                alloy::rpc::json_rpc::RequestPacket::Single(request) => requests.push((
                    request.method().to_owned(),
                    request.serialized().get().to_owned(),
                )),
                alloy::rpc::json_rpc::RequestPacket::Batch(batch) => {
                    requests.extend(batch.iter().map(|request| {
                        (
                            request.method().to_owned(),
                            request.serialized().get().to_owned(),
                        )
                    }));
                }
            }
            drop(requests);
            self.mock.call(packet)
        }
    }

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

    #[async_trait::async_trait]
    impl EventSink<Arc<L1PriorityEnvelope>> for std::sync::mpsc::Sender<(u64, B256)> {
        async fn push(&mut self, item: Arc<L1PriorityEnvelope>) {
            self.send((item.priority_id(), *item.hash())).unwrap();
        }
    }

    fn priority_log(id: u64, value: u64, height: u64, block_hash: B256) -> (Log, B256) {
        use alloy::primitives::{Address, U256, keccak256};
        use alloy::sol_types::SolValue;
        use zksync_os_contract_interface::L2CanonicalTransaction;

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
            value: U256::from(value),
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
        let hash = *L1PriorityEnvelope::try_from(event.clone()).unwrap().hash();
        let log = Log {
            inner: alloy::primitives::Log {
                address: Address::ZERO,
                data: event.encode_log_data(),
            },
            block_number: Some(height),
            block_hash: Some(block_hash),
            log_index: Some(id),
            ..Log::default()
        };
        (log, hash)
    }

    fn block(height: u64, hash: B256) -> alloy::rpc::types::Block {
        let mut block: alloy::rpc::types::Block = Default::default();
        block.header.inner.number = height;
        block.header.hash = hash;
        block
    }

    fn count(total: u64) -> alloy::primitives::Bytes {
        use alloy::primitives::U256;
        alloy::primitives::Bytes::from(U256::from(total).to_be_bytes::<32>().to_vec())
    }

    fn test_config() -> L1WatcherConfig {
        L1WatcherConfig {
            max_blocks_to_process: 5,
            confirmations: 2,
            poll_interval: Duration::from_secs(1),
            finalized_poll_interval: Duration::from_secs(1),
            logs_cache_capacity: 0,
        }
    }

    #[tokio::test]
    async fn finalized_outer_scan_waits_for_certificate_and_reads_finalized_count() {
        use alloy::network::EthereumWallet;
        use alloy::primitives::{Address, Bytes, U64};
        use alloy::providers::ProviderBuilder;
        use alloy::rpc::client::RpcClient;
        use alloy::transports::mock::{Asserter, MockTransport};

        let mock = Asserter::new();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let transport = RecordingTransport {
            mock: MockTransport::new(mock.clone()),
            requests: requests.clone(),
        };
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_client(RpcClient::builder().transport(transport, true)),
        )
        .await
        .unwrap()
        .with_required_finalized_tag();
        requests.lock().unwrap().clear();

        let (sink, rx) = std::sync::mpsc::channel::<(u64, B256)>();
        let resolver = L1TxWatcher::create_watcher(
            test_config(),
            ZkChain::new(Address::ZERO, provider),
            true,
            sink,
        )
        .await
        .unwrap();

        // The latest chain already has block 10, while the finalized prefix ends
        // at 9 with only IDs 0..4. Resolve must not search into block 10.
        mock.push_success(&U64::from(11));
        mock.push_success(&Bytes::new());
        mock.push_success(&block(9, B256::repeat_byte(9)));
        for total in [5, 0, 4, 5, 4] {
            mock.push_success(&count(total));
        }
        let mut scan = resolver.resolve(5).await.unwrap();
        assert_eq!(scan.next_block_for_test(), 7);
        assert!(mock.read_q().is_empty());

        mock.push_success(&Vec::<Log>::new());
        mock.push_success(&count(5));
        scan.poll(9, Some((9, B256::repeat_byte(9))), true)
            .await
            .unwrap();
        assert_eq!(scan.next_block_for_test(), 10);
        assert!(rx.try_iter().next().is_none());
        assert!(mock.read_q().is_empty());

        let (log, tx_hash) = priority_log(5, 55, 10, B256::repeat_byte(10));
        mock.push_success(&vec![log]);
        mock.push_success(&count(6));
        mock.push_success(&block(10, B256::repeat_byte(10)));
        mock.push_success(&block(10, B256::repeat_byte(10)));
        mock.push_success(&count(6));
        scan.poll(10, Some((10, B256::repeat_byte(10))), true)
            .await
            .unwrap();
        assert_eq!(scan.next_block_for_test(), 11);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(5, tx_hash)]);
        assert!(mock.read_q().is_empty());

        let requests = requests.lock().unwrap();
        assert!(requests.iter().any(|(method, raw)| {
            method == "eth_getBlockByNumber" && raw.contains("\"finalized\"")
        }));
        let calls: Vec<_> = requests
            .iter()
            .filter(|(method, _)| method == "eth_call")
            .map(|(_, raw)| raw.as_str())
            .collect();
        assert!(calls.iter().any(|raw| raw.contains("\"finalized\"")));
        assert!(calls.iter().any(|raw| raw.contains("\"0x9\"")));
        assert!(calls.iter().any(|raw| raw.contains("\"0xa\"")));
        assert!(!calls.iter().any(|raw| raw.contains("\"latest\"")));
        let log_ranges: Vec<_> = requests
            .iter()
            .filter(|(method, _)| method == "eth_getLogs")
            .map(|(_, raw)| raw.as_str())
            .collect();
        assert_eq!(log_ranges.len(), 2);
        assert!(log_ranges[0].contains("\"toBlock\":\"0x9\""));
        assert!(log_ranges[1].contains("\"fromBlock\":\"0xa\""));
        assert!(log_ranges[1].contains("\"toBlock\":\"0xa\""));
    }

    async fn confirmed_priority_scan(
        mock: alloy::transports::mock::Asserter,
        next_block: u64,
        next_position: (u64, u64),
    ) -> (
        crate::L1Watcher<L1TxWatcher>,
        std::sync::mpsc::Receiver<(u64, B256)>,
    ) {
        use alloy::network::EthereumWallet;
        use alloy::primitives::Address;
        use alloy::providers::ProviderBuilder;

        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(mock),
        )
        .await
        .unwrap();
        let (sink, rx) = std::sync::mpsc::channel::<(u64, B256)>();
        let watcher = L1TxWatcher {
            next_l1_priority_id: 5,
            next_position,
            delivered_block_hash: Some(B256::repeat_byte(next_position.0 as u8)),
            max_blocks: 5,
            zk_chain: ZkChain::new(Address::ZERO, provider.clone()),
            cached_total_priority_ops_resp: None,
            confirmations: 2,
            finalized_priority: false,
            finalized_poll_interval: Duration::from_secs(1),
            refresh_suffix: None,
            sink: Box::new(sink),
        };
        let scan = crate::L1Watcher::new_confirmed(
            L1WatcherConfig {
                max_blocks_to_process: 5,
                confirmations: 2,
                poll_interval: Duration::from_secs(1),
                finalized_poll_interval: Duration::from_secs(1),
                logs_cache_capacity: 0,
            },
            provider,
            Address::ZERO.into(),
            next_block,
            None,
            watcher,
        );
        (scan, rx)
    }

    async fn confirmed_priority_processor(
        mock: alloy::transports::mock::Asserter,
    ) -> (
        NodeProvider,
        L1TxWatcher,
        std::sync::mpsc::Receiver<(u64, B256)>,
    ) {
        use alloy::network::EthereumWallet;
        use alloy::primitives::Address;
        use alloy::providers::ProviderBuilder;

        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(mock),
        )
        .await
        .unwrap();
        let (sink, rx) = std::sync::mpsc::channel::<(u64, B256)>();
        let watcher = L1TxWatcher {
            next_l1_priority_id: 5,
            next_position: (9, 0),
            delivered_block_hash: Some(B256::repeat_byte(9)),
            max_blocks: 5,
            zk_chain: ZkChain::new(Address::ZERO, provider.clone()),
            cached_total_priority_ops_resp: None,
            confirmations: 2,
            finalized_priority: false,
            finalized_poll_interval: Duration::from_secs(1),
            refresh_suffix: None,
            sink: Box::new(sink),
        };
        (provider, watcher, rx)
    }

    #[tokio::test]
    async fn finalized_priority_is_selected_only_by_the_launch_policy() {
        use alloy::network::EthereumWallet;
        use alloy::primitives::Address;
        use alloy::providers::ProviderBuilder;
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let plain = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(mock),
        )
        .await
        .unwrap();
        let (sink, _) = std::sync::mpsc::channel::<u64>();
        assert!(
            L1TxWatcher::create_watcher(
                test_config(),
                ZkChain::new(Address::ZERO, plain.clone()),
                true,
                sink,
            )
            .await
            .is_err()
        );

        let certified = plain.with_required_finalized_tag();
        let (sink, _) = std::sync::mpsc::channel::<u64>();
        let finalized = L1TxWatcher::create_watcher(
            test_config(),
            ZkChain::new(Address::ZERO, certified.clone()),
            true,
            sink,
        )
        .await
        .unwrap();
        assert!(finalized.requires_finalized_boundary());

        let (sink, _) = std::sync::mpsc::channel::<u64>();
        let other_chain = L1TxWatcher::create_watcher(
            test_config(),
            ZkChain::new(Address::ZERO, certified),
            false,
            sink,
        )
        .await
        .unwrap();
        assert!(!other_chain.requires_finalized_boundary());
    }

    #[tokio::test]
    async fn finalized_priority_start_uses_the_last_finalized_prefix() {
        use alloy::network::EthereumWallet;
        use alloy::primitives::{Address, Bytes, U64};
        use alloy::providers::ProviderBuilder;
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(mock.clone()),
        )
        .await
        .unwrap()
        .with_required_finalized_tag();
        let chain = ZkChain::new(Address::ZERO, provider);

        // Another watcher queried deployment before the local node had synced it.
        mock.push_success(&U64::from(3));
        mock.push_success(&Bytes::new());
        assert_eq!(chain.deployment_block().await.unwrap(), 0);
        mock.push_success(&block(3, B256::repeat_byte(3)));
        mock.push_success(&Bytes::new());
        mock.push_success(&Bytes::new());

        // The first probe is before deployment. The finalized prefix contains the
        // predecessor of the next request at block seven.
        mock.push_success(&block(9, B256::repeat_byte(9)));
        mock.push_success(&count(5));
        mock.push_success(&Bytes::new());
        mock.push_success(&Bytes::new());
        for total in [4, 5, 4] {
            mock.push_success(&count(total));
        }
        assert_eq!(
            find_l1_block_by_priority_id(&chain, 5, true, Duration::from_millis(1))
                .await
                .unwrap(),
            7
        );
        assert!(mock.read_q().is_empty());

        // An honest EN can replay this cursor before its own finalized L1 RPC catches up.
        // Wait for the certified prefix, then search it without sampling latest.
        mock.push_success(&block(9, B256::repeat_byte(9)));
        mock.push_success(&count(5));
        mock.push_success(&block(10, B256::repeat_byte(10)));
        mock.push_success(&count(6));
        mock.push_success(&Bytes::new());
        mock.push_success(&Bytes::new());
        for total in [5, 5, 5] {
            mock.push_success(&count(total));
        }
        assert_eq!(
            find_l1_block_by_priority_id(&chain, 6, true, Duration::from_millis(1))
                .await
                .unwrap(),
            10
        );
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn finalized_priority_delivery_uses_finality_even_when_latest_has_only_one_confirmation()
    {
        use alloy::network::EthereumWallet;
        use alloy::primitives::Address;
        use alloy::providers::ProviderBuilder;
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(mock.clone()),
        )
        .await
        .unwrap()
        .with_required_finalized_tag();
        let (sink, rx) = std::sync::mpsc::channel::<(u64, B256)>();
        let mut watcher = L1TxWatcher {
            next_l1_priority_id: 5,
            next_position: (9, 0),
            delivered_block_hash: Some(B256::repeat_byte(9)),
            max_blocks: 5,
            zk_chain: ZkChain::new(Address::ZERO, provider.clone()),
            cached_total_priority_ops_resp: None,
            confirmations: 2,
            finalized_priority: true,
            finalized_poll_interval: Duration::from_secs(1),
            refresh_suffix: None,
            sink: Box::new(sink),
        };
        let (log, tx_hash) = priority_log(5, 55, 10, B256::repeat_byte(10));
        let tx =
            L1PriorityEnvelope::try_from(NewPriorityRequest::decode_log(&log.inner).unwrap().data)
                .unwrap();

        // A latest height of 11 would leave this log one deep. Its certified
        // finalized header is already 10, so two confirmations are irrelevant.
        mock.push_success(&count(6));
        mock.push_success(&block(10, B256::repeat_byte(10)));
        mock.push_success(&block(10, B256::repeat_byte(10)));
        mock.push_success(&block(9, B256::repeat_byte(9)));
        watcher.enqueue(&provider, tx, &log).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(5, tx_hash)]);
        assert_eq!(watcher.next_l1_priority_id, 6);
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn finalized_priority_waits_for_a_certificate_and_keeps_other_chains_confirmed() {
        use alloy::network::EthereumWallet;
        use alloy::providers::ProviderBuilder;
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let plain = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(mock.clone()),
        )
        .await
        .unwrap();
        let (_, mut ordinary, rx) = confirmed_priority_processor(mock.clone()).await;
        mock.push_success(&alloy::primitives::U64::from(11));
        assert_eq!(ordinary.admission_height(&plain).await.unwrap(), Some(9));
        assert!(rx.try_iter().next().is_none());

        ordinary.finalized_priority = true;
        let certified = plain.with_required_finalized_tag();
        mock.push_success(&None::<alloy::rpc::types::Block>);
        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                ordinary.admission_height(&certified)
            )
            .await
            .is_err()
        );
        assert!(rx.try_iter().next().is_none());
        mock.push_success(&block(9, B256::repeat_byte(9)));
        assert!(matches!(
            ordinary
                .checked_window(&certified, 10, B256::repeat_byte(10))
                .await,
            Err(L1WatcherError::PriorityReorg(9))
        ));
        // A different unfinalized block at the same height is still outside the
        // selected boundary and cannot put either payload into the queue.
        mock.push_success(&block(9, B256::repeat_byte(9)));
        assert!(matches!(
            ordinary
                .checked_window(&certified, 10, B256::repeat_byte(110))
                .await,
            Err(L1WatcherError::PriorityReorg(9))
        ));
        assert!(rx.try_iter().next().is_none());

        // Gap retry uses the finalized cap too; it cannot reconsider block 10
        // while the certificate still ends at 9, regardless of latest height.
        mock.push_success(&block(9, B256::repeat_byte(9)));
        mock.push_success(&block(9, B256::repeat_byte(9)));
        assert_eq!(
            ordinary
                .retry_window_after_count(9, 10, Duration::from_millis(1), Ok(6))
                .await
                .unwrap(),
            Some((9, 9))
        );
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn ready_priority_rewinds_when_latest_head_loses_a_confirmation() {
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let (provider, mut watcher, rx) = confirmed_priority_processor(mock.clone()).await;
        let (log, _) = priority_log(5, 55, 10, B256::repeat_byte(10));
        let tx =
            L1PriorityEnvelope::try_from(NewPriorityRequest::decode_log(&log.inner).unwrap().data)
                .unwrap();

        // SYSCOIN: The previous tip confirms block 10 and both old headers match. The
        // head then retreats before delivery, leaving block 10 only one deep.
        mock.push_success(&alloy::primitives::U64::from(12));
        mock.push_success(&block(10, B256::repeat_byte(10)));
        mock.push_success(&block(9, B256::repeat_byte(9)));
        assert!(
            watcher
                .checked_window(&provider, 10, B256::repeat_byte(10))
                .await
                .unwrap()
                .is_some()
        );
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(11));

        let err = watcher.enqueue(&provider, tx, &log).await.unwrap_err();
        assert!(matches!(err, L1WatcherError::PriorityReorg(9)));
        assert!(rx.try_iter().next().is_none());
        assert_eq!(watcher.next_l1_priority_id, 5);
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn ready_priority_rewinds_without_waiting_for_a_missing_old_header() {
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let (provider, mut watcher, rx) = confirmed_priority_processor(mock.clone()).await;
        let (log, _) = priority_log(5, 55, 10, B256::repeat_byte(10));
        let tx =
            L1PriorityEnvelope::try_from(NewPriorityRequest::decode_log(&log.inner).unwrap().data)
                .unwrap();

        // SYSCOIN: The old event is at 10, but the current tip is only 9. A header
        // lookup for 10 would return None and must not trap enqueue in a retry.
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(9));
        mock.push_success(&None::<alloy::rpc::types::Block>);
        let err =
            tokio::time::timeout(Duration::from_secs(1), watcher.enqueue(&provider, tx, &log))
                .await
                .expect("underconfirmed request must return to the outer scan")
                .unwrap_err();
        assert!(matches!(err, L1WatcherError::PriorityReorg(9)));
        assert_eq!(watcher.next_l1_priority_id, 5);
        assert!(rx.try_iter().next().is_none());
        assert_eq!(mock.read_q().len(), 1);

        // SYSCOIN: Once headers are available again, the delivered prefix still has to
        // match before this old event can enter the sink.
        mock.pop_response();
        let tx =
            L1PriorityEnvelope::try_from(NewPriorityRequest::decode_log(&log.inner).unwrap().data)
                .unwrap();
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(12));
        mock.push_success(&block(10, B256::repeat_byte(10)));
        mock.push_success(&block(9, B256::repeat_byte(109)));
        let err = watcher.enqueue(&provider, tx, &log).await.unwrap_err();
        assert!(err.to_string().contains("reconcile before restart"));
        assert!(rx.try_iter().next().is_none());
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn gap_recovery_rescans_lower_confirmed_request_after_trigger_disappears() {
        use alloy::primitives::Address;
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let (provider, mut watcher, rx) = confirmed_priority_processor(mock.clone()).await;
        watcher.next_position = (6, 5);
        watcher.delivered_block_hash = Some(B256::repeat_byte(6));
        let (trigger, _) = priority_log(7, 77, 10, B256::repeat_byte(10));

        // SYSCOIN: The old trigger at 10 vanishes when the head falls to 9.
        // The count has no ID 7, but a new ID 5 is already confirmed at 7.
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(9));
        mock.push_success(&None::<alloy::rpc::types::Block>);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            watcher.recover_gap(&provider, &trigger, 7),
        )
        .await
        .expect("stale gap trigger must return to the outer scan");
        assert!(matches!(result, Err(L1WatcherError::PriorityReorg(6))));
        assert_eq!(watcher.next_l1_priority_id, 5);
        assert!(rx.try_iter().next().is_none());
        assert_eq!(mock.read_q().len(), 1);
        mock.pop_response();

        let (old_prefix, _) = priority_log(4, 44, 6, B256::repeat_byte(6));
        let (missing, missing_hash) = priority_log(5, 55, 7, B256::repeat_byte(107));
        mock.push_success(&[old_prefix, missing]);
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(9));
        mock.push_success(&block(7, B256::repeat_byte(107)));
        mock.push_success(&block(6, B256::repeat_byte(6)));
        mock.push_success(&count(6));
        let mut scan = crate::L1Watcher::new_confirmed(
            L1WatcherConfig {
                max_blocks_to_process: 5,
                confirmations: 2,
                poll_interval: Duration::from_secs(1),
                finalized_poll_interval: Duration::from_secs(1),
                logs_cache_capacity: 0,
            },
            provider,
            Address::ZERO.into(),
            6,
            None,
            watcher,
        );
        scan.poll(7, None, true).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(5, missing_hash)]);
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn count_wait_rescans_lower_confirmed_replacement_after_old_header_disappears() {
        use alloy::primitives::Address;
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let (provider, mut watcher, rx) = confirmed_priority_processor(mock.clone()).await;
        watcher.next_position = (6, 5);
        watcher.delivered_block_hash = Some(B256::repeat_byte(6));
        let (old_log, old_hash) = priority_log(5, 50, 10, B256::repeat_byte(10));
        let old_tx = L1PriorityEnvelope::try_from(
            NewPriorityRequest::decode_log(&old_log.inner).unwrap().data,
        )
        .unwrap();

        // SYSCOIN: The old ID 5 is gone on a shorter branch at head 9. Its
        // count is 5, and the absent block-10 header must not trap this event.
        mock.push_success(&count(5));
        mock.push_success(&alloy::primitives::U64::from(9));
        mock.push_success(&None::<alloy::rpc::types::Block>);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            watcher.enqueue(&provider, old_tx, &old_log),
        )
        .await
        .expect("stale count wait must return to the outer scan");
        assert!(matches!(result, Err(L1WatcherError::PriorityReorg(6))));
        assert!(rx.try_iter().next().is_none());
        assert_eq!(mock.read_q().len(), 1);
        mock.pop_response();

        let (old_prefix, _) = priority_log(4, 44, 6, B256::repeat_byte(6));
        let (replacement, replacement_hash) = priority_log(5, 55, 7, B256::repeat_byte(107));
        // SYSCOIN: A later fork adds ID 5 at block 7; the outer rescan must
        // accept this payload after abandoning the stale block-10 event.
        assert_ne!(old_hash, replacement_hash);
        mock.push_success(&[old_prefix, replacement]);
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(9));
        mock.push_success(&block(7, B256::repeat_byte(107)));
        mock.push_success(&block(6, B256::repeat_byte(6)));
        mock.push_success(&count(6));
        let mut scan = crate::L1Watcher::new_confirmed(
            L1WatcherConfig {
                max_blocks_to_process: 5,
                confirmations: 2,
                poll_interval: Duration::from_secs(1),
                finalized_poll_interval: Duration::from_secs(1),
                logs_cache_capacity: 0,
            },
            provider,
            Address::ZERO.into(),
            6,
            None,
            watcher,
        );
        scan.poll(7, None, true).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(5, replacement_hash)]);
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn adjacent_priority_log_checks_replaced_block_before_second_delivery() {
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let (provider, mut watcher, rx) = confirmed_priority_processor(mock.clone()).await;
        let old_block = B256::repeat_byte(10);
        let (first, first_hash) = priority_log(5, 55, 10, old_block);
        let (second, _) = priority_log(6, 66, 10, old_block);
        let first_tx = L1PriorityEnvelope::try_from(
            NewPriorityRequest::decode_log(&first.inner).unwrap().data,
        )
        .unwrap();
        let second_tx = L1PriorityEnvelope::try_from(
            NewPriorityRequest::decode_log(&second.inner).unwrap().data,
        )
        .unwrap();

        mock.push_success(&count(7));
        mock.push_success(&alloy::primitives::U64::from(12));
        mock.push_success(&block(10, old_block));
        mock.push_success(&block(9, B256::repeat_byte(9)));
        watcher.enqueue(&provider, first_tx, &first).await.unwrap();

        // SYSCOIN: The old second log still has ID 6 and the cached count is 7. Only a
        // per-delivery header read can catch the different canonical payload.
        mock.push_success(&alloy::primitives::U64::from(12));
        mock.push_success(&block(10, B256::repeat_byte(110)));
        let err = watcher
            .enqueue(&provider, second_tx, &second)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("reconcile before restart"));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(5, first_hash)]);
        assert_eq!(watcher.next_l1_priority_id, 6);
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn quiet_same_height_priority_fork_reconciles_count_without_next_head() {
        use alloy::transports::mock::Asserter;
        let mock = Asserter::new();
        let (mut scan, rx) = confirmed_priority_scan(mock.clone(), 10, (9, 0)).await;

        // SYSCOIN: The old branch has no ID 5 in its confirmed block 10.
        mock.push_success(&Vec::<Log>::new());
        mock.push_success(&count(5));
        scan.poll(10, None, true).await.unwrap();
        assert!(rx.try_iter().next().is_none());
        assert!(mock.read_q().is_empty());

        // SYSCOIN: An empty-to-empty fork must not trigger another getLogs scan.
        mock.push_success(&block(9, B256::repeat_byte(9)));
        mock.push_success(&count(5));
        scan.poll(10, None, false).await.unwrap();
        assert!(rx.try_iter().next().is_none());
        assert!(mock.read_q().is_empty());

        // SYSCOIN: Another same-height fork inserts two requests into the scanned block.
        // No newer L1 head is supplied: recovery must happen on this poll.
        let (first, first_hash) = priority_log(5, 51, 10, B256::repeat_byte(110));
        let (second, second_hash) = priority_log(6, 61, 10, B256::repeat_byte(110));
        mock.push_success(&block(9, B256::repeat_byte(9)));
        mock.push_success(&count(7));
        mock.push_success(&alloy::primitives::U64::from(12));
        mock.push_success(&block(9, B256::repeat_byte(9)));
        mock.push_success(&[first, second]);
        mock.push_success(&count(7));
        mock.push_success(&alloy::primitives::U64::from(12));
        mock.push_success(&block(10, B256::repeat_byte(110)));
        mock.push_success(&block(9, B256::repeat_byte(9)));
        mock.push_success(&alloy::primitives::U64::from(12));
        mock.push_success(&block(10, B256::repeat_byte(110)));
        mock.push_success(&count(7));
        scan.poll(10, None, false).await.unwrap();
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [(5, first_hash), (6, second_hash)]
        );
        assert!(mock.read_q().is_empty());

        // SYSCOIN: A linked idle poll does not query the count or enqueue duplicates.
        scan.poll(10, None, true).await.unwrap();
        assert!(rx.try_iter().next().is_none());
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn shorter_confirmed_head_rewinds_to_new_priority_request() {
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let (mut scan, rx) = confirmed_priority_scan(mock.clone(), 9, (8, 5)).await;

        // SYSCOIN: Block 10 was scanned empty at a latest height of 12.
        mock.push_success(&Vec::<Log>::new());
        mock.push_success(&count(5));
        scan.poll(10, None, true).await.unwrap();
        assert!(mock.read_q().is_empty());

        // SYSCOIN: Below the delivered position there is no eligible suffix to
        // search, so a shorter cap must not make a historical count call.
        mock.push_success(&block(8, B256::repeat_byte(8)));
        scan.poll(7, None, false).await.unwrap();
        assert!(mock.read_q().is_empty());
        assert!(rx.try_iter().next().is_none());

        // SYSCOIN: The replacement head at 11 confirms a new ID 5 in block 9. It
        // must be delivered without waiting for the head to regain height 12.
        let (new_log, new_hash) = priority_log(5, 55, 9, B256::repeat_byte(109));
        mock.push_success(&block(8, B256::repeat_byte(8)));
        mock.push_success(&[new_log]);
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(11));
        mock.push_success(&block(9, B256::repeat_byte(109)));
        mock.push_success(&block(8, B256::repeat_byte(8)));
        mock.push_success(&count(6));
        scan.poll(9, None, false).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(5, new_hash)]);
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn low_count_retreat_preserves_next_confirmed_block() {
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let (mut scan, rx) = confirmed_priority_scan(mock.clone(), 8, (7, 5)).await;

        // SYSCOIN: The original confirmed cap 10 had no request after ID 4.
        mock.push_success(&Vec::<Log>::new());
        mock.push_success(&count(5));
        scan.poll(10, None, true).await.unwrap();

        // SYSCOIN: A shorter changed head confirms only through block 7. Its
        // equal count cannot justify retaining the old cursor at block 11.
        mock.push_success(&block(7, B256::repeat_byte(7)));
        mock.push_success(&count(5));
        scan.poll(7, None, false).await.unwrap();
        assert!(rx.try_iter().next().is_none());
        assert!(mock.read_q().is_empty());

        // SYSCOIN: The next linked head confirms ID 5 at block 8. There is no
        // further fork notification and the old cap 10 is never regained.
        let (new_log, new_hash) = priority_log(5, 58, 8, B256::repeat_byte(108));
        mock.push_success(&[new_log]);
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(10));
        mock.push_success(&block(8, B256::repeat_byte(108)));
        mock.push_success(&block(7, B256::repeat_byte(7)));
        mock.push_success(&count(6));
        scan.poll(8, None, true).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(5, new_hash)]);
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn quiet_count_ahead_keeps_rewind_when_head_retreats_during_retry() {
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let (mut scan, rx) = confirmed_priority_scan(mock.clone(), 8, (7, 5)).await;

        // SYSCOIN: The old head at 12 allowed an empty scan through block 10.
        mock.push_success(&Vec::<Log>::new());
        mock.push_success(&count(5));
        scan.poll(10, None, true).await.unwrap();

        // SYSCOIN: The changed head exposes a higher count at 10, then retreats
        // during the retry delay so only block 7 remains confirmed.
        let (old_prefix, _) = priority_log(4, 40, 7, B256::repeat_byte(7));
        mock.push_success(&block(7, B256::repeat_byte(7)));
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(9));
        mock.push_success(&block(7, B256::repeat_byte(7)));
        mock.push_success(&[old_prefix]);
        mock.push_success(&count(5));
        scan.poll(10, None, false).await.unwrap();
        assert!(rx.try_iter().next().is_none());
        assert!(mock.read_q().is_empty());

        // SYSCOIN: When block 8 becomes confirmed, its new ID must be read from
        // the retained rewind position without waiting for cap 10 again.
        let (new_log, new_hash) = priority_log(5, 55, 8, B256::repeat_byte(108));
        mock.push_success(&[new_log]);
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(10));
        mock.push_success(&block(8, B256::repeat_byte(108)));
        mock.push_success(&block(7, B256::repeat_byte(7)));
        mock.push_success(&count(6));
        scan.poll(8, None, true).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(5, new_hash)]);
        assert!(mock.read_q().is_empty());
    }

    #[tokio::test]
    async fn ordinary_incomplete_window_keeps_rewind_when_head_retreats() {
        use alloy::transports::mock::Asserter;

        let mock = Asserter::new();
        let (mut scan, rx) = confirmed_priority_scan(mock.clone(), 8, (7, 5)).await;

        // SYSCOIN: Block 9 was scanned empty before the count later advanced.
        mock.push_success(&Vec::<Log>::new());
        mock.push_success(&count(5));
        scan.poll(9, None, true).await.unwrap();

        // SYSCOIN: The ordinary block-10 window misses ID 5, then the head
        // retreats during retry. Its old window start cannot remain the cursor.
        let (old_prefix, _) = priority_log(4, 40, 7, B256::repeat_byte(7));
        mock.push_success(&Vec::<Log>::new());
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(9));
        mock.push_success(&block(7, B256::repeat_byte(7)));
        mock.push_success(&[old_prefix]);
        mock.push_success(&count(5));
        scan.poll(10, None, true).await.unwrap();
        assert!(rx.try_iter().next().is_none());
        assert!(mock.read_q().is_empty());

        // SYSCOIN: Once cap reaches 8, the newly confirmed ID is still in range.
        let (new_log, new_hash) = priority_log(5, 56, 8, B256::repeat_byte(108));
        mock.push_success(&[new_log]);
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(10));
        mock.push_success(&block(8, B256::repeat_byte(108)));
        mock.push_success(&block(7, B256::repeat_byte(7)));
        mock.push_success(&count(6));
        scan.poll(8, None, true).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(5, new_hash)]);
        assert!(mock.read_q().is_empty());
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
            delivered_block_hash: None,
            max_blocks: 5,
            zk_chain: ZkChain::new(Address::ZERO, provider.clone()),
            cached_total_priority_ops_resp: Some(5),
            confirmations: 0,
            finalized_priority: false,
            finalized_poll_interval: Duration::from_secs(1),
            refresh_suffix: None,
            sink: Box::new(sink),
        };
        // The first read still omits ID 2. The second stops at ID 2, and the third
        // includes both the restart overlap and the already delivered prefix.
        let block = |height: u64, hash| {
            let mut block: alloy::rpc::types::Block = Default::default();
            block.header.inner.number = height;
            block.header.hash = hash;
            block
        };
        for logs in [
            vec![priority(4)],
            vec![priority(4), priority(2)],
            vec![priority(4), priority(1), priority(3), priority(2)],
        ] {
            mock.push_success(&logs);
            mock.push_success(&alloy::primitives::U64::from(12));
            mock.push_success(&block(10, B256::repeat_byte(10)));
            if logs.len() == 2 {
                mock.push_success(&alloy::primitives::U64::from(12));
                mock.push_success(&block(9, B256::repeat_byte(9)));
            } else if logs.len() == 4 {
                mock.push_success(&block(9, B256::repeat_byte(9)));
                mock.push_success(&alloy::primitives::U64::from(12));
                mock.push_success(&block(10, B256::repeat_byte(10)));
                mock.push_success(&block(9, B256::repeat_byte(9)));
                mock.push_success(&alloy::primitives::U64::from(12));
                mock.push_success(&block(10, B256::repeat_byte(10)));
            }
        }
        watcher
            .process_raw_event(&provider, priority(4))
            .await
            .unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [2, 3, 4]);
        assert_eq!(watcher.next_l1_priority_id, 5);
        assert_eq!(
            ProcessRawEvents::take_suffix_refresh(&mut watcher)
                .unwrap()
                .confirmed_through,
            12
        );
        watcher.confirmations = 2;
        // A matching trigger does not authorize replay of an orphaned delivery.
        mock.push_success(&block(11, B256::repeat_byte(11)));
        mock.push_success(&block(10, B256::repeat_byte(99)));
        let err = watcher
            .check_priority_anchor(&provider, 11, B256::repeat_byte(11))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("reconcile before restart"));

        // An L1 reorg replaces the next trigger. Keep the delivered prefix but
        // abandon this poll, including the old suffix and its cached count.
        let mut trigger = priority(6);
        trigger.block_number = Some(11);
        trigger.block_hash = Some(B256::repeat_byte(11));
        let mut replacement = priority(5);
        replacement.block_number = Some(11);
        replacement.log_index = trigger.log_index;
        replacement.block_hash = Some(B256::repeat_byte(12));
        let mut stale = trigger.clone();
        stale.inner = priority(7).inner;
        stale.log_index = Some(7);
        let count = |total: u64| {
            alloy::primitives::Bytes::from(U256::from(total).to_be_bytes::<32>().to_vec())
        };
        mock.push_success(&[trigger, stale]);
        // The trigger is replaced while waiting for the count to include the missing ID.
        mock.push_success(&count(5));
        mock.push_success(&alloy::primitives::U64::from(13));
        mock.push_success(&block(11, B256::repeat_byte(11)));
        mock.push_success(&block(10, B256::repeat_byte(10)));
        mock.push_success(&count(7));
        mock.push_success(&[replacement.clone()]);
        mock.push_success(&alloy::primitives::U64::from(13));
        mock.push_success(&block(11, B256::repeat_byte(12)));
        mock.push_success(&block(10, B256::repeat_byte(10)));
        mock.push_success(&alloy::primitives::U64::from(13));
        mock.push_success(&[priority(4), replacement]);
        mock.push_success(&count(6));
        mock.push_success(&alloy::primitives::U64::from(13));
        mock.push_success(&block(11, B256::repeat_byte(12)));
        mock.push_success(&block(10, B256::repeat_byte(10)));
        let mut scan = crate::L1Watcher::new_confirmed(
            L1WatcherConfig {
                max_blocks_to_process: 5,
                confirmations: 2,
                poll_interval: Duration::from_secs(1),
                finalized_poll_interval: Duration::from_secs(1),
                logs_cache_capacity: 0,
            },
            provider,
            Address::ZERO.into(),
            11,
            None,
            watcher,
        );
        mock.push_success(&count(6));
        scan.poll(11, None, true).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [5]);

        // Only the first repair has 7 and 9 on either side of 8. Only the initial
        // poll has 10. Block 13 lost a confirmation while 12 stayed canonical.
        let at = |id, height| Log {
            block_number: Some(height),
            block_hash: Some(B256::repeat_byte(height as u8)),
            ..priority(id)
        };
        mock.push_success(&[at(8, 12), at(10, 12), at(11, 13)]);
        mock.push_success(&count(12));
        for repair in [
            vec![at(7, 12), at(8, 12), at(9, 12)],
            vec![at(6, 12), at(8, 12)],
        ] {
            mock.push_success(&repair);
            mock.push_success(&alloy::primitives::U64::from(14));
            mock.push_success(&block(12, B256::repeat_byte(12)));
            mock.push_success(&block(11, B256::repeat_byte(12)));
        }
        mock.push_success(&alloy::primitives::U64::from(14));
        mock.push_success(&block(12, B256::repeat_byte(12)));
        mock.push_success(&block(11, B256::repeat_byte(12)));
        for _ in 0..4 {
            mock.push_success(&alloy::primitives::U64::from(14));
            mock.push_success(&block(12, B256::repeat_byte(12)));
        }
        mock.push_success(&count(11));
        scan.poll(13, None, true).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [6, 7, 8, 9, 10]);
        mock.push_success(&[at(11, 13)]);
        mock.push_success(&alloy::primitives::U64::from(15));
        mock.push_success(&block(13, B256::repeat_byte(13)));
        mock.push_success(&block(12, B256::repeat_byte(12)));
        mock.push_success(&count(12));
        scan.poll(13, None, true).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [11]);
        assert!(mock.read_q().is_empty());

        // A later log never arrives to expose the omitted final request.
        mock.push_success(&Vec::<Log>::new());
        mock.push_success(&count(13));
        mock.push_success(&alloy::primitives::U64::from(16));
        mock.push_success(&block(13, B256::repeat_byte(13)));
        mock.push_success(&[at(11, 13), at(12, 14)]);
        mock.push_success(&count(13));
        mock.push_success(&alloy::primitives::U64::from(16));
        mock.push_success(&block(14, B256::repeat_byte(14)));
        mock.push_success(&block(13, B256::repeat_byte(13)));
        mock.push_success(&count(13));
        scan.poll(14, None, true).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [12]);
        assert!(mock.read_q().is_empty());

        // Even when the scan has no work, a missing header is retried. A linked head
        // needs no extra header call.
        scan.poll(14, None, true).await.unwrap();
        mock.push_success(&None::<alloy::rpc::types::Block>);
        mock.push_success(&block(14, B256::repeat_byte(14)));
        scan.poll(13, None, false).await.unwrap();
        assert!(mock.read_q().is_empty());

        // The latest count can already cover the new ID on a different prefix.
        mock.push_success(&[at(13, 15)]);
        mock.push_success(&count(14));
        mock.push_success(&alloy::primitives::U64::from(17));
        mock.push_success(&block(15, B256::repeat_byte(15)));
        mock.push_success(&block(14, B256::repeat_byte(99)));
        let err = scan.poll(15, None, true).await.unwrap_err();
        assert!(err.to_string().contains("reconcile before restart"));
        assert!(mock.read_q().is_empty());
        assert_eq!(rx.try_iter().count(), 0);

        // SYSCOIN: a quiet same-height replacement has no next ID to expose the fork.
        mock.push_success(&block(14, B256::repeat_byte(99)));
        let err = scan.poll(14, None, false).await.unwrap_err();
        assert!(err.to_string().contains("reconcile before restart"));
        assert!(mock.read_q().is_empty());
        assert_eq!(rx.try_iter().count(), 0);
    }

    // SYSCOIN: Exercise the real priority pool handoff without a multivm node build.
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/priority_reorg_control.test.rs"
    ));
}
