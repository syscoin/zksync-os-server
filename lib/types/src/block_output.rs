use alloy::consensus::{Header, Sealed};
use alloy::primitives::B256;
use zksync_os_interface::error::InvalidTransaction;
use zksync_os_interface::types::{AccountDiff, StorageWrite, TxOutput};

use crate::{ExecutionVersion, ZkReceiptEnvelope};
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
        if raw.is_empty() {
            return Ok(());
        }
        let mut receipts = BTreeMap::new();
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
                receipts.insert(included, receipt);
            }
            included += 1;
        }
        if raw.next().is_some() {
            return Err(alloy::rlp::Error::Custom(
                "invalid frame receipt attempt index",
            ));
        }
        self.frame_receipts = receipts;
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
    use super::{BlockOutput, BlockPubdata};
    use crate::ExecutionVersion;
    use alloy::consensus::{Header, Sealable};
    use zksync_os_interface::error::InvalidTransaction;
    use zksync_os_interface::types::{ExecutionResult, TxOutput};

    fn block_output(pubdata: BlockPubdata) -> BlockOutput {
        BlockOutput {
            header: Header::default().seal_slow(),
            tx_results: vec![],
            frame_receipts: Default::default(),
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
