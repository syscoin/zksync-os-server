use std::collections::HashSet;
use zk_ee_prev::{common_structs::MAX_NUMBER_OF_LOGS, system::MAX_NATIVE_COMPUTATIONAL};
use zksync_os_batcher_metrics::BATCHER_METRICS;
use zksync_os_storage_api::ReplayRecord;
use zksync_os_types::{BlockOutput, ProtocolSemanticVersion, SystemTxType, ZkTxType};

#[derive(Default, Clone)]
pub(crate) struct BatchInfoAccumulator {
    // Accumulated values
    pub native_cycles: u64,
    pub pubdata_bytes: u64,
    pub l2_to_l1_logs_count: u64,
    pub block_count: u64,
    pub tx_count: u64,
    pub has_upgrade_tx: bool,
    pub interop_roots_count: u64,
    pub should_seal_for_gateway_migration: bool,

    pub protocol_versions: HashSet<ProtocolSemanticVersion>,
    pub execution_versions: HashSet<u32>,

    // Limits
    pub tx_per_batch_limit: u64,
    pub batch_pubdata_limit_bytes: u64,
    pub interop_roots_per_batch_limit: u64,
}

impl BatchInfoAccumulator {
    pub fn new(
        tx_per_batch_limit: u64,
        batch_pubdata_limit_bytes: u64,
        interop_roots_per_batch_limit: u64,
    ) -> Self {
        Self {
            tx_per_batch_limit,
            batch_pubdata_limit_bytes,
            interop_roots_per_batch_limit,
            ..Default::default()
        }
    }

    pub fn add(&mut self, block_output: &BlockOutput, replay_record: &ReplayRecord) -> &Self {
        self.native_cycles += block_output.computational_native_used;
        self.pubdata_bytes += block_output.pubdata_used();
        self.l2_to_l1_logs_count += block_output
            .tx_results
            .iter()
            .map(|tx_result| tx_result.as_ref().map_or(0, |tx| tx.l2_to_l1_logs.len()))
            .sum::<usize>() as u64;
        self.block_count += 1;
        self.tx_count += replay_record.transactions.len() as u64;
        self.execution_versions
            .insert(replay_record.block_context.execution_version);
        self.protocol_versions
            .insert(replay_record.protocol_version.clone());
        self.interop_roots_count += replay_record
            .transactions
            .iter()
            .map(|tx| {
                if let Some(SystemTxType::ImportInteropRoots(roots_count)) = tx.as_system_tx_type()
                {
                    *roots_count
                } else {
                    0
                }
            })
            .sum::<u64>();

        // If there is a chain id update transaction not in the first block(note `self.block_count > 1`), we need to seal the batch for gateway migration(so it goes in the first block of the next batch)
        if replay_record.transactions.iter().any(|tx| {
            matches!(
                tx.as_system_tx_type(),
                Some(SystemTxType::SetSLChainId(_, _))
            )
        }) && self.block_count > 1
        {
            self.should_seal_for_gateway_migration = true;
        }

        if !self.has_upgrade_tx
            && replay_record
                .transactions
                .iter()
                .any(|tx| tx.tx_type() == ZkTxType::Upgrade)
        {
            // Sanity check: upgrade tx must be either the only tx in the block,
            // or followed by exactly one placeholder SetSLChainId tx on post-v31
            // protocols.
            assert!(
                replay_record.transactions.len() == 1
                    || (replay_record.transactions.len() == 2
                        && replay_record.protocol_version.is_post_v31()
                        && matches!(
                            replay_record.transactions[1].as_system_tx_type(),
                            Some(SystemTxType::SetSLChainId(_, u64::MAX))
                        )),
                "upgrade tx must be the only tx in the block (or followed by a single placeholder SetSLChainId tx on post-v31 protocols): {replay_record:?}"
            );
            self.has_upgrade_tx = true;
        }

        self
    }

    /// Checks if the batch should be sealed based on the content of the blocks.
    /// e.g. due to the block count limit, tx count limit, or pubdata size limit.
    pub fn should_seal(&self) -> bool {
        // With current implementation, sealer assumes that the first block in the batch
        // can always be included, so we shouldn't return `true` until we add one more block here.
        // Otherwise, we will end up in a situation where the first block is never included in any batch.
        if self.has_upgrade_tx && self.block_count > 1 {
            BATCHER_METRICS.seal_reason[&"upgrade_tx"].inc();
            tracing::debug!("Batcher: sealing batch due to upgrade transaction");
            return true;
        }

        // If patch upgrade was executed, then we will not have an upgrade tx, but we still need to seal the previous
        // batch to make sure that all the blocks within a batch have the same protocol version.
        if self.protocol_versions.len() > 1 {
            BATCHER_METRICS.seal_reason[&"protocol_version_change"].inc();
            tracing::debug!("Batcher: protocol version changed within the batch");
            return true;
        }

        if self.tx_count > self.tx_per_batch_limit {
            BATCHER_METRICS.seal_reason[&"tx_per_batch"].inc();
            tracing::debug!("Batcher: reached tx per batch limit");
            return true;
        }

        if self.native_cycles > MAX_NATIVE_COMPUTATIONAL {
            BATCHER_METRICS.seal_reason[&"native_cycles"].inc();
            tracing::debug!("Batcher: reached native cycles limit for the batch");
            return true;
        }

        if self.pubdata_bytes > self.batch_pubdata_limit_bytes {
            BATCHER_METRICS.seal_reason[&"pubdata"].inc();
            tracing::debug!("Batcher: reached pubdata bytes limit for the batch");
            return true;
        }

        if self.l2_to_l1_logs_count > MAX_NUMBER_OF_LOGS {
            BATCHER_METRICS.seal_reason[&"l2_l1_logs"].inc();
            tracing::debug!("Batcher: reached max number of L2 to L1 logs");
            return true;
        }

        if self.interop_roots_count > self.interop_roots_per_batch_limit {
            BATCHER_METRICS.seal_reason[&"interop_roots"].inc();
            tracing::debug!("Batcher: reached max number of interop roots per batch");
            return true;
        }

        // In case SL chain id update tx is present but not in the first block, we need to seal and
        // exclude. It will then go in the first block of the next batch.
        if self.should_seal_for_gateway_migration {
            BATCHER_METRICS.seal_reason[&"chain_id_update_tx"].inc();
            tracing::debug!(
                "Batcher: sealing batch due to chain id update transaction, which should go in the first block of the next batch"
            );
            return true;
        }

        // TODO: once upgrade functionality is implemented in the sequencer, this check will be equivalent
        // to the `protocol_versions` one above, so we can remove this logic.
        if self.execution_versions.len() > 1 {
            BATCHER_METRICS.seal_reason[&"execution_version_change"].inc();
            tracing::debug!("Batcher: ZKsync OS version changed within the batch");
            return true;
        }

        false
    }

    // Retain the v32 multi-block pubdata headroom while admitting a full first block.
    pub(super) fn exceeds_direct_budget(&self) -> bool {
        self.block_count > 1000
            || (self.block_count > 1
                && self.pubdata_bytes.saturating_add(4096) > self.batch_pubdata_limit_bytes)
    }

    pub fn report_accumulated_resources_to_metrics(&self) {
        BATCHER_METRICS
            .computational_native_used_per_batch
            .observe(self.native_cycles);
        BATCHER_METRICS
            .pubdata_per_batch
            .observe(self.pubdata_bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::BatchInfoAccumulator;
    use alloy::consensus::{Header, Sealed};
    use alloy::primitives::{Address, B256, U256};
    use semver::Version;
    use zksync_os_storage_api::{BlockContext, BlockHashes, ReplayRecord};
    use zksync_os_types::{
        BlockOutput, BlockPubdata, BlockStartCursors, ExecutionVersion, ProtocolSemanticVersion,
    };

    #[test]
    fn direct_budget_is_inclusive_and_preserves_first_block() {
        let mut acc = BatchInfoAccumulator::new(10_000, 2_097_152, 1000);
        acc.block_count = 1;
        acc.pubdata_bytes = acc.batch_pubdata_limit_bytes;
        assert!(!acc.exceeds_direct_budget());
        acc.block_count = 2;
        assert!(acc.exceeds_direct_budget());
        acc.pubdata_bytes -= 4096;
        acc.block_count = 1000;
        assert!(!acc.exceeds_direct_budget());
        acc.block_count += 1;
        assert!(acc.exceeds_direct_budget());
    }

    fn dummy_block_output(pubdata: BlockPubdata) -> BlockOutput {
        let header = Header {
            number: 1,
            timestamp: 11,
            ..Default::default()
        };
        BlockOutput {
            header: Sealed::new_unchecked(header, B256::ZERO),
            tx_results: vec![],
            frame_receipts: Default::default(),
            frame_fee_payments: Default::default(),
            storage_writes: vec![],
            account_diffs: vec![],
            published_preimages: vec![],
            pubdata,
            computational_native_used: 0,
        }
    }

    fn dummy_replay_record() -> ReplayRecord {
        ReplayRecord::new(
            BlockContext {
                chain_id: 270,
                block_number: 1,
                block_hashes: BlockHashes::default(),
                timestamp: 11,
                eip1559_basefee: U256::ZERO,
                pubdata_price: U256::ZERO,
                native_price: U256::ZERO,
                coinbase: Address::ZERO,
                gas_limit: 0,
                pubdata_limit: 0,
                mix_hash: U256::ZERO,
                execution_version: ExecutionVersion::V7 as u32,
                blob_fee: U256::ZERO,
            },
            vec![],
            10,
            Version::new(0, 0, 0),
            ProtocolSemanticVersion::new(0, 32, 0),
            B256::ZERO,
            vec![],
            BlockStartCursors::default(),
        )
    }

    fn root_record(number: u64) -> ReplayRecord {
        use zksync_os_types::{InteropRoot, SystemTxEnvelope};

        let mut record = dummy_replay_record();
        record.protocol_version = ProtocolSemanticVersion::new(0, 33, 3);
        record.block_context.timestamp = number;
        let root = InteropRoot {
            chainId: U256::from(31337),
            blockOrBatchNumber: U256::from(number),
            timestamp: U256::from(number),
            sides: vec![B256::from(U256::from(number))],
        };
        record.transactions =
            vec![SystemTxEnvelope::import_interop_roots(vec![root], number).into()];
        record
    }

    #[test]
    fn direct_imports_keep_the_first_blocks_bounded_deadline() {
        use super::super::batch_deadline_policy::BatchDeadline;
        use std::time::Duration;

        let timeout = Duration::from_secs(60);
        let mut live = BatchDeadline::default();
        let records = [root_record(50), root_record(150), root_record(86_449)];
        for record in records {
            assert_eq!(live.observe(&record, timeout, true), 86_450);
            assert_eq!(
                BatchDeadline::default().observe(&record, timeout, false),
                record.block_context.timestamp + 60
            );
        }

        let mut legacy = root_record(50);
        legacy.protocol_version = ProtocolSemanticVersion::new(0, 32, 0);
        assert_eq!(
            BatchDeadline::default().observe(&legacy, timeout, true),
            110
        );
    }

    fn l1_request<T: zksync_os_types::L1TxType>() -> zksync_os_types::L1Envelope<T> {
        use zksync_os_types::{L1Envelope, L1Tx};
        L1Envelope {
            inner: L1Tx {
                hash: B256::ZERO,
                initiator: Address::ZERO,
                to: Address::ZERO,
                gas_limit: 100_000,
                gas_per_pubdata_byte_limit: 800,
                max_fee_per_gas: 1,
                max_priority_fee_per_gas: 0,
                nonce: 0,
                value: U256::ZERO,
                to_mint: U256::ZERO,
                refund_recipient: Address::ZERO,
                input: Default::default(),
                factory_deps: vec![],
                marker: Default::default(),
            },
        }
    }

    #[test]
    fn ordinary_work_wakes_an_idle_batch_from_its_original_timestamp() {
        use super::super::batch_deadline_policy::BatchDeadline;
        use alloy::consensus::{SignableTransaction, TxLegacy};
        use alloy::primitives::Signature;
        use std::time::Duration;
        use zksync_os_types::{L1PriorityTxType, L2Envelope, SystemTxEnvelope, ZkEnvelope};

        let timeout = Duration::from_secs(60);
        let paid = ZkEnvelope::L2(L2Envelope::Legacy(
            TxLegacy::default().into_signed(Signature::new(U256::ONE, U256::ONE, false)),
        ))
        .try_into_recovered()
        .unwrap();
        let priority = l1_request::<L1PriorityTxType>().into();
        let fee = SystemTxEnvelope::set_interop_fee(U256::ONE, 1).into();
        let mut cases = vec![];
        for tx in [paid, priority, fee] {
            let mut mixed = root_record(500);
            mixed.transactions.push(tx);
            cases.push(mixed);
        }
        let mut forced = root_record(500);
        forced.force_preimages.push((B256::ZERO, vec![0]));
        cases.push(forced);
        let mut empty = root_record(500);
        empty.transactions.clear();
        cases.push(empty);

        for work in cases {
            let mut deadline = BatchDeadline::default();
            assert_eq!(deadline.observe(&root_record(50), timeout, true), 86_450);
            assert_eq!(deadline.observe(&work, timeout, true), 110);
            assert_eq!(deadline.observe(&root_record(510), timeout, true), 110);
        }
    }

    #[test]
    fn resource_and_upgrade_boundaries_still_split_imports() {
        let output = dummy_block_output(BlockPubdata::Length(5));
        let mut pending = BatchInfoAccumulator::new(100, 1000, 2);
        let first = root_record(50);
        let second = root_record(51);
        pending.add(&output, &first);
        assert!(!pending.clone().add(&output, &second).should_seal());
        let mut newer = second.clone();
        newer.protocol_version = ProtocolSemanticVersion::new(0, 33, 4);
        assert!(pending.clone().add(&output, &newer).should_seal());
        let mut upgrade = second.clone();
        upgrade.transactions = vec![l1_request::<zksync_os_types::UpgradeTxType>().into()];
        assert!(pending.clone().add(&output, &upgrade).should_seal());
        pending.add(&output, &second);
        assert!(pending.add(&output, &root_record(52)).should_seal());
    }

    #[test]
    fn accumulator_tracks_pubdata_used_not_pubdata_length() {
        let mut accumulator = BatchInfoAccumulator::new(100, 20, 100);

        accumulator.add(
            &dummy_block_output(BlockPubdata::Length(7)),
            &dummy_replay_record(),
        );

        assert_eq!(accumulator.pubdata_bytes, 7);
        assert!(!accumulator.should_seal());
    }

    #[test]
    fn pubdata_seal_limit_uses_pubdata_used() {
        let mut accumulator = BatchInfoAccumulator::new(100, 20, 100);

        accumulator.add(
            &dummy_block_output(BlockPubdata::Length(21)),
            &dummy_replay_record(),
        );
        accumulator.add(
            &dummy_block_output(BlockPubdata::Length(0)),
            &dummy_replay_record(),
        );

        assert!(accumulator.should_seal());
    }
}
