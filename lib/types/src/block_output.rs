use alloy::consensus::{Header, Sealed};
use alloy::primitives::B256;
use zksync_os_interface::error::InvalidTransaction;
use zksync_os_interface::types::{AccountDiff, StorageWrite, TxOutput};

use crate::{
    ExecutionVersion, L2Envelope, ObservedFrameFee, ZkEnvelope, ZkReceiptEnvelope, ZkTransaction,
};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockPubdata {
    Bytes(Vec<u8>),
    Length(u64),
}

impl BlockPubdata {
    pub fn used(&self) -> u64 {
        match self {
            Self::Bytes(bytes) => bytes.len() as u64,
            Self::Length(length) => *length,
        }
    }

    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            Self::Length(_) => None,
        }
    }

    pub fn expect_bytes(&self) -> &[u8] {
        match self {
            Self::Bytes(bytes) => bytes,
            Self::Length(length) => {
                panic!("expected block pubdata bytes, found length-only pubdata: {length}")
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct BlockOutput {
    pub header: Sealed<Header>,
    pub tx_results: Vec<Result<TxOutput, InvalidTransaction>>,
    /// Indexed by included transactions, after removing rejected attempts.
    pub frame_receipts: BTreeMap<usize, ZkReceiptEnvelope>,
    /// Same included indices as frame_receipts; absent on old execution paths.
    pub frame_fee_payments: BTreeMap<usize, ObservedFrameFee>,
    pub storage_writes: Vec<StorageWrite>,
    pub account_diffs: Vec<AccountDiff>,
    pub published_preimages: Vec<(B256, Vec<u8>)>,
    pub pubdata: BlockPubdata,
    pub computational_native_used: u64,
}

impl BlockOutput {
    /// The forward system reports receipts at original attempt indices. Storage and
    /// RPC index only included transactions. Check the OS result at that boundary.
    pub fn attach_frame_receipts(&mut self, raw: Vec<(usize, Vec<u8>)>) -> alloy::rlp::Result<()> {
        self.attach_frame_receipts_inner(raw, None)
    }

    /// When the active VM supplies authoritative fees, require a one-to-one
    /// pairing with its canonical receipts. Remap both streams atomically.
    pub fn attach_observed_frame_receipts(
        &mut self,
        raw: Vec<(usize, Vec<u8>)>,
        fees: Vec<(usize, ObservedFrameFee)>,
    ) -> alloy::rlp::Result<()> {
        self.attach_frame_receipts_inner(raw, Some(fees))
    }

    fn attach_frame_receipts_inner(
        &mut self,
        raw: Vec<(usize, Vec<u8>)>,
        fees: Option<Vec<(usize, ObservedFrameFee)>>,
    ) -> alloy::rlp::Result<()> {
        let mut fees = fees.map(Vec::into_iter);
        if raw.is_empty() {
            if fees.as_mut().and_then(Iterator::next).is_some() {
                return Err(alloy::rlp::Error::Custom(
                    "canonical frame fee without receipt",
                ));
            }
            self.frame_receipts.clear();
            self.frame_fee_payments.clear();
            return Ok(());
        }
        let mut receipts = BTreeMap::new();
        let mut payments = BTreeMap::new();
        let mut raw = raw.into_iter().peekable();
        let mut included = 0;
        let mut cumulative = 0u64;
        for (attempt, result) in self.tx_results.iter().enumerate() {
            let Ok(output) = result else { continue };
            cumulative = cumulative
                .checked_add(output.gas_used)
                .ok_or(alloy::rlp::Error::Overflow)?;
            if raw.peek().is_some_and(|(index, _)| *index == attempt) {
                let (_, bytes) = raw.next().unwrap();
                let bridge_logs = output
                    .l2_to_l1_logs
                    .iter()
                    .map(|entry| crate::L2ToL1Log {
                        l2_shard_id: entry.log.l2_shard_id,
                        is_service: entry.log.is_service,
                        tx_number_in_block: entry.log.tx_number_in_block,
                        sender: entry.log.sender,
                        key: entry.log.key,
                        value: entry.log.value,
                    })
                    .collect();
                let receipt = ZkReceiptEnvelope::from_frame_bytes(&bytes, bridge_logs)?;
                if receipt.cumulative_gas_used() != cumulative || receipt.logs() != output.logs {
                    return Err(alloy::rlp::Error::Custom(
                        "frame receipt differs from transaction output",
                    ));
                }
                if let Some(fees) = &mut fees {
                    let Some((fee_attempt, fee)) = fees.next() else {
                        return Err(alloy::rlp::Error::Custom("missing canonical frame fee"));
                    };
                    let payer = receipt
                        .as_receipt()
                        .and_then(|r| r.frames.as_ref())
                        .map(|r| r.payer);
                    if fee_attempt != attempt || payer != Some(fee.payer) || fee.paid().is_none() {
                        return Err(alloy::rlp::Error::Custom(
                            "canonical frame fee differs from receipt",
                        ));
                    }
                    payments.insert(included, fee);
                }
                receipts.insert(included, receipt);
            }
            included += 1;
        }
        if raw.next().is_some() {
            return Err(alloy::rlp::Error::Custom(
                "invalid frame receipt attempt index",
            ));
        }
        if fees.as_mut().and_then(Iterator::next).is_some() {
            return Err(alloy::rlp::Error::Custom("unpaired canonical frame fee"));
        }
        self.frame_receipts = receipts;
        self.frame_fee_payments = payments;
        Ok(())
    }

    /// Called once included ZkTransactions are available. Use their cached
    /// canonical hashes; the execution stream need not decode/hash frames twice.
    pub fn validate_frame_fee_transactions(
        &self,
        transactions: &[ZkTransaction],
    ) -> alloy::rlp::Result<()> {
        if self.frame_fee_payments.is_empty() {
            return Ok(());
        }
        if self.frame_fee_payments.len() != self.frame_receipts.len() {
            return Err(alloy::rlp::Error::Custom(
                "incomplete canonical frame fee set",
            ));
        }
        for (&index, fee) in &self.frame_fee_payments {
            let matches = transactions.get(index).is_some_and(|tx| {
                *tx.hash() == fee.tx_hash
                    && matches!(
                        tx.envelope(),
                        ZkEnvelope::L2(L2Envelope::Frame(frame)) if frame.is_general()
                    )
            });
            let payer = self
                .frame_receipts
                .get(&index)
                .and_then(ZkReceiptEnvelope::as_receipt)
                .and_then(|r| r.frames.as_ref())
                .map(|r| r.payer);
            if !matches || payer != Some(fee.payer) || fee.paid().is_none() {
                return Err(alloy::rlp::Error::Custom(
                    "canonical frame fee transaction mismatch",
                ));
            }
        }
        Ok(())
    }

    pub fn pubdata_used(&self) -> u64 {
        self.pubdata.used()
    }

    pub fn pubdata_bytes(&self) -> Option<&[u8]> {
        self.pubdata.bytes()
    }

    pub fn expect_pubdata_bytes(&self) -> &[u8] {
        self.pubdata.expect_bytes()
    }

    pub fn assert_pubdata_form_for_execution(&self, execution_version: ExecutionVersion) {
        match execution_version {
            ExecutionVersion::V1
            | ExecutionVersion::V2
            | ExecutionVersion::V3
            | ExecutionVersion::V4
            | ExecutionVersion::V5
            | ExecutionVersion::V6 => {
                assert!(
                    matches!(&self.pubdata, BlockPubdata::Bytes(..)),
                    "execution version {execution_version:?} must emit full pubdata bytes",
                );
            }
            ExecutionVersion::V7 | ExecutionVersion::V8 => {
                assert!(
                    matches!(&self.pubdata, BlockPubdata::Length(..)),
                    "execution version {execution_version:?} must emit length-only pubdata",
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExecutionVersion, FrameEnvelope, FrameFeeAsset, L2Transaction, SystemTxEnvelope};
    use alloy::consensus::{Header, Sealable};
    use alloy::primitives::{Address, U256, address, hex};
    use zksync_os_interface::error::InvalidTransaction;
    use zksync_os_interface::types::{ExecutionResult, TxOutput};

    fn block_output(pubdata: BlockPubdata) -> BlockOutput {
        BlockOutput {
            header: Header::default().seal_slow(),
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

    #[test]
    fn frame_receipts_use_included_indices_after_rejections() {
        let raw = alloy::primitives::hex!(
            "06dd64940000000000000000000000000000000000000000c6c501c28080c0"
        );
        let mut block = block_output(BlockPubdata::Length(0));
        let output = |gas_used| TxOutput {
            execution_result: ExecutionResult::Revert(vec![]),
            gas_used,
            gas_refunded: 0,
            computational_native_used: 0,
            native_used: 0,
            pubdata_used: 0,
            contract_address: None,
            logs: vec![],
            l2_to_l1_logs: vec![],
            storage_writes: vec![],
        };
        block.tx_results = vec![
            Err(InvalidTransaction::FilteredByValidator),
            Ok(output(40)),
            Ok(output(60)),
        ];
        assert!(
            block
                .attach_frame_receipts(vec![(0, raw.to_vec())])
                .is_err()
        );
        assert!(
            block
                .attach_frame_receipts(vec![(1, raw.to_vec())])
                .is_err()
        );
        block
            .attach_frame_receipts(vec![(2, raw.to_vec())])
            .unwrap();
        assert_eq!(
            block.frame_receipts.keys().copied().collect::<Vec<_>>(),
            [1]
        );
    }

    fn sample_output(gas_used: u64) -> TxOutput {
        TxOutput {
            execution_result: ExecutionResult::Revert(vec![]),
            gas_used,
            gas_refunded: 0,
            computational_native_used: 0,
            native_used: 0,
            pubdata_used: 0,
            contract_address: None,
            logs: vec![],
            l2_to_l1_logs: vec![],
            storage_writes: vec![],
        }
    }

    #[test]
    fn observed_fee_indexes_and_wire_receipts_survive_rejected_attempts() {
        let mut raw = hex!("06dd64940000000000000000000000000000000000000000c6c501c28080c0");
        raw[23] = 0xc6; // nonzero receipt payer, not the following frame-list prefix
        let frame = FrameEnvelope::parse_general(
            alloy::primitives::hex::decode(
                include_str!("../tests/fixtures/eip8141-proxy-install.hex").trim(),
            )
            .unwrap()
            .into(),
        )
        .unwrap();
        let sender = frame.claimed_sender();
        let tx: ZkTransaction =
            L2Transaction::new_unchecked(L2Envelope::Frame(frame), sender).into();
        let system = ZkTransaction::from(SystemTxEnvelope::set_sl_chain_id(57, u64::MAX));
        let fee = ObservedFrameFee {
            tx_hash: *tx.hash(),
            payer: address!("00000000000000000000000000000000000000c6"),
            asset: FrameFeeAsset::PrepaidZkSys {
                tank: Address::new([0x58; 20]),
            },
            reserved: U256::from(200),
            base: U256::from(120),
            tip: U256::from(30),
            refund: U256::from(50),
        };

        let mut block = block_output(BlockPubdata::Length(0));
        block.tx_results = vec![
            Err(InvalidTransaction::FilteredByValidator),
            Ok(sample_output(40)),
            Err(InvalidTransaction::InvalidEncoding),
            Ok(sample_output(60)),
        ];
        let receipts = vec![(3, raw.to_vec())];
        for bad in [
            vec![],
            vec![(2, fee)],           // never attach to a rejected attempt
            vec![(3, fee), (3, fee)], // no duplicates or extra sidecars
            vec![(
                3,
                ObservedFrameFee {
                    payer: Address::ZERO,
                    ..fee
                },
            )],
            vec![(
                3,
                ObservedFrameFee {
                    base: U256::MAX,
                    ..fee
                },
            )],
            vec![(
                3,
                ObservedFrameFee {
                    refund: U256::ZERO,
                    ..fee
                },
            )],
        ] {
            assert!(
                block
                    .attach_observed_frame_receipts(receipts.clone(), bad)
                    .is_err()
            );
            assert!(block.frame_receipts.is_empty());
            assert!(block.frame_fee_payments.is_empty());
        }
        assert!(
            block
                .attach_observed_frame_receipts(vec![], vec![(3, fee)])
                .is_err()
        );

        let mut earlier = raw;
        earlier[2] = 40;
        assert!(
            block
                .attach_observed_frame_receipts(
                    vec![(1, earlier.to_vec()), (3, raw.to_vec())],
                    vec![(3, fee), (1, fee)],
                )
                .is_err()
        );

        block
            .attach_observed_frame_receipts(receipts, vec![(3, fee)])
            .unwrap();
        assert_eq!(block.frame_fee_payments.get(&1), Some(&fee));
        assert_eq!(
            block.frame_receipts.keys().copied().collect::<Vec<_>>(),
            [1]
        );
        // A malformed replacement batch must not partly mutate either map.
        assert!(
            block
                .attach_observed_frame_receipts(vec![(3, raw.to_vec())], vec![])
                .is_err()
        );
        assert_eq!(block.frame_fee_payments.get(&1), Some(&fee));
        assert_eq!(
            block.frame_receipts.keys().copied().collect::<Vec<_>>(),
            [1]
        );
        assert!(
            block
                .validate_frame_fee_transactions(&[tx.clone(), system.clone()])
                .is_err()
        );
        block
            .validate_frame_fee_transactions(&[system, tx.clone()])
            .unwrap();
        block.frame_fee_payments.get_mut(&1).unwrap().tx_hash = B256::ZERO;
        let wrong_hash = block.validate_frame_fee_transactions(&[tx.clone(), tx]);
        assert!(wrong_hash.is_err());

        use alloy::eips::Encodable2718;
        assert_eq!(block.frame_receipts[&1].encoded_2718(), raw);
    }

    #[test]
    fn bytes_pubdata_reports_its_length() {
        let output = block_output(BlockPubdata::Bytes(vec![1, 2, 3]));
        assert_eq!(output.pubdata_used(), 3);
        assert_eq!(output.pubdata_bytes(), Some(&[1, 2, 3][..]));
    }

    #[test]
    fn length_only_pubdata_reports_usage_without_bytes() {
        let output = block_output(BlockPubdata::Length(7));
        assert_eq!(output.pubdata_used(), 7);
        assert_eq!(output.pubdata_bytes(), None);
    }

    #[test]
    #[should_panic(expected = "must emit length-only pubdata")]
    fn execution_v7_rejects_full_pubdata_bytes() {
        let output = block_output(BlockPubdata::Bytes(vec![0]));
        output.assert_pubdata_form_for_execution(ExecutionVersion::V7);
    }
}
