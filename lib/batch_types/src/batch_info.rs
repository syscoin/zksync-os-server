use crate::SyscoinPodaBlobs;
use alloy::consensus::{BlobTransactionSidecar, SidecarBuilder, SimpleCoder};
use alloy::primitives::{B256, BlockNumber, U256, keccak256};
use alloy::sol_types::SolValue;
use blake2::{Blake2s256, Digest};
use serde::{Deserialize, Serialize};
use std::ops;
use std::ops::{Deref, DerefMut};
use zksync_os_contract_interface::models::{
    CommitBatchInfo, DACommitmentScheme, StoredBatchInfo, v33_chain_config_hash,
};
use zksync_os_merkle_tree_api::TreeBatchOutput;
use zksync_os_mini_merkle_tree::MiniMerkleTree;
use zksync_os_types::{
    BlockOutput, L2_TO_L1_TREE_SIZE, L2ToL1Log, ProtocolSemanticVersion, PubdataMode, ZkEnvelope,
    ZkTransaction,
};

const PUBDATA_SOURCE_CALLDATA: u8 = 0;

/// Information about a batch produced by the batcher and driven through the pipeline before it is
/// committed on-chain.
/// Contains enough data to restore `StoredBatchInfo` that got applied on-chain.
/// Contains enough data to construct public input hash (the batch commitment).
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct PendingBatchInfo {
    #[serde(flatten)]
    pub commit_info: CommitBatchInfo,
    /// L1 protocol upgrade transaction that was finalized in this batch. Missing for the vast
    /// majority of batches.
    pub upgrade_tx_hash: Option<B256>,
    pub protocol_version: ProtocolSemanticVersion,
}

/// Batch-level commit values produced canonically by the native batch run: from protocol v32.0
/// the batch program itself computes pubdata, DA/state commitments and L1/L2 tx counters, so
/// [`PendingBatchInfo::build_from_canonical_output`] consumes this instead of the server
/// re-accumulating per-block outputs ([`PendingBatchInfo::build`]).
#[derive(Debug, Clone)]
pub struct CanonicalBatchCommitData {
    pub first_block_number: u64,
    pub last_block_number: u64,
    pub first_block_timestamp: u64,
    pub last_block_timestamp: u64,
    pub new_state_commitment: B256,
    pub da_commitment: B256,
    pub number_of_layer1_txs: u64,
    pub number_of_layer2_txs: u64,
    pub priority_operations_hash: B256,
    pub dependency_roots_rolling_hash: B256,
    pub l2_to_l1_logs_root_hash: B256,
    pub upgrade_tx_hash: Option<B256>,
    pub chain_id: u64,
    pub sl_chain_id: u64,
    pub pubdata: Vec<u8>,
}

impl PendingBatchInfo {
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        blocks: Vec<(&BlockOutput, &[ZkTransaction], &TreeBatchOutput)>,
        chain_id: u64,
        batch_number: u64,
        pubdata_mode: PubdataMode,
        sl_chain_id: u64,
        multichain_root: B256,
        protocol_version: &ProtocolSemanticVersion,
        last_256_block_hashes: &[U256; 256],
    ) -> (Self, Option<BlobTransactionSidecar>) {
        let mut priority_operations_hash = keccak256([]);
        let mut number_of_layer1_txs = 0;
        let mut number_of_layer2_txs = 0;
        let mut total_pubdata = vec![];
        let mut encoded_l2_l1_logs = vec![];

        let (first_block_output, _, _) = *blocks.first().unwrap();
        let (last_block_output, _, last_block_tree) = *blocks.last().unwrap();

        let mut upgrade_tx_hash = None;

        let mut dependency_roots_rolling_hash = B256::ZERO;

        for (block_output, transactions, _) in blocks {
            total_pubdata.extend_from_slice(block_output.expect_pubdata_bytes());

            for tx in transactions {
                match tx.envelope() {
                    ZkEnvelope::System(envelope) => {
                        number_of_layer2_txs += 1;

                        if let Some(roots) = envelope.interop_roots() {
                            for root in roots {
                                dependency_roots_rolling_hash = keccak256(
                                    (
                                        dependency_roots_rolling_hash,
                                        root.chainId,
                                        root.blockOrBatchNumber,
                                        root.sides,
                                    )
                                        .abi_encode_packed(),
                                );
                            }
                        }
                    }
                    ZkEnvelope::L2(_) => {
                        number_of_layer2_txs += 1;
                    }
                    ZkEnvelope::L1(l1_tx) => {
                        let onchain_data_hash = l1_tx.hash();
                        priority_operations_hash =
                            keccak256([priority_operations_hash.0, onchain_data_hash.0].concat());
                        number_of_layer1_txs += 1;
                    }
                    ZkEnvelope::Upgrade(_) => {
                        assert!(
                            upgrade_tx_hash.is_none(),
                            "more than one upgrade tx in a batch: first {upgrade_tx_hash:?}, second {}",
                            tx.hash()
                        );
                        upgrade_tx_hash = Some(*tx.hash());
                    }
                }
            }

            for tx_output in block_output.tx_results.clone().into_iter().flatten() {
                encoded_l2_l1_logs.extend(tx_output.l2_to_l1_logs.into_iter().map(
                    |log_with_preimage| {
                        let log = L2ToL1Log {
                            l2_shard_id: log_with_preimage.log.l2_shard_id,
                            is_service: log_with_preimage.log.is_service,
                            tx_number_in_block: log_with_preimage.log.tx_number_in_block,
                            sender: log_with_preimage.log.sender,
                            key: log_with_preimage.log.key,
                            value: log_with_preimage.log.value,
                        };
                        log.encode()
                    },
                ));
            }
        }

        let last_256_block_hashes_blake = {
            let mut blocks_hasher = Blake2s256::new();
            for block_hash in &last_256_block_hashes[1..] {
                blocks_hasher.update(block_hash.to_be_bytes::<32>());
            }
            blocks_hasher.update(last_block_output.header.hash());

            blocks_hasher.finalize()
        };

        /* ---------- operator DA input ---------- */
        let da_fields = calculate_da_fields(&total_pubdata, pubdata_mode);

        /* ---------- new state commitment ---------- */
        // FIXME: extract to a type common batch types?
        let mut hasher = Blake2s256::new();
        hasher.update(last_block_tree.root_hash.as_slice());
        hasher.update(last_block_tree.leaf_count.to_be_bytes());
        hasher.update(last_block_output.header.number.to_be_bytes());
        hasher.update(last_256_block_hashes_blake);
        hasher.update(last_block_output.header.timestamp.to_be_bytes());
        let new_state_commitment = B256::from_slice(&hasher.finalize());

        /* ---------- root hash of l2->l1 logs ---------- */
        let l2_l1_local_root = MiniMerkleTree::new(
            encoded_l2_l1_logs.clone().into_iter(),
            Some(L2_TO_L1_TREE_SIZE),
        )
        .merkle_root();

        let l2_to_l1_logs_root_hash = if protocol_version.is_post_v31() {
            // The result should be Keccak(l2_l1_local_root, multichain_root).
            keccak256([l2_l1_local_root.0, multichain_root.0].concat())
        } else {
            // For older protocol versions, multichain root should be set to zero.
            keccak256([l2_l1_local_root.0, [0u8; 32]].concat())
        };

        let commit_info = CommitBatchInfo {
            batch_number,
            new_state_commitment,
            number_of_layer1_txs,
            number_of_layer2_txs,
            priority_operations_hash,
            dependency_roots_rolling_hash,
            l2_to_l1_logs_root_hash,
            l2_da_commitment_scheme: pubdata_mode.da_commitment_scheme(),
            da_commitment: da_fields.da_commitment,
            first_block_timestamp: first_block_output.header.timestamp,
            first_block_number: Some(first_block_output.header.number),
            last_block_timestamp: last_block_output.header.timestamp,
            last_block_number: Some(last_block_output.header.number),
            chain_id,
            operator_da_input: da_fields.operator_da_input,
            sl_chain_id,
        };
        (
            Self {
                commit_info,
                protocol_version: protocol_version.clone(),
                upgrade_tx_hash,
            },
            da_fields.blob_sidecar,
        )
    }

    pub fn build_from_canonical_output(
        batch_number: u64,
        pubdata_mode: PubdataMode,
        protocol_version: &ProtocolSemanticVersion,
        batch: CanonicalBatchCommitData,
    ) -> anyhow::Result<(Self, Option<BlobTransactionSidecar>)> {
        let da_fields = calculate_da_fields(&batch.pubdata, pubdata_mode);
        let info = Self::from_checked_da_fields(
            batch_number,
            protocol_version,
            batch,
            pubdata_mode.da_commitment_scheme(),
            da_fields.da_commitment,
            da_fields.operator_da_input,
        )?;
        Ok((info, da_fields.blob_sidecar))
    }

    /// Builds the direct NEVM commit and retains the exact Core PoDA chunks for publication.
    /// The caller must supply the canonical output of the v0.5 full-pubdata batch program.
    pub fn build_from_syscoin_poda_output(
        batch_number: u64,
        protocol_version: &ProtocolSemanticVersion,
        mut batch: CanonicalBatchCommitData,
    ) -> anyhow::Result<(Self, SyscoinPodaBlobs)> {
        anyhow::ensure!(
            protocol_version.major == 0 && protocol_version.minor == 33,
            "Syscoin PoDA requires protocol 0.33"
        );
        let blobs = SyscoinPodaBlobs::from_pubdata(std::mem::take(&mut batch.pubdata))?;
        let operator_da_input = blobs.operator_da_input();
        let info = Self::from_checked_da_fields(
            batch_number,
            protocol_version,
            batch,
            DACommitmentScheme::SyscoinPoDA,
            keccak256(&operator_da_input),
            operator_da_input,
        )?;
        Ok((info, blobs))
    }

    fn from_checked_da_fields(
        batch_number: u64,
        protocol_version: &ProtocolSemanticVersion,
        batch: CanonicalBatchCommitData,
        scheme: DACommitmentScheme,
        da_commitment: B256,
        operator_da_input: Vec<u8>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            da_commitment == batch.da_commitment,
            "canonical batch DA commitment mismatch: expected {}, got {}",
            batch.da_commitment,
            da_commitment,
        );

        let commit_info = CommitBatchInfo {
            batch_number,
            new_state_commitment: batch.new_state_commitment,
            number_of_layer1_txs: batch.number_of_layer1_txs,
            number_of_layer2_txs: batch.number_of_layer2_txs,
            priority_operations_hash: batch.priority_operations_hash,
            dependency_roots_rolling_hash: batch.dependency_roots_rolling_hash,
            l2_to_l1_logs_root_hash: batch.l2_to_l1_logs_root_hash,
            l2_da_commitment_scheme: scheme,
            da_commitment,
            first_block_timestamp: batch.first_block_timestamp,
            first_block_number: Some(batch.first_block_number),
            last_block_timestamp: batch.last_block_timestamp,
            last_block_number: Some(batch.last_block_number),
            chain_id: batch.chain_id,
            operator_da_input,
            sl_chain_id: batch.sl_chain_id,
        };

        Ok(Self {
            commit_info,
            upgrade_tx_hash: batch.upgrade_tx_hash,
            protocol_version: protocol_version.clone(),
        })
    }

    /// The full register digest checked by the post-v31 guest and the Era executor.
    pub fn guest_public_input(&self, previous_state: B256, chain_config_hash: B256) -> B256 {
        keccak256(
            (
                previous_state,
                self.new_state_commitment,
                chain_config_hash,
                self.v32_batch_output_hash(),
            )
                .abi_encode_params(),
        )
    }

    /// Older contracts store the output hash. V33 binds the full guest statement at commit time.
    fn commitment(&self, previous_state: B256) -> B256 {
        let commit_info = &self.commit_info;
        let upgrade_tx_hash = self.upgrade_tx_hash.unwrap_or(B256::ZERO);
        match self.protocol_version.minor {
            30 => B256::from(keccak256(
                (
                    U256::from(commit_info.chain_id),
                    commit_info.first_block_timestamp,
                    commit_info.last_block_timestamp,
                    U256::from(commit_info.l2_da_commitment_scheme as u8),
                    commit_info.da_commitment,
                    U256::from(commit_info.number_of_layer1_txs),
                    commit_info.priority_operations_hash,
                    commit_info.l2_to_l1_logs_root_hash,
                    upgrade_tx_hash,
                    commit_info.dependency_roots_rolling_hash,
                )
                    .abi_encode_packed(),
            )),
            31 => B256::from(keccak256(
                (
                    U256::from(commit_info.chain_id),
                    commit_info.first_block_timestamp,
                    commit_info.last_block_timestamp,
                    U256::from(commit_info.l2_da_commitment_scheme as u8),
                    commit_info.da_commitment,
                    U256::from(commit_info.number_of_layer1_txs),
                    U256::from(commit_info.number_of_layer2_txs),
                    commit_info.priority_operations_hash,
                    commit_info.l2_to_l1_logs_root_hash,
                    upgrade_tx_hash,
                    commit_info.dependency_roots_rolling_hash,
                    U256::from(commit_info.sl_chain_id),
                )
                    .abi_encode_packed(),
            )),
            // v32 drops the leading chain_id - it is committed through the chain config hash
            // in the outer public input instead (era-contracts#2323 does the same on-chain).
            32 => self.v32_batch_output_hash(),
            33 => {
                self.guest_public_input(previous_state, v33_chain_config_hash(commit_info.chain_id))
            }
            _ => panic!("Unsupported protocol version: {}", self.protocol_version),
        }
    }

    /// The native guest binds the chain ID in the outer configuration hash.
    /// This inner output hash retains the same layout for both native revisions.
    pub fn v32_batch_output_hash(&self) -> B256 {
        let commit_info = &self.commit_info;
        let upgrade_tx_hash = self.upgrade_tx_hash.unwrap_or(B256::ZERO);
        B256::from(keccak256(
            (
                commit_info.first_block_timestamp,
                commit_info.last_block_timestamp,
                U256::from(commit_info.l2_da_commitment_scheme as u8),
                commit_info.da_commitment,
                U256::from(commit_info.number_of_layer1_txs),
                U256::from(commit_info.number_of_layer2_txs),
                commit_info.priority_operations_hash,
                commit_info.l2_to_l1_logs_root_hash,
                upgrade_tx_hash,
                commit_info.dependency_roots_rolling_hash,
                U256::from(commit_info.sl_chain_id),
            )
                .abi_encode_packed(),
        ))
    }

    /// Computes the batch commitment and turns this into its committed form.
    pub fn into_committed(self, previous_state: B256) -> CommittedBatchInfo {
        let commitment = self.commitment(previous_state);
        CommittedBatchInfo {
            commit_info: self.commit_info,
            commitment,
        }
    }

    pub fn into_stored(self, previous_state: B256) -> StoredBatchInfo {
        self.into_committed(previous_state).into_stored()
    }
}

impl Deref for PendingBatchInfo {
    type Target = CommitBatchInfo;

    fn deref(&self) -> &Self::Target {
        &self.commit_info
    }
}

impl DerefMut for PendingBatchInfo {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.commit_info
    }
}

/// Information about a batch that has already been committed on-chain, as discovered from L1.
/// Carries the batch `commitment` directly (e.g. read from the `BlockCommit` event) instead of
/// the data required to recompute it.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct CommittedBatchInfo {
    #[serde(flatten)]
    pub commit_info: CommitBatchInfo,
    pub commitment: B256,
}

impl CommittedBatchInfo {
    pub fn into_stored(self) -> StoredBatchInfo {
        let commit_info = self.commit_info;
        StoredBatchInfo {
            batch_number: commit_info.batch_number,
            state_commitment: commit_info.new_state_commitment,
            number_of_layer1_txs: commit_info.number_of_layer1_txs,
            priority_operations_hash: commit_info.priority_operations_hash,
            dependency_roots_rolling_hash: commit_info.dependency_roots_rolling_hash,
            l2_to_l1_logs_root_hash: commit_info.l2_to_l1_logs_root_hash,
            commitment: self.commitment,
            // unused
            last_block_timestamp: Some(0),
        }
    }
}

struct DAFields {
    pub da_commitment: B256,
    pub operator_da_input: Vec<u8>,
    pub blob_sidecar: Option<BlobTransactionSidecar>,
}

fn calculate_da_fields(pubdata: &[u8], pubdata_mode: PubdataMode) -> DAFields {
    let (da_commitment, operator_da_input, blob_sidecar) = match pubdata_mode {
        PubdataMode::Calldata => {
            let mut operator_da_input = Vec::with_capacity(32 * 3 + 1 + pubdata.len() + 1 + 32);

            // reference for this header is taken from zk_ee: https://github.com/matter-labs/zk_ee/blob/ad-aggregation-program/aggregator/src/aggregation/da_commitment.rs#L27
            // consider reusing that code instead:
            //
            // hasher.update([0u8; 32]); // we don't have to validate state diffs hash
            // hasher.update(Keccak256::digest(&pubdata)); // full pubdata keccak
            // hasher.update([1u8]); // with calldata we should provide 1 blob
            // hasher.update([0u8; 32]); // its hash will be ignored on the settlement layer
            // Ok(hasher.finalize().into())

            operator_da_input.extend(B256::ZERO.as_slice());
            operator_da_input.extend(keccak256(pubdata));
            operator_da_input.push(1);
            operator_da_input.extend(B256::ZERO.as_slice());

            //     bytes32 daCommitment; - we compute hash of the first part of the operator_da_input (see above)
            let da_commitment = keccak256(&operator_da_input);

            operator_da_input.extend([PUBDATA_SOURCE_CALLDATA]);
            operator_da_input.extend(pubdata);
            // blob_commitment should be set to zero in ZK OS
            operator_da_input.extend(B256::ZERO.as_slice());

            if pubdata_mode == PubdataMode::Validium {
                operator_da_input = U256::ZERO.to_be_bytes_vec();
            }

            (da_commitment, operator_da_input, None)
        }
        PubdataMode::Validium => (B256::ZERO, vec![0u8; 32], None),
        PubdataMode::Blobs => {
            // returns error in case of internal error during sidecar calculation
            let blob_sidecar: BlobTransactionSidecar =
                SidecarBuilder::<SimpleCoder>::from_slice(pubdata)
                    .build()
                    .unwrap();
            let versioned_hashes: Vec<u8> = blob_sidecar
                .versioned_hashes()
                .flat_map(|hash| hash.0.to_vec())
                .collect();
            let da_commitment = keccak256(&versioned_hashes);

            // we place zeroes into da input to publish blobs with commit transaction
            let operator_da_input = vec![0u8; versioned_hashes.len()];
            (da_commitment, operator_da_input, Some(blob_sidecar))
        }
    };
    DAFields {
        da_commitment,
        operator_da_input,
        blob_sidecar,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DiscoveredCommittedBatch {
    /// Information about committed batch as was discovered on-chain.
    pub batch_info: StoredBatchInfo,
    /// Range of L2 blocks that belong to this batch.
    pub block_range: ops::RangeInclusive<BlockNumber>,
}

impl DiscoveredCommittedBatch {
    pub fn number(&self) -> u64 {
        self.batch_info.batch_number
    }

    pub fn hash(&self) -> B256 {
        self.batch_info.hash()
    }

    pub fn first_block_number(&self) -> BlockNumber {
        *self.block_range.start()
    }

    pub fn last_block_number(&self) -> BlockNumber {
        *self.block_range.end()
    }

    pub fn block_count(&self) -> u64 {
        self.block_range.end() - self.block_range.start() + 1
    }
}

#[cfg(test)]
mod tests {
    use super::{CanonicalBatchCommitData, PendingBatchInfo, calculate_da_fields};
    use alloy::primitives::B256;
    use zksync_os_types::{ProtocolSemanticVersion, PubdataMode};

    fn canonical_batch_data(pubdata_mode: PubdataMode) -> CanonicalBatchCommitData {
        let pubdata = vec![1, 2, 3, 4, 5, 6];
        let da_fields = calculate_da_fields(&pubdata, pubdata_mode);
        CanonicalBatchCommitData {
            first_block_number: 11,
            last_block_number: 13,
            first_block_timestamp: 100,
            last_block_timestamp: 120,
            new_state_commitment: B256::repeat_byte(0x11),
            da_commitment: da_fields.da_commitment,
            number_of_layer1_txs: 3,
            number_of_layer2_txs: 8,
            priority_operations_hash: B256::repeat_byte(0x22),
            dependency_roots_rolling_hash: B256::repeat_byte(0x33),
            l2_to_l1_logs_root_hash: B256::repeat_byte(0x44),
            upgrade_tx_hash: Some(B256::repeat_byte(0x55)),
            chain_id: 270,
            sl_chain_id: 123,
            pubdata,
        }
    }

    #[test]
    fn builds_commit_info_from_canonical_batch_output() {
        let protocol_version = ProtocolSemanticVersion::new(0, 32, 0);
        let batch = canonical_batch_data(PubdataMode::Calldata);
        let expected_da_fields = calculate_da_fields(&batch.pubdata, PubdataMode::Calldata);

        let (batch_info, blob_sidecar) = PendingBatchInfo::build_from_canonical_output(
            42,
            PubdataMode::Calldata,
            &protocol_version,
            batch,
        )
        .unwrap();

        assert_eq!(batch_info.batch_number, 42);
        assert_eq!(batch_info.new_state_commitment, B256::repeat_byte(0x11));
        assert_eq!(batch_info.number_of_layer1_txs, 3);
        assert_eq!(batch_info.number_of_layer2_txs, 8);
        assert_eq!(batch_info.priority_operations_hash, B256::repeat_byte(0x22));
        assert_eq!(
            batch_info.dependency_roots_rolling_hash,
            B256::repeat_byte(0x33)
        );
        assert_eq!(batch_info.l2_to_l1_logs_root_hash, B256::repeat_byte(0x44));
        assert_eq!(batch_info.upgrade_tx_hash, Some(B256::repeat_byte(0x55)));
        assert_eq!(batch_info.first_block_number, Some(11));
        assert_eq!(batch_info.last_block_number, Some(13));
        assert_eq!(batch_info.first_block_timestamp, 100);
        assert_eq!(batch_info.last_block_timestamp, 120);
        assert_eq!(batch_info.chain_id, 270);
        assert_eq!(batch_info.sl_chain_id, 123);
        assert_eq!(batch_info.da_commitment, expected_da_fields.da_commitment);
        assert_eq!(
            batch_info.operator_da_input,
            expected_da_fields.operator_da_input
        );
        assert!(blob_sidecar.is_none());
    }

    // SYSCOIN: exercise the outer call observed by the watcher, independently of its ABI.
    #[test]
    fn v33_priority_settlement_preserves_the_single_commit() {
        use alloy::primitives::{Address, Bytes, U256, hex};
        use alloy::sol_types::SolValue;
        use zksync_os_contract_interface::calldata::{CommitCalldata, encode_commit_batch_data};

        let v33 = ProtocolSemanticVersion::new(0, 33, 2);
        let previous = PendingBatchInfo::build_from_canonical_output(
            41,
            PubdataMode::Calldata,
            &v33,
            canonical_batch_data(PubdataMode::Calldata),
        )
        .unwrap()
        .0
        .into_stored(B256::ZERO);
        let mut data = canonical_batch_data(PubdataMode::Calldata);
        data.pubdata = hex!("0300deadbeef").to_vec();
        data.da_commitment = alloy::primitives::b256!(
            "3097774689eb3efba66805c9d9e5ae1b21b98d662434c126da0bd2d5d5bf2d4b"
        );
        let (pending, _) =
            PendingBatchInfo::build_from_syscoin_poda_output(42, &v33, data).unwrap();
        let commit = encode_commit_batch_data(&previous, pending.commit_info.clone(), v33.minor);
        let diamond = Address::repeat_byte(0x44);
        let settlement = |from: U256, to: U256, body: &[u8]| {
            // Era PermissionlessValidator.settleBatchesSharedBridge(address,uint256,uint256,bytes,bytes,bytes).
            let args = (
                diamond,
                from,
                to,
                Bytes::copy_from_slice(body),
                Bytes::from(vec![0x51; 33]),
                Bytes::from(vec![0x61; 9]),
            )
                .abi_encode_params();
            [&hex!("08e4d8d3")[..], &args].concat()
        };
        let n = U256::from(42);
        let call = settlement(n, n, &commit);
        let decoded = CommitCalldata::decode(&call).unwrap();
        assert_eq!(decoded.chain_address, diamond);
        assert_eq!((decoded.process_from, decoded.process_to), (42, 42));
        assert_eq!(decoded.stored_batch_info.batch_number, 41);
        assert_eq!(decoded.commit_batch_info, pending.commit_info);
        assert!(CommitCalldata::decode(&settlement(n, n, &[])).is_err());
        assert!(CommitCalldata::decode(&settlement(n, n, &[0xff])).is_err());
        assert!(CommitCalldata::decode(&settlement(n, U256::MAX, &commit)).is_err());
        assert!(CommitCalldata::decode(&settlement(n, n + U256::ONE, &commit)).is_err());
        assert!(
            CommitCalldata::decode(&settlement(n + U256::ONE, n + U256::ONE, &commit)).is_err()
        );
        assert!(CommitCalldata::decode(&call[..64]).is_err());
    }

    #[test]
    fn v33_poda_vector_round_trips_through_nevm_commit_calldata() {
        use alloy::primitives::{Address, U256, b256, hex};
        use alloy::sol_types::SolCall;
        use zksync_os_contract_interface::{
            IExecutor,
            calldata::{CommitCalldata, encode_commit_batch_data},
        };

        // Shared with the OS guest commitment generator and the Era v0.33.2 PoDA validator.
        let mut batch = canonical_batch_data(PubdataMode::Calldata);
        batch.pubdata = hex!("0300deadbeef").to_vec();
        batch.da_commitment =
            b256!("3097774689eb3efba66805c9d9e5ae1b21b98d662434c126da0bd2d5d5bf2d4b");
        let id = b256!("07dcb4c3594527dbfd15fac5f6e1c2d5b1d89a306ba0cd11416692dc2358a200");
        let v33 = ProtocolSemanticVersion::new(0, 33, 2);
        let (pending, publication) =
            PendingBatchInfo::build_from_syscoin_poda_output(42, &v33, batch).unwrap();
        let expected_blob =
            hex!("000000000000000600000000000000000000000000000000000000000000000300deadbeef");
        assert_eq!(
            publication.chunks().collect::<Vec<_>>(),
            [&expected_blob[..]]
        );
        assert_eq!(pending.operator_da_input.as_slice(), id.as_slice());

        let previous = PendingBatchInfo::build_from_canonical_output(
            41,
            PubdataMode::Calldata,
            &v33,
            canonical_batch_data(PubdataMode::Calldata),
        )
        .unwrap()
        .0
        .into_stored(B256::ZERO);
        let expected_commit = pending.commit_info.clone();
        let calldata = encode_commit_batch_data(&previous, pending.commit_info.clone(), v33.minor);
        assert_eq!(calldata[0], 5);
        let call = IExecutor::commitBatchesSharedBridgeCall::new((
            Address::ZERO,
            U256::from(42),
            U256::from(42),
            calldata.into(),
        ))
        .abi_encode();
        let decoded = CommitCalldata::decode(&call).unwrap();
        assert_eq!(decoded.commit_batch_info.l2_da_commitment_scheme as u8, 5);
        assert_eq!(decoded.commit_batch_info, expected_commit);
        // Independent Solidity abi.encodePacked of the eleven v33 batch-output fields.
        assert_eq!(
            pending.v32_batch_output_hash(),
            b256!("756fb13760cef5cc28aa1dfb2ab738d8056eda7b019a0300f8710c29cd307df4"),
        );
        let committed = pending.clone().into_stored(previous.state_commitment);
        assert_eq!(
            committed.commitment,
            b256!("2ce4e79fc418172cfb4da1537512d4c85df04d47fed3776d9caa57f262ff0a1e"),
        );
        assert_ne!(
            committed.hash(),
            pending.into_stored(!previous.state_commitment).hash()
        );
    }

    #[test]
    fn v33_poda_matches_two_block_riscv_replay() {
        use alloy::primitives::{b256, hex};

        // Output from run_multiblock_batch_proof_run_syscoin_poda on Syscoin zkOS ceba234.
        let mut batch = canonical_batch_data(PubdataMode::Calldata);
        batch.pubdata =
            hex::decode(include_str!("../tests/fixtures/v33_poda_two_block_pubdata.hex").trim())
                .unwrap();
        batch.da_commitment =
            b256!("44ac6188bb35470745f45039252771215b145084eb1ed2ac5c4e121e5a80a8b9");
        let expected_id = b256!("65071738435adffa932456421e374c86cb54bcc43268e6e255dec7156fdd93dd");
        let (pending, publication) = PendingBatchInfo::build_from_syscoin_poda_output(
            42,
            &ProtocolSemanticVersion::new(0, 33, 0),
            batch,
        )
        .unwrap();
        assert_eq!(pending.operator_da_input.as_slice(), expected_id.as_slice());
        assert_eq!(
            publication.chunks().map(<[u8]>::len).collect::<Vec<_>>(),
            [31 + 406]
        );
    }

    #[test]
    fn v33_poda_rejects_other_protocols_and_mismatched_guest_output() {
        let mut batch = canonical_batch_data(PubdataMode::Calldata);
        batch.pubdata = vec![3, 0];
        for version in [
            ProtocolSemanticVersion::new(0, 32, 0),
            ProtocolSemanticVersion::new(0, 34, 0),
        ] {
            let error =
                PendingBatchInfo::build_from_syscoin_poda_output(42, &version, batch.clone())
                    .unwrap_err();
            assert!(error.to_string().contains("requires protocol 0.33"));
        }
        let error = PendingBatchInfo::build_from_syscoin_poda_output(
            42,
            &ProtocolSemanticVersion::new(0, 33, 0),
            batch,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("canonical batch DA commitment mismatch")
        );
    }

    #[test]
    fn detects_canonical_da_commitment_mismatch() {
        let protocol_version = ProtocolSemanticVersion::new(0, 32, 0);
        let mut batch = canonical_batch_data(PubdataMode::Blobs);
        batch.da_commitment = B256::ZERO;

        let err = PendingBatchInfo::build_from_canonical_output(
            42,
            PubdataMode::Blobs,
            &protocol_version,
            batch,
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("canonical batch DA commitment mismatch")
        );
    }
}
