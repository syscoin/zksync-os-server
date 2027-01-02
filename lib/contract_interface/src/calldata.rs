use crate::models::{CommitBatchInfo, DACommitmentScheme, StoredBatchInfo};
use crate::{IExecutor, IExecutorV29, IExecutorV30, IExecutorV33, IMultisigCommitter};
use alloy::primitives::Address;
use alloy::sol_types::{SolCall, SolValue};

const V29_ENCODING_VERSION: u8 = 2;
const V30_ENCODING_VERSION: u8 = 3;
const V31_ENCODING_VERSION: u8 = 4;
pub const V33_ENCODING_VERSION: u8 = 5;

// SYSCOIN: in Priority Mode the commit, proof and execution share one L1 transaction.
alloy::sol! {
    function settleBatchesSharedBridge(
        address chainAddress,
        uint256 processFrom,
        uint256 processTo,
        bytes commitData,
        bytes proveData,
        bytes executeData
    );
}

pub struct CommitCalldata {
    pub encoding_version: u8,
    pub chain_address: Address,
    pub process_from: u64,
    pub process_to: u64,
    pub stored_batch_info: StoredBatchInfo,
    pub commit_batch_info: CommitBatchInfo,
}

impl CommitCalldata {
    pub fn decode(data: &[u8]) -> anyhow::Result<Self> {
        // Check if data is long enough to contain a selector
        if data.len() < 4 {
            anyhow::bail!("data too short to contain function selector");
        }

        // Extract the 4-byte function selector
        let selector = &data[0..4];

        let (chain_address, process_from, process_to, commit_data) =
            if selector == IExecutor::commitBatchesSharedBridgeCall::SELECTOR {
                let commit_call =
                    <IExecutor::commitBatchesSharedBridgeCall as SolCall>::abi_decode(data)?;
                (
                    commit_call._chainAddress,
                    commit_call._processFrom,
                    commit_call._processTo,
                    commit_call._commitData,
                )
            } else if selector == IMultisigCommitter::commitBatchesMultisigCall::SELECTOR {
                let commit_call =
                    <IMultisigCommitter::commitBatchesMultisigCall as SolCall>::abi_decode(data)?;
                (
                    commit_call.chainAddress,
                    commit_call._processBatchFrom,
                    commit_call._processBatchTo,
                    commit_call._batchData,
                )
            } else if selector == settleBatchesSharedBridgeCall::SELECTOR {
                let settlement = settleBatchesSharedBridgeCall::abi_decode(data)?;
                (
                    settlement.chainAddress,
                    settlement.processFrom,
                    settlement.processTo,
                    settlement.commitData,
                )
            } else {
                anyhow::bail!(
                    "unknown function selector: 0x{}",
                    alloy::hex::encode(selector)
                );
            };

        let Some((&version, payload)) = commit_data.split_first() else {
            anyhow::bail!("missing commit encoding version");
        };
        let (stored_batch_info, commit_batch_info) = match version {
            V30_ENCODING_VERSION => {
                let (stored_batch_info, mut commit_batch_infos) =
                    <(
                        IExecutor::StoredBatchInfo,
                        Vec<IExecutorV30::CommitBatchInfoZKsyncOS>,
                    )>::abi_decode_params(payload)?;
                if commit_batch_infos.len() != 1 {
                    anyhow::bail!(
                        "unexpected number of committed batch infos: {}",
                        commit_batch_infos.len()
                    );
                }
                (
                    StoredBatchInfo::from(stored_batch_info),
                    CommitBatchInfo::from(commit_batch_infos.remove(0)),
                )
            }
            V31_ENCODING_VERSION => {
                let (stored_batch_info, mut commit_batch_infos) =
                    <(
                        IExecutor::StoredBatchInfo,
                        Vec<IExecutor::CommitBatchInfoZKsyncOS>,
                    )>::abi_decode_params(payload)?;
                if commit_batch_infos.len() != 1 {
                    anyhow::bail!(
                        "unexpected number of committed batch infos: {}",
                        commit_batch_infos.len()
                    );
                }
                (
                    StoredBatchInfo::from(stored_batch_info),
                    CommitBatchInfo::from(commit_batch_infos.remove(0)),
                )
            }
            V33_ENCODING_VERSION => {
                let (previous, mut batches) =
                    <(
                        IExecutor::StoredBatchInfo,
                        Vec<IExecutorV33::CommitBatchInfoZKsyncOS>,
                    )>::abi_decode_params_validate(payload)?;
                anyhow::ensure!(
                    batches.len() == 1,
                    "unexpected number of committed batch infos: {}",
                    batches.len()
                );
                let previous = StoredBatchInfo::try_from_v33(previous)?;
                let current = CommitBatchInfo::try_from(batches.remove(0))?;
                anyhow::ensure!(
                    previous.batch_number.checked_add(1) == Some(current.batch_number),
                    "v33 parent batch number does not precede committed batch"
                );
                (previous, current)
            }
            _ => anyhow::bail!("unexpected encoding version: {version}"),
        };
        anyhow::ensure!(
            version == V33_ENCODING_VERSION
                || commit_batch_info.l2_da_commitment_scheme != DACommitmentScheme::SyscoinPoDA,
            "Syscoin PoDA requires v33 config-bound commit encoding"
        );
        // SYSCOIN: this reader only supports a single batch, even for atomic settlement.
        let process_from = u64::try_from(process_from)?;
        let process_to = u64::try_from(process_to)?;
        anyhow::ensure!(
            process_from == commit_batch_info.batch_number && process_to == process_from,
            "commit range {process_from}..={process_to} does not match single batch {}",
            commit_batch_info.batch_number
        );
        Ok(Self {
            encoding_version: version,
            chain_address,
            process_from,
            process_to,
            stored_batch_info,
            commit_batch_info,
        })
    }
}

/// This function encodes only the last argument for commitBatchesSharedBridgeCall!
/// Implemented outside of struct to allow only passing necessary arguments
pub fn encode_commit_batch_data(
    prev_batch_info: &StoredBatchInfo,
    commit_info: CommitBatchInfo,
    protocol_version_minor: u64,
) -> Vec<u8> {
    assert!(
        commit_info.l2_da_commitment_scheme != DACommitmentScheme::SyscoinPoDA
            || protocol_version_minor == 33,
        "Syscoin PoDA requires protocol 0.33"
    );
    let stored_batch_info = IExecutor::StoredBatchInfo::from(prev_batch_info);
    match protocol_version_minor {
        29 => {
            let commit_batch_info = IExecutorV29::CommitBatchInfoZKsyncOS::from(commit_info);
            tracing::debug!(
                last_batch_hash = ?prev_batch_info.hash(),
                last_batch_number = ?prev_batch_info.batch_number,
                new_batch_number = ?commit_batch_info.batchNumber,
                "preparing commit calldata"
            );
            let encoded_data = (stored_batch_info, vec![commit_batch_info]).abi_encode_params();

            // Prefixed by current encoding version as expected by protocol
            [[V29_ENCODING_VERSION].to_vec(), encoded_data].concat()
        }
        30 => {
            let commit_batch_info =
                IExecutorV30::CommitBatchInfoZKsyncOS::from(commit_info.clone());
            tracing::debug!(
                last_batch_hash = ?prev_batch_info.hash(),
                last_batch_number = ?prev_batch_info.batch_number,
                new_batch_number = ?commit_batch_info.batchNumber,
                "preparing commit calldata"
            );
            let encoded_data = (stored_batch_info, vec![commit_batch_info]).abi_encode_params();

            // Prefixed by current encoding version as expected by protocol
            [[V30_ENCODING_VERSION].to_vec(), encoded_data].concat()
        }
        31 | 32 => {
            let commit_batch_info = IExecutor::CommitBatchInfoZKsyncOS::from(commit_info);
            tracing::debug!(
                last_batch_hash = ?prev_batch_info.hash(),
                last_batch_number = ?prev_batch_info.batch_number,
                new_batch_number = ?commit_batch_info.batchNumber,
                "preparing commit calldata"
            );
            let encoded_data = (stored_batch_info, vec![commit_batch_info]).abi_encode_params();

            // Prefixed by current encoding version as expected by protocol
            [[V31_ENCODING_VERSION].to_vec(), encoded_data].concat()
        }
        33 => {
            let commit_batch_info = IExecutorV33::CommitBatchInfoZKsyncOS::from(commit_info);
            let encoded_data = (stored_batch_info, vec![commit_batch_info]).abi_encode_params();
            [[V33_ENCODING_VERSION].to_vec(), encoded_data].concat()
        }
        _ => panic!("Unsupported protocol version: {protocol_version_minor}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{L2DACommitmentScheme, models::v33_chain_config_hash};
    use alloy::primitives::{B256, Bytes, U256, b256, keccak256};

    fn batches() -> (StoredBatchInfo, CommitBatchInfo) {
        (
            StoredBatchInfo {
                batch_number: 6,
                state_commitment: B256::repeat_byte(1),
                number_of_layer1_txs: 2,
                priority_operations_hash: B256::repeat_byte(2),
                dependency_roots_rolling_hash: B256::repeat_byte(3),
                l2_to_l1_logs_root_hash: B256::repeat_byte(4),
                commitment: B256::repeat_byte(5),
                last_block_timestamp: Some(0),
            },
            CommitBatchInfo {
                batch_number: 7,
                new_state_commitment: B256::repeat_byte(0x11),
                number_of_layer1_txs: 3,
                number_of_layer2_txs: 4,
                priority_operations_hash: B256::repeat_byte(0x22),
                dependency_roots_rolling_hash: B256::repeat_byte(0x33),
                l2_to_l1_logs_root_hash: B256::repeat_byte(0x44),
                l2_da_commitment_scheme: DACommitmentScheme::SyscoinPoDA,
                da_commitment: B256::repeat_byte(0x55),
                first_block_timestamp: 1234,
                first_block_number: Some(101),
                last_block_timestamp: 1235,
                last_block_number: Some(102),
                chain_id: 5757,
                operator_da_input: vec![0x66; 32],
                sl_chain_id: 57,
            },
        )
    }

    fn decode(data: Vec<u8>) -> anyhow::Result<CommitCalldata> {
        let n = U256::from(7);
        let call =
            IExecutor::commitBatchesSharedBridgeCall::new((Address::ZERO, n, n, data.into()));
        CommitCalldata::decode(&call.abi_encode())
    }

    #[test]
    fn v33_commit_matches_solidity_encoding_in_all_three_entry_points() {
        let (previous, current) = batches();
        let data = encode_commit_batch_data(&previous, current.clone(), 33);
        // Independent cast abi-encode of the two Era tuples, including the dynamic operator bytes.
        assert_eq!(
            v33_chain_config_hash(current.chain_id),
            b256!("d0a5b681cb27dd05925457a2ff502ca8d394759a6c5efb38655077a4adfbf54a")
        );
        assert_eq!(
            keccak256(&data),
            b256!("aa0bf24e120b814a1ae01391ba341f543b89b779a377f6b0945e60c36622dee3")
        );
        let n = U256::from(current.batch_number);
        let multisig = IMultisigCommitter::commitBatchesMultisigCall::new((
            Address::ZERO,
            n,
            n,
            data.clone().into(),
            vec![],
            vec![],
        ));
        let priority = settleBatchesSharedBridgeCall::new((
            Address::ZERO,
            n,
            n,
            data.clone().into(),
            Bytes::new(),
            Bytes::new(),
        ));
        for decoded in [
            decode(data).unwrap(),
            CommitCalldata::decode(&multisig.abi_encode()).unwrap(),
            CommitCalldata::decode(&priority.abi_encode()).unwrap(),
        ] {
            assert_eq!(decoded.encoding_version, 5);
            assert_eq!(decoded.stored_batch_info, previous);
            assert_eq!(decoded.commit_batch_info, current);
        }
    }

    #[test]
    fn v33_config_binding_is_independent_of_da_scheme() {
        let (previous, mut current) = batches();
        current.l2_da_commitment_scheme = DACommitmentScheme::BlobsZKsyncOS;
        current.operator_da_input = vec![0; 64];
        let data = encode_commit_batch_data(&previous, current.clone(), 33);
        let decoded = decode(data).unwrap();
        assert_eq!(decoded.encoding_version, V33_ENCODING_VERSION);
        assert_eq!(decoded.commit_batch_info, current);
    }

    #[test]
    fn v33_rejects_wrong_config_and_unrepresentable_signed_fields() {
        let (previous, current) = batches();
        let previous = IExecutor::StoredBatchInfo::from(&previous);
        let current = IExecutorV33::CommitBatchInfoZKsyncOS::from(current);
        let rejected = |parent, batch| {
            let payload = (parent, vec![batch]).abi_encode_params();
            assert!(decode([vec![V33_ENCODING_VERSION], payload].concat()).is_err());
        };
        let batch_changes: &[fn(&mut IExecutorV33::CommitBatchInfoZKsyncOS)] = &[
            |b| b.chainConfigHash = B256::ZERO,
            |b| b.chainId += U256::ONE,
            |b| b.chainId = U256::MAX,
            |b| b.slChainId = U256::MAX,
            |b| b.numberOfLayer1Txs = U256::MAX,
            |b| b.numberOfLayer2Txs = U256::MAX,
            |b| b.daCommitmentScheme = L2DACommitmentScheme::NONE,
        ];
        for change in batch_changes {
            let mut batch = current.clone();
            change(&mut batch);
            rejected(previous.clone(), batch);
        }
        let parent_changes: &[fn(&mut IExecutor::StoredBatchInfo)] = &[
            |b| b.batchNumber += 1,
            |b| b.timestamp = U256::ONE,
            |b| b.indexRepeatedStorageChanges = 1,
            |b| b.numberOfLayer1Txs = U256::MAX,
        ];
        for change in parent_changes {
            let mut parent = previous.clone();
            change(&mut parent);
            rejected(parent, current.clone());
        }
    }

    #[test]
    fn poda_never_accepts_a_legacy_commit_tuple() {
        let (previous, current) = batches();
        let legacy = (
            IExecutor::StoredBatchInfo::from(&previous),
            vec![IExecutor::CommitBatchInfoZKsyncOS::from(current)],
        )
            .abi_encode_params();
        for version in [V31_ENCODING_VERSION, V33_ENCODING_VERSION] {
            assert!(decode([vec![version], legacy.clone()].concat()).is_err());
        }
    }
}
