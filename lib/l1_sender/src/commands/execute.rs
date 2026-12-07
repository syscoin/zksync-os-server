use crate::commands::SendToL1;
use alloy::primitives::{Address, B256, Bytes, U256};
use alloy::sol_types::{SolCall, SolValue};
use std::fmt::Display;
use zksync_os_batch_types::batcher_model::{FriProof, SignedBatchEnvelope};
use zksync_os_batcher_metrics::BatchExecutionStage;
use zksync_os_contract_interface::models::PriorityOpsBatchInfo;
use zksync_os_contract_interface::{IExecutor, InteropRoot, InteropRootLegacy};

#[derive(Debug)]
pub struct ExecuteCommand {
    batches: Vec<SignedBatchEnvelope<FriProof>>,
    priority_ops: Vec<PriorityOpsBatchInfo>,
    interop_roots: Vec<Vec<InteropRoot>>,
}

impl ExecuteCommand {
    pub fn new(
        batches: Vec<SignedBatchEnvelope<FriProof>>,
        priority_ops: Vec<PriorityOpsBatchInfo>,
        interop_roots: Vec<Vec<InteropRoot>>,
    ) -> Self {
        assert_eq!(batches.len(), priority_ops.len());
        Self {
            batches,
            priority_ops,
            interop_roots,
        }
    }
}

impl SendToL1 for ExecuteCommand {
    const COMPONENT_ID: zksync_os_pipeline::ComponentId =
        zksync_os_pipeline::ComponentId::L1SenderExecute;
    const SENT_STAGE: BatchExecutionStage = BatchExecutionStage::ExecuteL1TxSent;
    const MINED_STAGE: BatchExecutionStage = BatchExecutionStage::ExecuteL1TxMined;

    const PASSTHROUGH_STAGE: BatchExecutionStage = BatchExecutionStage::ExecuteL1Passthrough;

    fn solidity_call(&self, operator: &Address) -> Bytes {
        IExecutor::executeBatchesSharedBridgeCall::new((
            self.batches.first().unwrap().batch.chain_address,
            U256::from(self.batches.first().unwrap().batch_number()),
            U256::from(self.batches.last().unwrap().batch_number()),
            self.to_calldata_suffix(operator).into(),
        ))
        .abi_encode()
        .into()
    }
}

impl AsRef<[SignedBatchEnvelope<FriProof>]> for ExecuteCommand {
    fn as_ref(&self) -> &[SignedBatchEnvelope<FriProof>] {
        self.batches.as_slice()
    }
}

impl AsMut<[SignedBatchEnvelope<FriProof>]> for ExecuteCommand {
    fn as_mut(&mut self) -> &mut [SignedBatchEnvelope<FriProof>] {
        self.batches.as_mut_slice()
    }
}

impl From<ExecuteCommand> for Vec<SignedBatchEnvelope<FriProof>> {
    fn from(value: ExecuteCommand) -> Self {
        value.batches
    }
}

impl Display for ExecuteCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "execute batches {}-{}",
            self.batches.first().unwrap().batch_number(),
            self.batches.last().unwrap().batch_number()
        )?;
        Ok(())
    }
}

impl ExecuteCommand {
    fn to_calldata_suffix(&self, operator: &Address) -> Vec<u8> {
        let stored_batch_infos = self
            .batches
            .iter()
            .map(|batch| batch.batch.batch_info.clone().into_stored())
            .map(|batch| IExecutor::StoredBatchInfo::from(&batch))
            .collect::<Vec<_>>();
        let priority_ops = self
            .priority_ops
            .iter()
            .cloned()
            .map(IExecutor::PriorityOpsBatchInfo::from)
            .collect::<Vec<_>>();
        let protocol_version_minor = self
            .batches
            .first()
            .unwrap()
            .batch
            .batch_info
            .protocol_version
            .minor;
        encode_execute_data(
            protocol_version_minor,
            stored_batch_infos,
            priority_ops,
            &self.interop_roots,
            operator,
        )
    }
}

fn encode_execute_data(
    protocol_version_minor: u64,
    stored_batch_infos: Vec<IExecutor::StoredBatchInfo>,
    priority_ops: Vec<IExecutor::PriorityOpsBatchInfo>,
    interop_roots: &[Vec<InteropRoot>],
    operator: &Address,
) -> Vec<u8> {
    // The pre-v33 wires carry the timestamp-free legacy interop root shape.
    let legacy_interop_roots = || {
        interop_roots
            .iter()
            .map(|roots| {
                roots
                    .iter()
                    .map(InteropRootLegacy::from)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let (encoding_version, encoded_data): (u8, Vec<u8>) = match protocol_version_minor {
        29 | 30 => (
            1,
            (stored_batch_infos, priority_ops, legacy_interop_roots()).abi_encode_params(),
        ),
        31 | 32 => {
            // Batch logs / messages / multichain roots are only relayed when executing on a
            // Gateway; when settling on L1 they are always empty.
            let logs: Vec<Vec<IExecutor::L2Log>> = Vec::new();
            let messages: Vec<Vec<Vec<u8>>> = Vec::new();
            let multichain_roots: Vec<B256> = Vec::new();
            (
                1,
                (
                    stored_batch_infos,
                    priority_ops,
                    legacy_interop_roots(),
                    logs,
                    messages,
                    multichain_roots,
                    operator,
                )
                    .abi_encode_params(),
            )
        }
        // v33 reads `abi.decode(data, (DecodedExecuteData))`; the struct wire carries its
        // own encoding version byte (`BatchDecoder.SUPPORTED_ENCODING_VERSION_EXECUTE`).
        33 => {
            let decoded = IExecutor::DecodedExecuteData {
                batchesData: stored_batch_infos,
                priorityOpsData: priority_ops,
                dependencyRoots: interop_roots.to_vec(),
            };
            (2, (decoded,).abi_encode_params())
        }
        _ => panic!("Unsupported protocol version: {}", protocol_version_minor),
    };

    // Prefixed by the encoding version expected by the protocol for this wire format.
    [vec![encoding_version], encoded_data].concat().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{b256, keccak256};

    #[test]
    fn direct_execute_matches_solidity_and_preserves_v32() {
        let batch = IExecutor::StoredBatchInfo {
            batchNumber: 7,
            batchHash: B256::ZERO,
            indexRepeatedStorageChanges: 0,
            numberOfLayer1Txs: U256::ZERO,
            priorityOperationsHash: B256::ZERO,
            dependencyRootsRollingHash: B256::ZERO,
            l2LogsTreeRoot: B256::ZERO,
            timestamp: U256::ZERO,
            commitment: B256::ZERO,
        };
        let root = InteropRoot {
            chainId: U256::from(57),
            blockOrBatchNumber: U256::from(90),
            timestamp: U256::from(1234),
            sides: vec![B256::repeat_byte(3)],
        };
        // Golden digests use the v32 flat tuple and v33 BatchDecoder.DecodedExecuteData ABIs.
        let cases = [
            (
                32,
                1,
                b256!("7fe8319487ede8646e605c7fe72851a01d47b0c1093a790278787ac7e570eb56"),
            ),
            (
                33,
                2,
                b256!("8169859afa251a2a1989aef25500c7703138cd68baa3eab343d17c5c039bc11d"),
            ),
        ];
        for (minor, version_byte, expected) in cases {
            let encoded = encode_execute_data(
                minor,
                vec![batch.clone()],
                vec![IExecutor::PriorityOpsBatchInfo {
                    leftPath: vec![],
                    rightPath: vec![],
                    itemHashes: vec![],
                }],
                &[vec![root.clone()]],
                &Address::ZERO,
            );
            assert_eq!(encoded[0], version_byte);
            assert_eq!(keccak256(&encoded[1..]), expected);
        }
    }
}
