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
/// priority request is visible at the latest L1 block, and then inserts the corresponding
/// `L1PriorityEnvelope` into its sink.
pub struct L1TxWatcher {
    next_l1_priority_id: u64,
    next_position: (BlockNumber, u64),
    delivered_block_hash: Option<B256>,
    max_blocks: u64,
    zk_chain: ZkChain<NodeProvider>,
    cached_total_priority_ops_resp: Option<u64>,
    confirmations: u64,
    refresh_suffix: Option<SuffixRefresh>,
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

        let max_blocks = config.max_blocks_to_process.max(1);
        let resolve_start = move |next_l1_priority_id: u64| async move {
            let next_l1_block =
                find_l1_block_by_priority_id(&zk_chain, next_l1_priority_id).await?;
            tracing::info!(next_l1_block, "resolved on L1");
            let processor = Self {
                next_l1_priority_id,
                next_position: (next_l1_block, 0),
                delivered_block_hash: None,
                max_blocks,
                zk_chain,
                cached_total_priority_ops_resp: None,
                confirmations: config.confirmations,
                refresh_suffix: None,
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
            let start = find_l1_block_by_priority_id(&self.zk_chain, self.next_l1_priority_id)
                .await
                .map_err(L1WatcherError::Other)?;
            self.next_position = (start, 0);
        }
        self.cached_total_priority_ops_resp = None;
        Err(L1WatcherError::PriorityReorg(self.next_position.0))
    }

    async fn confirmed_height(
        &self,
        provider: &NodeProvider,
    ) -> Result<Option<BlockNumber>, L1WatcherError> {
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
        ready: bool,
    ) -> Result<Option<SuffixRefresh>, L1WatcherError> {
        // A shorter head can leave both checked hashes unchanged. Sample the
        // confirmation boundary before the headers, never after them.
        let confirmed_through = if ready {
            let Some(height) = self.confirmed_height(provider).await? else {
                return Ok(None);
            };
            height
        } else {
            BlockNumber::MAX
        };
        if !self
            .check_priority_anchor(provider, height, expected)
            .await?
        {
            return Ok(None);
        }
        if confirmed_through < height {
            self.cached_total_priority_ops_resp = None;
            return Err(L1WatcherError::PriorityReorg(self.next_position.0));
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
        let total = self
            .zk_chain
            .get_total_priority_txs_at_block(BlockId::Number(BlockNumberOrTag::Latest))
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
            let ready = response.as_ref().is_ok_and(|logs| !logs.is_empty());
            if let Some(mut refresh) = self
                .checked_window(provider, stop.0, expected, ready)
                .await?
            {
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
        if visible {
            // SYSCOIN: the count alone cannot identify the transaction. Reuse a checked
            // block for adjacent log positions, never for a different hash or height.
            if self.delivered_block_hash != Some(hash) || self.next_position.0 != pos.0 {
                let mut delay = Duration::from_millis(200);
                while !self.check_priority_anchor(provider, pos.0, hash).await? {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(10));
                }
            }
        } else {
            // A replacement can make the count sufficient for a different transaction
            // with this ID. Check the headers after the count, including on success.
            loop {
                if let Some(refresh) = self.checked_window(provider, pos.0, hash, visible).await?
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
        tracing::debug!(priority_id = id, hash = ?tx.hash(), "sending new priority transaction for processing");
        self.sink.push(Arc::new(tx)).await;
        self.next_l1_priority_id = id + 1;
        self.next_position = (pos.0, pos.1 + 1);
        self.delivered_block_hash = Some(hash);
        Ok(())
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
        mut delay: Duration,
    ) -> Result<Option<(BlockNumber, BlockNumber)>, L1WatcherError> {
        // A quiet queue has no next log to expose an omission. The latest count
        // can also include unconfirmed requests outside this window.
        let (from, through) = range.into_inner();
        let from = from.max(self.next_position.0);
        let count = self
            .zk_chain
            .get_total_priority_txs_at_block(through.into())
            .await;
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
            let Some(confirmed) = self.confirmed_height(&provider).await? else {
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
                _ if confirmed < through => from,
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
                mock.push_success(&block(9, B256::repeat_byte(9)));
            } else if logs.len() == 4 {
                mock.push_success(&block(9, B256::repeat_byte(9)));
                mock.push_success(&block(10, B256::repeat_byte(10)));
                mock.push_success(&block(9, B256::repeat_byte(9)));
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
        mock.push_success(&block(12, B256::repeat_byte(12)));
        mock.push_success(&block(11, B256::repeat_byte(12)));
        mock.push_success(&count(11));
        scan.poll(13, None, true).await.unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [6, 7, 8, 9, 10]);
        mock.push_success(&[at(11, 13)]);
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
}
