use crate::imt::{calculate_root, indexed_leaf_hash};
use crate::interop_commitment_tree::{InteropCommitmentTreeError, InteropCommitmentTreeReader};
use crate::log_proof_utils::{
    MessageRootProofExtension, assemble_log_proof, build_message_root_proof_extension,
};
use crate::result::ToRpcResult;
use crate::{EthCallHandler, ReadRpcStorage};
use alloy::primitives::{Address, B256, BlockNumber, TxHash, U64, U256, keccak256};
use alloy::providers::DynProvider;
use alloy::rpc::types::Index;
use anyhow::Context;
use async_trait::async_trait;
use blake2::{Blake2s256, Digest};
use jsonrpsee::core::RpcResult;
use ruint::aliases::B160;
use std::sync::Arc;
use zk_ee::common_structs::derive_flat_storage_key;
use zksync_os_batch_types::chain_batch_root::{
    IMT_BEGIN_ROOT_LEAF_INDEX, IMT_END_ROOT_LEAF_INDEX, LOGS_ROOT_LEAF_INDEX,
    chain_batch_root_leaf_siblings,
};
use zksync_os_contract_interface::IBridgehub;
use zksync_os_genesis::{GenesisInput, GenesisInputSource};
use zksync_os_interface::traits::ReadStorage;
use zksync_os_merkle_tree_api::flat::StorageSlotProof;
use zksync_os_mini_merkle_tree::MiniMerkleTree;
use zksync_os_rpc_api::{
    types::{
        AddressScopedKey, BatchStorageProof, BlockMetadata, ImtEndTimeoutAnchor, ImtInclusionProof,
        ImtInclusionResponse, ImtLeaf, ImtProof, L1VerificationData, L2ToL1LogProof,
        LogProofTarget, StateCommitmentPreimage,
    },
    zks::ZksApiServer,
};
use zksync_os_storage_api::{
    PersistedBatch, RepositoryError, StateError, read_commitment_tree_root, read_multichain_root,
};
use zksync_os_types::{
    L2_INTEROP_COMMITMENT_TREE_ADDRESS, L2_TO_L1_LOG_SERIALIZE_SIZE, L2_TO_L1_TREE_SIZE,
    ProtocolSemanticVersion,
};

const EIGHT_LEAF_BATCH_ROOT_VERSION: ProtocolSemanticVersion =
    ProtocolSemanticVersion::new(0, 33, 0);

#[derive(Clone, Copy)]
enum ImtProofKind {
    Inclusion,
    BeginTimeout,
    EndTimeout(ImtEndTimeoutAnchor),
}

impl ImtProofKind {
    fn matches_leaf(self, value: U256, leaf: &crate::imt::ImtLeaf) -> bool {
        match self {
            Self::Inclusion => leaf.value == value,
            Self::BeginTimeout | Self::EndTimeout(_) => leaf.precedes(value),
        }
    }
}

/// Era v0.33.2 and Syscoin Era #26 put the IMT at slot zero. Its FullTree occupies
/// slots 0..=3, followed by leaves (4) and valueToIndex (5). This word is only a
/// hint: a different layout or zero word cannot establish that a value is absent.
fn imt_value_to_index_slot(value: U256) -> B256 {
    let mut key = [0; 64];
    key[..32].copy_from_slice(&value.to_be_bytes::<32>());
    key[63] = 5;
    keccak256(key)
}

fn historical_imt_index(mut state: impl ReadStorage, value: U256) -> Option<u64> {
    let contract = B160::from_be_bytes(L2_INTEROP_COMMITMENT_TREE_ADDRESS.into_array());
    let slot = imt_value_to_index_slot(value);
    let flat_key = derive_flat_storage_key(&contract, &slot.0.into());
    let word = state.read(flat_key.as_u8_array().into())?;
    let index: u64 = U256::from_be_bytes(word.0).try_into().ok()?;
    // Index zero is the sentinel, never a positive valueToIndex entry.
    (index != 0).then_some(index)
}

fn checked_log_root_siblings(
    batch_number: u64,
    local_root: B256,
    multichain_root: B256,
    imt_roots: Option<(B256, B256)>,
    committed_root: B256,
) -> anyhow::Result<Vec<B256>> {
    let siblings = match imt_roots {
        Some((begin, end)) => chain_batch_root_leaf_siblings(
            LOGS_ROOT_LEAF_INDEX,
            local_root,
            multichain_root,
            begin,
            end,
        )
        .to_vec(),
        None => vec![multichain_root],
    };
    let reconstructed = calculate_root(&siblings, 0, local_root);
    anyhow::ensure!(
        reconstructed == committed_root,
        "reconstructed L2->L1 logs root {reconstructed} does not match committed root {committed_root} for batch {batch_number}"
    );
    Ok(siblings)
}

fn checked_imt_proof(
    leaf_index: u64,
    leaf: crate::imt::ImtLeaf,
    path: Vec<B256>,
    root: B256,
) -> Result<ImtInclusionProof, InteropCommitmentTreeError> {
    let recomputed = calculate_root(&path, leaf_index, indexed_leaf_hash(&leaf));
    if recomputed != root {
        return Err(InteropCommitmentTreeError::ProofMismatch {
            commit_value: leaf.value,
            leaf_index,
            recomputed_root: recomputed,
            tree_root: root,
        });
    }

    Ok(ImtInclusionProof {
        chain_imt_root: root,
        leaf: ImtLeaf {
            value: leaf.value,
            next_index: leaf.next_index,
            next_value: leaf.next_value,
        },
        imt_leaf_index: leaf_index,
        imt_proof: path,
    })
}

pub struct ZksNamespace<RpcStorage> {
    bridgehub_address: Address,
    bytecode_supplier_address: Address,
    storage: RpcStorage,
    genesis_input_source: Arc<dyn GenesisInputSource>,
    l2_chain_id: u64,
    /// Queries the deployed L1 MessageRoot when an interop proof needs its aggregation segments.
    l1_provider: DynProvider,
    commitment_tree_reader: Arc<InteropCommitmentTreeReader<RpcStorage>>,
}

impl<RpcStorage> ZksNamespace<RpcStorage> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        bridgehub_address: Address,
        bytecode_supplier_address: Address,
        storage: RpcStorage,
        genesis_input_source: Arc<dyn GenesisInputSource>,
        l2_chain_id: u64,
        l1_provider: DynProvider,
        eth_call_handler: EthCallHandler<RpcStorage>,
    ) -> Self {
        Self {
            bridgehub_address,
            bytecode_supplier_address,
            storage,
            genesis_input_source,
            l2_chain_id,
            l1_provider,
            commitment_tree_reader: Arc::new(InteropCommitmentTreeReader::new(eth_call_handler)),
        }
    }
}

impl<RpcStorage: ReadRpcStorage> ZksNamespace<RpcStorage> {
    async fn get_l2_to_l1_log_proof_impl(
        &self,
        tx_hash: TxHash,
        index: Index,
        proof_target: LogProofTarget,
    ) -> ZksResult<Option<L2ToL1LogProof>> {
        let Some(tx_meta) = self.storage.repository().get_transaction_meta(tx_hash)? else {
            return Ok(None);
        };
        let block_number = tx_meta.block_number;
        let Some(batch) = self
            .storage
            .batch()
            .get_batch_by_block_number(block_number)?
        else {
            return Ok(None);
        };

        let batch_number = batch.number();
        let (merkle_tree_leaves, batch_index) =
            self.batch_l2_to_l1_log_leaves(&batch, Some((tx_hash, index.0)))?;
        let l1_log_index = batch_index.with_context(|| {
            format!(
                "transaction {tx_hash} from block {block_number} missing in batch {batch_number}"
            )
        })?;

        let (local_root, mut log_leaf_proof) =
            MiniMerkleTree::new(merkle_tree_leaves.into_iter(), Some(L2_TO_L1_TREE_SIZE))
                .merkle_root_and_path(l1_log_index);

        let state = self.storage.state_view_at(*batch.block_range.end())?;
        let last_block_replay_record = self
            .storage
            .replay_storage()
            .get_replay_record(*batch.block_range.end())
            .ok_or(ZksError::BlockNotAvailable(*batch.block_range.end()))?;
        let imt_roots =
            if last_block_replay_record.protocol_version >= EIGHT_LEAF_BATCH_ROOT_VERSION {
                // Historical views are post-block. The guest's begin root precedes the first block.
                let parent = batch
                    .first_block_number()
                    .checked_sub(1)
                    .context("a withdrawal log cannot belong to the genesis batch")?;
                Some((
                    read_commitment_tree_root(self.storage.state_view_at(parent)?),
                    read_commitment_tree_root(state.clone()),
                ))
            } else {
                None
            };
        let multichain_root = if last_block_replay_record.protocol_version.is_post_v31() {
            read_multichain_root(state)
        } else {
            B256::new([0u8; 32])
        };
        let root = batch.batch_info.l2_to_l1_logs_root_hash;
        log_leaf_proof.extend(checked_log_root_siblings(
            batch_number,
            local_root,
            multichain_root,
            imt_roots,
            root,
        )?);

        let (proof_extension, settlement_layer_block_number) = match proof_target {
            // Other chains do not store this source batch root. They import the shared root
            // keyed by `(L1 chain id, L1 block)`, so continue through the source chain's batch
            // tree and L1's chain tree. The execution block identifies the exact shared root
            // and supplies the settlement-layer timestamp boundary used by atomic interop.
            LogProofTarget::MessageRoot => {
                if !last_block_replay_record
                    .protocol_version
                    .supports_l1_interop()
                {
                    return Err(ZksError::MessageRootProofUnsupportedProtocolVersion {
                        batch_number,
                        required_protocol_version:
                            ProtocolSemanticVersion::MIN_VERSION_WITH_L1_INTEROP,
                        actual_protocol_version: last_block_replay_record.protocol_version,
                    });
                }

                let execute_sl_block_number = Self::batch_execute_sl_block(&batch)?;
                let proof_extension = self
                    .message_root_proof_extension(batch_number, execute_sl_block_number, None)
                    .await?;
                (Some(proof_extension), Some(execute_sl_block_number))
            }
            // Other targets (e.g. L1 withdrawal-finalization proofs) terminate at L1 as a
            // final node — there is no settlement layer above L1.
            _ => (None, None),
        };

        let proof = assemble_log_proof(log_leaf_proof, proof_extension);

        Ok(Some(L2ToL1LogProof {
            batch_number,
            proof,
            root,
            id: l1_log_index as u32,
            settlement_layer_block_number,
        }))
    }

    fn get_block_metadata_by_number_impl(
        &self,
        block_number: u64,
    ) -> ZksResult<Option<BlockMetadata>> {
        let Some(block) = self
            .storage
            .replay_storage()
            .get_replay_record(block_number)
        else {
            return Ok(None);
        };

        let pubdata_price_per_byte = block.block_context.pubdata_price;
        let native_price = block.block_context.native_price;
        let execution_version = block.block_context.execution_version;
        Ok(Some(BlockMetadata {
            pubdata_price_per_byte,
            native_price,
            execution_version,
        }))
    }

    fn get_batch_by_number_impl(&self, batch_number: u64) -> ZksResult<Option<PersistedBatch>> {
        Ok(self.storage.batch().get_batch_by_number(batch_number)?)
    }

    fn get_batch_by_block_number_impl(
        &self,
        block_number: u64,
    ) -> ZksResult<Option<PersistedBatch>> {
        Ok(self
            .storage
            .batch()
            .get_batch_by_block_number(block_number)?)
    }

    fn get_proof_impl(
        &self,
        address: Address,
        keys: &[B256],
        batch_number: u64,
    ) -> ZksResult<Option<BatchStorageProof>> {
        let Some(batch) = self.storage.batch().get_batch_by_number(batch_number)? else {
            return Ok(None);
        };
        let last_block_number = batch.last_block_number();

        let last_block_replay = self
            .storage
            .replay_storage()
            .get_replay_record(last_block_number)
            .with_context(|| {
                format!("missing last block {last_block_number} for batch #{batch_number}")
            })?;
        let block_hashes = last_block_replay.block_context.block_hashes;

        let last_block = self
            .storage
            .repository()
            .get_block_by_number(last_block_number)?
            .with_context(|| {
                format!("missing last block {last_block_number} for batch #{batch_number}")
            })?
            .into_inner();
        let last_block_header_for_hashing = alloy::consensus::Header {
            // `logs_bloom` must be zeroed out when computing block hashes due to how
            // block hashes are defined elsewhere in the codebase.
            logs_bloom: alloy::primitives::Bloom::default(),
            ..last_block.header
        };
        let last_block_hash = last_block_header_for_hashing.hash_slow();

        let last_256_block_hashes_blake = {
            let mut blocks_hasher = Blake2s256::new();
            for block_hash in &block_hashes.0[1..] {
                blocks_hasher.update(block_hash.to_be_bytes::<32>());
            }
            blocks_hasher.update(last_block_hash.as_slice());
            B256::from_slice(&blocks_hasher.finalize())
        };

        let address_for_keys = B160::from_be_bytes(address.into_array());
        let flat_keys: Vec<_> = keys
            .iter()
            .map(|account_key| {
                let flat_key = derive_flat_storage_key(&address_for_keys, &account_key.0.into());
                B256::new(flat_key.as_u8_array())
            })
            .collect();
        // We query tree version by the *block* number because the tree is updated on each block,
        // rather than once per batch.
        let Some((flat_proofs, tree_output)) = self
            .storage
            .tree()
            .prove_flat(last_block_number, &flat_keys)?
        else {
            return Ok(None);
        };

        // Swap flat keys in the proofs back to address-scoped keys
        let storage_proofs: Vec<_> = flat_proofs
            .into_iter()
            .zip(keys)
            .map(|(proof, &key)| StorageSlotProof {
                key: AddressScopedKey(key),
                proof: proof.proof,
            })
            .collect();

        let state_commitment_preimage = StateCommitmentPreimage {
            next_free_slot: U64::from(tree_output.leaf_count),
            block_number: U64::from(last_block_number),
            last_256_block_hashes_blake,
            last_block_timestamp: U64::from(last_block.header.timestamp),
        };

        let recovered = state_commitment_preimage.hash(tree_output.root_hash);
        if batch.batch_info.state_commitment != recovered {
            let err = anyhow::anyhow!(
                "Mismatch between stored ({stored:?}) and recovered ({recovered:?}) state commitments \
                 for batch #{batch_number}; preimage = {state_commitment_preimage:?}, tree_output = {tree_output:?}",
                stored = batch.batch_info.state_commitment
            );
            return Err(err.into());
        }

        let l1_verification_data = L1VerificationData {
            batch_number,
            number_of_layer1_txs: batch.batch_info.number_of_layer1_txs,
            priority_operations_hash: batch.batch_info.priority_operations_hash,
            dependency_roots_rolling_hash: batch.batch_info.dependency_roots_rolling_hash,
            l2_to_l1_logs_root_hash: batch.batch_info.l2_to_l1_logs_root_hash,
            commitment: batch.batch_info.commitment,
        };

        Ok(Some(BatchStorageProof {
            address,
            state_commitment_preimage,
            storage_proofs,
            l1_verification_data,
        }))
    }

    /// Index of the low-nullifier leaf for `value` (the predecessor used when inserting `value`)
    /// against the commitment tree as of `block_number`. `None` if no such leaf exists.
    async fn get_imt_low_nullifier_index_impl(
        &self,
        value: U256,
        block_number: u64,
    ) -> ZksResult<Option<u64>> {
        let low = self
            .commitment_tree_reader
            .find_leaf(block_number.into(), move |leaf| leaf.precedes(value))
            .await?;
        Ok(low.map(|(index, _)| index))
    }

    /// Protocol version the block was produced under.
    fn protocol_version_at(&self, block_number: u64) -> ZksResult<ProtocolSemanticVersion> {
        Ok(self
            .storage
            .replay_storage()
            .get_replay_record(block_number)
            .ok_or(ZksError::BlockNotAvailable(block_number))?
            .protocol_version)
    }

    /// The batch's L1 execution block — the settlement anchor every MessageRoot-extended proof
    /// hangs off. Retryable precondition: "not available" is the phrase pollers match on.
    fn batch_execute_sl_block(batch: &PersistedBatch) -> ZksResult<u64> {
        batch.execute_sl_block_number.ok_or_else(|| {
            ZksError::Batch(anyhow::anyhow!(
                "batch {} has not been executed on L1 yet; settlement proof not available yet",
                batch.number()
            ))
        })
    }

    /// Aggregation hops from the chain batch root to the shared root imported for the batch's
    /// L1 execution block. MessageRoot is a deployed L1 contract rather than a fixed-address
    /// system contract, so its address comes from Bridgehub.
    async fn message_root_proof_extension(
        &self,
        batch_number: u64,
        execute_sl_block_number: u64,
        end_anchor: Option<(ImtEndTimeoutAnchor, B256)>,
    ) -> ZksResult<MessageRootProofExtension> {
        let l1_message_root_address = IBridgehub::new(self.bridgehub_address, &self.l1_provider)
            .messageRoot()
            .block(
                end_anchor
                    .map_or(execute_sl_block_number, |(anchor, _)| {
                        anchor.settlement_block_number
                    })
                    .into(),
            )
            .call()
            .await
            .context("bridgehub.messageRoot()")?;
        Ok(build_message_root_proof_extension(
            self.l2_chain_id,
            batch_number,
            execute_sl_block_number,
            &self.l1_provider,
            l1_message_root_address,
            end_anchor,
        )
        .await
        .context("build MessageRoot proof extension")?)
    }

    /// Collects the batch's L2->L1 log leaves in tree order; when `locate` is given, also
    /// returns the tree position of log `index` within transaction `tx_hash`.
    fn batch_l2_to_l1_log_leaves(
        &self,
        batch: &PersistedBatch,
        locate: Option<(TxHash, usize)>,
    ) -> ZksResult<(Vec<[u8; L2_TO_L1_LOG_SERIALIZE_SIZE]>, Option<usize>)> {
        let mut leaves = vec![];
        let mut located = None;
        for block in batch.block_range.clone() {
            let Some(block) = self.storage.repository().get_block_by_number(block)? else {
                return Err(ZksError::BlockNotAvailable(block));
            };
            for block_tx_hash in block.unseal().body.transactions {
                let Some(receipt) = self
                    .storage
                    .repository()
                    .get_transaction_receipt(block_tx_hash)?
                else {
                    return Err(ZksError::TxNotAvailable(block_tx_hash));
                };
                let l2_to_l1_logs = receipt.into_l2_to_l1_logs();
                if let Some((tx_hash, index)) = locate
                    && block_tx_hash == tx_hash
                {
                    if index >= l2_to_l1_logs.len() {
                        return Err(ZksError::IndexOutOfBounds(index, l2_to_l1_logs.len()));
                    }
                    located.replace(leaves.len() + index);
                }
                for l2_to_l1_log in l2_to_l1_logs {
                    leaves.push(l2_to_l1_log.encode());
                }
            }
        }
        Ok((leaves, located))
    }

    async fn historical_imt_inclusion_proof(
        &self,
        commit_value: U256,
        block_number: u64,
    ) -> ZksResult<Option<ImtInclusionProof>> {
        let tree = self
            .commitment_tree_reader
            .read_legacy(block_number.into())
            .await?;
        let Some(index) = tree.find_value_index(commit_value) else {
            return Ok(None);
        };
        Ok(Some(checked_imt_proof(
            index,
            tree.leaves()[index as usize],
            tree.merkle_path(index),
            tree.root(),
        )?))
    }

    /// Inclusion authenticates the batch-end IMT (leaf 3). Non-inclusion authenticates the
    /// batch-begin IMT (leaf 2). Both paths must reach the exact batch root committed to L1.
    async fn settled_imt_proof(
        &self,
        batch: &PersistedBatch,
        commit_value: U256,
        kind: ImtProofKind,
    ) -> ZksResult<Option<ImtProof>> {
        let proves_against_begin_root = matches!(kind, ImtProofKind::BeginTimeout);
        let end_block = batch.last_block_number();
        if self.protocol_version_at(end_block)? < EIGHT_LEAF_BATCH_ROOT_VERSION {
            return Err(ZksError::Batch(anyhow::anyhow!(
                "batch {} predates v33 atomic interop",
                batch.number()
            )));
        }
        let begin_block = batch
            .first_block_number()
            .checked_sub(1)
            .context("the genesis batch has no preceding IMT boundary")?;
        if proves_against_begin_root
            && begin_block != 0
            && self.protocol_version_at(begin_block)? < EIGHT_LEAF_BATCH_ROOT_VERSION
        {
            return Err(ZksError::Batch(anyhow::anyhow!(
                "batch {} begins before deployment of the v33 commitment tree",
                batch.number()
            )));
        }
        let execute_block = Self::batch_execute_sl_block(batch)?;
        let (boundary_block, position) = if proves_against_begin_root {
            (begin_block, IMT_BEGIN_ROOT_LEAF_INDEX)
        } else {
            (end_block, IMT_END_ROOT_LEAF_INDEX)
        };
        let historical_block = boundary_block.into();
        let hint = match kind {
            ImtProofKind::Inclusion => {
                historical_imt_index(self.storage.state_view_at(boundary_block)?, commit_value)
            }
            ImtProofKind::BeginTimeout | ImtProofKind::EndTimeout(_) => None,
        };
        let hinted_leaf = if let Some(index) = hint {
            self.commitment_tree_reader
                .leaf_at_if_present(index, historical_block)?
                .filter(|leaf| kind.matches_leaf(commit_value, leaf))
                .map(|leaf| (index, leaf))
        } else {
            None
        };
        let found = match hinted_leaf {
            Some(leaf) => Some(leaf),
            None => {
                self.commitment_tree_reader
                    .find_leaf(historical_block, move |leaf| kind.matches_leaf(commit_value, leaf))
                    .await?
            }
        };
        let Some((index, leaf)) = found else {
            return Ok(None);
        };

        let end_state = self.storage.state_view_at(end_block)?;
        let begin_root = read_commitment_tree_root(self.storage.state_view_at(begin_block)?);
        let end_root = read_commitment_tree_root(end_state.clone());
        let boundary_root = if proves_against_begin_root {
            begin_root
        } else {
            end_root
        };
        let path = self
            .commitment_tree_reader
            .merkle_path(index, historical_block)?;
        let membership = checked_imt_proof(index, leaf, path, boundary_root)?;

        let (logs, _) = self.batch_l2_to_l1_log_leaves(batch, None)?;
        let local_root =
            MiniMerkleTree::new(logs.into_iter(), Some(L2_TO_L1_TREE_SIZE)).merkle_root();
        let siblings = chain_batch_root_leaf_siblings(
            position,
            local_root,
            read_multichain_root(end_state),
            begin_root,
            end_root,
        );
        let root = calculate_root(&siblings, position, boundary_root);
        if root != batch.batch_info.l2_to_l1_logs_root_hash {
            return Err(ZksError::Batch(anyhow::anyhow!(
                "reconstructed chain batch root {root} does not match the committed root {} for batch {}",
                batch.batch_info.l2_to_l1_logs_root_hash,
                batch.number()
            )));
        }
        let end_anchor = match kind {
            ImtProofKind::EndTimeout(anchor) => Some((anchor, root)),
            _ => None,
        };
        let extension = self
            .message_root_proof_extension(batch.number(), execute_block, end_anchor)
            .await?;
        Ok(Some(ImtProof {
            batch_number: batch.number(),
            settlement_block_number: end_anchor
                .map_or(execute_block, |(anchor, _)| anchor.settlement_block_number),
            proves_against_begin_root,
            chain_imt_root: membership.chain_imt_root,
            leaf: membership.leaf,
            imt_leaf_index: membership.imt_leaf_index,
            imt_proof: membership.imt_proof,
            settlement_proof: assemble_log_proof(siblings.to_vec(), Some(extension)),
        }))
    }

    async fn get_imt_inclusion_proof_impl(
        &self,
        commit_value: U256,
        block_number: u64,
    ) -> ZksResult<Option<ImtInclusionResponse>> {
        if self.protocol_version_at(block_number)? < EIGHT_LEAF_BATCH_ROOT_VERSION {
            return Ok(self
                .historical_imt_inclusion_proof(commit_value, block_number)
                .await?
                .map(ImtInclusionResponse::Historical));
        }
        let batch = self
            .storage
            .batch()
            .get_batch_by_block_number(block_number)?
            .with_context(|| format!("batch for block {block_number} is not available yet"))?;
        Ok(self
            .settled_imt_proof(&batch, commit_value, ImtProofKind::Inclusion)
            .await?
            .map(ImtInclusionResponse::Settled))
    }

    async fn get_imt_non_inclusion_proof_impl(
        &self,
        commit_value: U256,
        batch_number: u64,
        end_anchor: Option<ImtEndTimeoutAnchor>,
    ) -> ZksResult<Option<ImtProof>> {
        let batch = self
            .storage
            .batch()
            .get_batch_by_number(batch_number)?
            .with_context(|| format!("batch {batch_number} is not available yet"))?;
        let kind = end_anchor.map_or(ImtProofKind::BeginTimeout, ImtProofKind::EndTimeout);
        self.settled_imt_proof(&batch, commit_value, kind).await
    }
}

#[async_trait]
impl<RpcStorage: ReadRpcStorage> ZksApiServer for ZksNamespace<RpcStorage> {
    fn get_bridgehub_contract(&self) -> RpcResult<Address> {
        Ok(self.bridgehub_address)
    }

    fn get_bytecode_supplier_contract(&self) -> RpcResult<Address> {
        Ok(self.bytecode_supplier_address)
    }

    async fn get_l2_to_l1_log_proof(
        &self,
        tx_hash: TxHash,
        index: Index,
        proof_target: Option<LogProofTarget>,
    ) -> RpcResult<Option<L2ToL1LogProof>> {
        self.get_l2_to_l1_log_proof_impl(tx_hash, index, proof_target.unwrap_or_default())
            .await
            .to_rpc_result()
    }

    async fn get_genesis(&self) -> RpcResult<GenesisInput> {
        self.genesis_input_source
            .genesis_input()
            .await
            .map_err(ZksError::GenesisSource)
            .to_rpc_result()
    }

    fn get_block_metadata_by_number(&self, block_number: u64) -> RpcResult<Option<BlockMetadata>> {
        self.get_block_metadata_by_number_impl(block_number)
            .to_rpc_result()
    }

    fn get_batch_by_number(&self, batch_number: u64) -> RpcResult<Option<PersistedBatch>> {
        self.get_batch_by_number_impl(batch_number).to_rpc_result()
    }

    fn get_batch_by_block_number(&self, block_number: u64) -> RpcResult<Option<PersistedBatch>> {
        self.get_batch_by_block_number_impl(block_number)
            .to_rpc_result()
    }

    fn batch_number(&self) -> RpcResult<u64> {
        Ok(self.storage.batch().latest_batch())
    }

    fn get_proof(
        &self,
        account: Address,
        keys: Vec<B256>,
        batch_number: u64,
    ) -> RpcResult<Option<BatchStorageProof>> {
        self.get_proof_impl(account, &keys, batch_number)
            .to_rpc_result()
    }

    async fn get_imt_inclusion_proof(
        &self,
        commit_value: U256,
        block_number: u64,
    ) -> RpcResult<Option<ImtInclusionResponse>> {
        self.get_imt_inclusion_proof_impl(commit_value, block_number)
            .await
            .to_rpc_result()
    }

    async fn get_imt_non_inclusion_proof(
        &self,
        commit_value: U256,
        batch_number: u64,
        end_anchor: Option<ImtEndTimeoutAnchor>,
    ) -> RpcResult<Option<ImtProof>> {
        self.get_imt_non_inclusion_proof_impl(commit_value, batch_number, end_anchor)
            .await
            .to_rpc_result()
    }

    async fn get_imt_low_nullifier_index(
        &self,
        value: U256,
        block_number: u64,
    ) -> RpcResult<Option<u64>> {
        self.get_imt_low_nullifier_index_impl(value, block_number)
            .await
            .to_rpc_result()
    }
}

/// `zks` namespace result type.
pub type ZksResult<Ok> = Result<Ok, ZksError>;

/// General `zks` namespace errors
#[derive(Debug, thiserror::Error)]
pub enum ZksError {
    /// Historical block could not be found on this node (e.g., pruned).
    #[error("historical block {0} is not available")]
    BlockNotAvailable(BlockNumber),
    /// Historical transaction could not be found on this node (e.g., pruned).
    #[error("historical transaction {0} is not available")]
    TxNotAvailable(TxHash),
    /// Historical transaction could not be found on this node (e.g., pruned).
    #[error(
        "provided L2->L1 log index ({0}) does not exist; there are only {1} L2->L1 logs in the transaction"
    )]
    IndexOutOfBounds(usize, usize),
    /// The requested batch predates the L1 MessageRoot proof format.
    #[error(
        "MessageRoot proofs require protocol version {required_protocol_version} or newer; batch \
         {batch_number} uses {actual_protocol_version}"
    )]
    MessageRootProofUnsupportedProtocolVersion {
        batch_number: u64,
        required_protocol_version: ProtocolSemanticVersion,
        actual_protocol_version: ProtocolSemanticVersion,
    },

    #[error(transparent)]
    CommitmentTree(#[from] InteropCommitmentTreeError),

    #[error(transparent)]
    Batch(#[from] anyhow::Error),
    #[error(transparent)]
    Repository(#[from] RepositoryError),
    #[error(transparent)]
    GenesisSource(anyhow::Error),
    #[error(transparent)]
    State(#[from] StateError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v33_imt_value_index_uses_solidity_mapping_slot_five() {
        assert_eq!(
            imt_value_to_index_slot(U256::from(9)),
            alloy::primitives::b256!("c0a4a8be475dfebc377ebef2d7c4ff47656f572a08dd92b81017efcdba0febe1")
        );
    }

    #[test]
    fn v33_imt_hint_must_match_exact_value_or_strict_predecessor() {
        let leaf = crate::imt::ImtLeaf {
            value: U256::from(5),
            next_index: U256::from(2),
            next_value: U256::from(9),
        };
        assert!(ImtProofKind::Inclusion.matches_leaf(U256::from(5), &leaf));
        assert!(!ImtProofKind::Inclusion.matches_leaf(U256::from(7), &leaf));
        assert!(ImtProofKind::BeginTimeout.matches_leaf(U256::from(7), &leaf));
        for not_bracketed in [4, 5, 9, 10] {
            assert!(!ImtProofKind::BeginTimeout.matches_leaf(U256::from(not_bracketed), &leaf));
        }
    }

    use alloy::primitives::{b256, keccak256};

    #[test]
    fn withdrawal_siblings_match_legacy_and_eight_leaf_commitments() {
        let logs = B256::repeat_byte(1);
        let multichain = B256::repeat_byte(2);
        let begin = B256::repeat_byte(3);
        let end = B256::repeat_byte(4);
        let legacy = b256!("346d8c96a2454213fcc0daff3c96ad0398148181b9fa6488f7ae2c0af5b20aa0");
        let v33 = b256!("addf6c3d9d86cf0b62c36e793acf953ac2281d5e2e3abbfc611c4bbbea44de8f");
        assert_eq!(
            checked_log_root_siblings(1, logs, multichain, None, legacy).unwrap(),
            [multichain]
        );
        let siblings =
            checked_log_root_siblings(1, logs, multichain, Some((begin, end)), v33).unwrap();
        assert_eq!(siblings.len(), 3);
        assert_eq!(calculate_root(&siblings, 0, logs), v33);
        assert!(checked_log_root_siblings(1, logs, multichain, None, v33).is_err());
        assert!(checked_log_root_siblings(1, logs, multichain, Some((end, begin)), v33).is_err());
    }
    #[test]
    fn imt_rpc_returns_complete_v33_fields_and_preserves_legacy_json() {
        let inner = checked_imt_proof(
            0,
            crate::imt::ImtLeaf {
                value: U256::ZERO,
                next_index: U256::ZERO,
                next_value: U256::ZERO,
            },
            Vec::new(),
            keccak256([0; 96]),
        )
        .unwrap();
        let historical =
            serde_json::to_value(ImtInclusionResponse::Historical(inner.clone())).unwrap();
        assert_eq!(historical.as_object().unwrap().len(), 4);
        assert_eq!(historical["imtLeafIndex"], 0);
        let complete = serde_json::to_value(ImtInclusionResponse::Settled(ImtProof {
            batch_number: 2,
            settlement_block_number: 19,
            proves_against_begin_root: false,
            settlement_proof: vec![B256::ZERO],
            chain_imt_root: inner.chain_imt_root,
            leaf: inner.leaf,
            imt_leaf_index: inner.imt_leaf_index,
            imt_proof: inner.imt_proof,
        }))
        .unwrap();
        assert_eq!(complete.as_object().unwrap().len(), 8);
        assert_eq!(complete["batchNumber"], 2);
        assert_eq!(complete["settlementBlockNumber"], 19);
        assert_eq!(complete["provesAgainstBeginRoot"], false);
        assert_eq!(complete["settlementProof"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn v33_imt_proof_matches_solidity_padding() {
        // Era 0.33.2 L2InteropCommitmentTree.initL2(), insert(5, 0), insert(9, 1),
        // then merklePath(2) and root(). The fourth Merkle slot has never been filled.
        let leaf = crate::imt::ImtLeaf {
            value: U256::from(9),
            next_index: U256::ZERO,
            next_value: U256::ZERO,
        };
        let path = vec![
            b256!("07a2eee29e5f66808854f031930e2c720a817e17f9ac7083092ef9c1fc8acf39"),
            b256!("2de2ca597401a35a6d83299dae9da3abcc04369a1fcefef2dd7c6a44ade46db5"),
        ];
        let root = b256!("955841b1fd4f87c3a6d828596931ba8a1fdb1fcf605a214d02f8d14ccd2527b2");
        let proof = checked_imt_proof(2, leaf, path.clone(), root).unwrap();
        assert_eq!(proof.chain_imt_root, root);
        assert_eq!(proof.imt_proof, path);

        let mut wrong_path = path;
        wrong_path[0] = keccak256([0; 96]);
        assert!(checked_imt_proof(2, leaf, wrong_path, root).is_err());
    }
}
