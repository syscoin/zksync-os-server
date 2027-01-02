//! Server-local interface for native batch prover input generation.
//!
//! This crate isolates version-specific zksync-os native batching APIs from the rest of the
//! server so `multivm` can stay focused on block execution and transaction simulation.

use alloy::consensus::BlobTransactionSidecar;
use alloy::primitives::B256;
use zksync_os_batch_types::{
    BlockMerkleTreeData, CanonicalBatchCommitData, PendingBatchInfo, SyscoinPodaBlobs,
};
use zksync_os_merkle_tree::{MerkleTree, RocksDBWrapper};
use zksync_os_storage_api::{ReadStateHistory, ReplayRecord};
use zksync_os_types::{ProtocolSemanticVersion, ProvingVersion, PubdataMode};

pub mod tree;

fn parent_view(
    history: &impl ReadStateHistory,
    height: u64,
    preimages: &[(B256, Vec<u8>)],
) -> anyhow::Result<impl zksync_os_storage_api::ViewState> {
    use anyhow::Context;
    let parent = height
        .checked_sub(1)
        .context("batch prover input requires a parent state version")?;
    // The sequencer supplies upgrade bytecodes before execution. A historical state
    // backend need not already contain preimages first published in the current block.
    let view = history.state_view_at(parent)?;
    Ok(zksync_os_storage_api::OverriddenStateView::with_preimages(
        view, preimages,
    ))
}

// Each OS revision owns its storage, metadata and proof types. Compile the same replay adapter
// against each revision so historical replay and the new guest keep their own type identity.
mod v32 {
    use zk_ee_0_4_0 as os_types;
    use zk_os_basic_system_0_4_0 as os_system;
    use zk_os_forward_system_0_4_0 as os_forward;
    include!("batch_run.rs");
}
mod v33 {
    use zk_ee_0_5_6 as os_types;
    use zk_os_basic_system_0_5_6 as os_system;
    use zk_os_forward_system_0_5_6 as os_forward;
    include!("batch_run.rs");
}

/// Per-block input to [`generate_batch_run`].
#[derive(Debug, Clone, Copy)]
pub struct NativeBatchBlock<'a> {
    pub replay_record: &'a ReplayRecord,
    pub tree_data: Option<&'a BlockMerkleTreeData>,
}

#[derive(Debug)]
pub struct NativeBatchRunOutput {
    pub first_block_number: u64,
    pub last_block_number: u64,
    pub prover_input: Vec<u32>,
    pub pubdata: Vec<u8>,
    /// State commitment before the batch, as seen by the batch program (public input
    /// `state_before`).
    pub previous_state_commitment: B256,
    /// keccak256 of the full batch public input computed by the zksync-os batch program:
    /// `keccak(state_before || state_after || chain_config_hash || batch_output)`. This is the
    /// value a FRI proof of this batch exposes in its final registers; server-side proof
    /// verification must reconstruct exactly this hash.
    pub batch_public_input_hash: B256,
    pub new_state_commitment: B256,
    pub da_commitment: B256,
    pub number_of_layer1_txs: u64,
    pub number_of_layer2_txs: u64,
    pub priority_operations_hash: B256,
    pub dependency_roots_rolling_hash: B256,
    pub l2_to_l1_logs_root_hash: B256,
    pub first_block_timestamp: u64,
    pub last_block_timestamp: u64,
    pub chain_id: u64,
    pub sl_chain_id: u64,
    pub upgrade_tx_hash: Option<B256>,
}

impl NativeBatchRunOutput {
    pub fn canonical_commit_data(
        &self,
        first_block_number: u64,
        last_block_number: u64,
    ) -> CanonicalBatchCommitData {
        CanonicalBatchCommitData {
            first_block_number,
            last_block_number,
            first_block_timestamp: self.first_block_timestamp,
            last_block_timestamp: self.last_block_timestamp,
            new_state_commitment: self.new_state_commitment,
            da_commitment: self.da_commitment,
            number_of_layer1_txs: self.number_of_layer1_txs,
            number_of_layer2_txs: self.number_of_layer2_txs,
            priority_operations_hash: self.priority_operations_hash,
            dependency_roots_rolling_hash: self.dependency_roots_rolling_hash,
            l2_to_l1_logs_root_hash: self.l2_to_l1_logs_root_hash,
            upgrade_tx_hash: self.upgrade_tx_hash,
            chain_id: self.chain_id,
            sl_chain_id: self.sl_chain_id,
            pubdata: self.pubdata.clone(),
        }
    }

    /// Builds the batch commit info from this run, cross-checking the run output against the
    /// node-side expectations so that a divergence fails at seal/verification time rather than
    /// as an opaque proof mismatch hours later.
    #[allow(clippy::too_many_arguments)]
    pub fn build_batch_info(
        &self,
        batch_number: u64,
        first_block_number: u64,
        last_block_number: u64,
        pubdata_mode: PubdataMode,
        protocol_version: &ProtocolSemanticVersion,
        chain_id: u64,
        sl_chain_id: u64,
    ) -> anyhow::Result<(PendingBatchInfo, Option<BlobTransactionSidecar>)> {
        self.check_chain_ids(chain_id, sl_chain_id)?;

        let (batch_info, blob_sidecar) = PendingBatchInfo::build_from_canonical_output(
            batch_number,
            pubdata_mode,
            protocol_version,
            self.canonical_commit_data(first_block_number, last_block_number),
        )?;

        self.check_public_input_hash(&batch_info, v32_chain_config_hash(chain_id)?)?;
        Ok((batch_info, blob_sidecar))
    }

    /// Bind the direct NEVM publication and commit calldata to the same OS execution.
    pub fn build_syscoin_poda_batch_info(
        &self,
        batch_number: u64,
        protocol_version: &ProtocolSemanticVersion,
        chain_id: u64,
        sl_chain_id: u64,
    ) -> anyhow::Result<(PendingBatchInfo, SyscoinPodaBlobs)> {
        self.check_chain_ids(chain_id, sl_chain_id)?;
        let (batch_info, blobs) = PendingBatchInfo::build_from_syscoin_poda_output(
            batch_number,
            protocol_version,
            self.canonical_commit_data(self.first_block_number, self.last_block_number),
        )?;
        let chain_config_hash = B256::from(v33_chain_config(chain_id)?.hash());
        self.check_public_input_hash(&batch_info, chain_config_hash)?;
        Ok((batch_info, blobs))
    }

    /// Check the chain's previous batch and selected block interval before any Core publication.
    pub fn seal_syscoin_poda_batch(
        &self,
        previous: &zksync_os_contract_interface::models::StoredBatchInfo,
        batch_number: u64,
        block_range: std::ops::RangeInclusive<u64>,
        protocol_version: &ProtocolSemanticVersion,
        chain_id: u64,
        sl_chain_id: u64,
    ) -> anyhow::Result<(PendingBatchInfo, SyscoinPodaBlobs)> {
        anyhow::ensure!(
            previous.batch_number.checked_add(1) == Some(batch_number)
                && previous.state_commitment == self.previous_state_commitment,
            "direct PoDA batch does not extend the stored batch"
        );
        anyhow::ensure!(
            !block_range.is_empty()
                && self.first_block_number == *block_range.start()
                && self.last_block_number == *block_range.end(),
            "direct PoDA guest block range differs from the sealed block range"
        );
        self.build_syscoin_poda_batch_info(batch_number, protocol_version, chain_id, sl_chain_id)
    }

    fn check_chain_ids(&self, chain_id: u64, sl_chain_id: u64) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.chain_id == chain_id,
            "native batch run chain id mismatch: node has {chain_id}, batch program used {}",
            self.chain_id,
        );
        anyhow::ensure!(
            self.sl_chain_id == sl_chain_id,
            "native batch run SL chain id mismatch: node has {sl_chain_id}, state has {}",
            self.sl_chain_id,
        );
        Ok(())
    }

    fn check_public_input_hash(
        &self,
        batch_info: &PendingBatchInfo,
        chain_config_hash: B256,
    ) -> anyhow::Result<()> {
        let reconstructed_public_input_hash =
            batch_info.guest_public_input(self.previous_state_commitment, chain_config_hash);
        anyhow::ensure!(
            reconstructed_public_input_hash == self.batch_public_input_hash,
            "batch public input hash mismatch: server-side reconstruction {reconstructed_public_input_hash}, batch program {}",
            self.batch_public_input_hash,
        );

        Ok(())
    }
}

/// The chain config all v32 executions (block and native batch) run with. Its hash is part of
/// the v32 batch public input, so every construction site must go through this function.
pub fn v32_chain_config(
    chain_id: u64,
) -> anyhow::Result<zk_ee_0_4_0::system::metadata::chain_config::ChainConfig> {
    v32::chain_config(chain_id)
}

/// Direct v33 commits to full pubdata, the L2 chain ID, and the guest's per-transaction gas cap.
pub fn v33_chain_config(
    chain_id: u64,
) -> anyhow::Result<zk_ee_0_5_6::system::metadata::chain_config::ChainConfig> {
    let config = v33::chain_config(chain_id)?;
    anyhow::ensure!(
        B256::from(config.hash())
            == zksync_os_contract_interface::models::v33_chain_config_hash(chain_id),
        "native V33 chain config differs from the signed commit configuration"
    );
    Ok(config)
}

/// keccak256 commitment of [`v32_chain_config`], as committed to in the v32 batch public input.
pub fn v32_chain_config_hash(chain_id: u64) -> anyhow::Result<B256> {
    Ok(B256::from(v32_chain_config(chain_id)?.hash()))
}

pub fn generate_batch_run<ReadState: ReadStateHistory>(
    proving_version: ProvingVersion,
    blocks: &[NativeBatchBlock<'_>],
    read_state: &ReadState,
    merkle_tree: MerkleTree<RocksDBWrapper>,
    pubdata_mode: PubdataMode,
) -> anyhow::Result<NativeBatchRunOutput> {
    match proving_version {
        ProvingVersion::V8 => {
            let scheme = (pubdata_mode.da_commitment_scheme() as u8)
                .try_into()
                .map_err(|_| anyhow::anyhow!("unsupported v32 DA scheme for {pubdata_mode:?}"))?;
            v32::generate_batch_run(blocks, read_state, merkle_tree, scheme)
        }
        ProvingVersion::V6 | ProvingVersion::V7 => {
            anyhow::bail!("native batch proving is unsupported for {proving_version:?}")
        }
    }
}

/// Generates the v33 input from the pinned 0.5 OS with full pubdata and the NEVM DA scheme.
pub fn generate_syscoin_poda_batch_run<ReadState: ReadStateHistory>(
    blocks: &[NativeBatchBlock<'_>],
    read_state: &ReadState,
    merkle_tree: MerkleTree<RocksDBWrapper>,
) -> anyhow::Result<NativeBatchRunOutput> {
    use zk_ee_0_5_6::common_structs::da_commitment_scheme::DACommitmentScheme;
    use zksync_os_types::ExecutionVersion;

    let first = blocks
        .first()
        .ok_or_else(|| anyhow::anyhow!("a direct batch needs at least one block"))?
        .replay_record;
    anyhow::ensure!(
        first.protocol_version.major == 0 && first.protocol_version.minor == 33,
        "direct PoDA requires protocol v33, got {}",
        first.protocol_version
    );
    for (offset, block) in blocks.iter().enumerate() {
        let record = block.replay_record;
        let context = &record.block_context;
        anyhow::ensure!(
            record.protocol_version == first.protocol_version
                && context.execution_version == ExecutionVersion::V8 as u32
                && context.chain_id == first.block_context.chain_id
                && first.block_context.block_number.checked_add(offset as u64)
                    == Some(context.block_number),
            "inconsistent v33 batch replay at block {}",
            context.block_number
        );
    }
    v33::generate_batch_run(
        blocks,
        read_state,
        merkle_tree,
        DACommitmentScheme::SyscoinPoDA,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_preimages_are_scoped_to_the_block_that_supplied_them() {
        use zksync_os_interface::traits::{PreimageSource, ReadStorage};
        use zksync_os_storage_api::{ReadStateHistory, StateResult, ViewState};

        #[derive(Clone, Debug)]
        struct Parent(u64);
        impl ReadStorage for Parent {
            fn read(&mut self, _: B256) -> Option<B256> {
                Some(B256::left_padding_from(&self.0.to_be_bytes()))
            }
        }
        impl PreimageSource for Parent {
            fn get_preimage(&mut self, key: B256) -> Option<Vec<u8>> {
                (key == B256::ZERO).then_some(vec![0])
            }
        }
        impl ReadStateHistory for Parent {
            fn state_view_at(&self, block: u64) -> StateResult<impl ViewState> {
                Ok(Parent(block))
            }
            fn block_range_available(&self) -> std::ops::RangeInclusive<u64> {
                0..=2
            }
        }

        let key = B256::repeat_byte(1);
        let mut upgrade = super::parent_view(&Parent(0), 2, &[(key, vec![7])]).unwrap();
        assert_eq!(upgrade.get_preimage(key), Some(vec![7]));
        assert_eq!(upgrade.get_preimage(B256::ZERO), Some(vec![0]));
        assert_eq!(
            upgrade.read(key),
            Some(B256::left_padding_from(&1u64.to_be_bytes()))
        );
        assert_eq!(
            super::parent_view(&Parent(0), 1, &[])
                .unwrap()
                .get_preimage(key),
            None
        );
    }

    #[test]
    fn canonical_commit_data_preserves_native_batch_output() {
        let output = NativeBatchRunOutput {
            first_block_number: 7,
            last_block_number: 9,
            prover_input: vec![1, 2, 3],
            pubdata: vec![9, 8, 7],
            previous_state_commitment: B256::repeat_byte(0x77),
            batch_public_input_hash: B256::repeat_byte(0x88),
            new_state_commitment: B256::repeat_byte(0x11),
            da_commitment: B256::repeat_byte(0x22),
            number_of_layer1_txs: 3,
            number_of_layer2_txs: 5,
            priority_operations_hash: B256::repeat_byte(0x33),
            dependency_roots_rolling_hash: B256::repeat_byte(0x44),
            l2_to_l1_logs_root_hash: B256::repeat_byte(0x55),
            first_block_timestamp: 100,
            last_block_timestamp: 200,
            chain_id: 270,
            sl_chain_id: 123,
            upgrade_tx_hash: Some(B256::repeat_byte(0x66)),
        };

        let canonical = output.canonical_commit_data(7, 9);

        assert_eq!(canonical.first_block_number, 7);
        assert_eq!(canonical.last_block_number, 9);
        assert_eq!(canonical.first_block_timestamp, 100);
        assert_eq!(canonical.last_block_timestamp, 200);
        assert_eq!(canonical.new_state_commitment, B256::repeat_byte(0x11));
        assert_eq!(canonical.da_commitment, B256::repeat_byte(0x22));
        assert_eq!(canonical.number_of_layer1_txs, 3);
        assert_eq!(canonical.number_of_layer2_txs, 5);
        assert_eq!(canonical.priority_operations_hash, B256::repeat_byte(0x33));
        assert_eq!(
            canonical.dependency_roots_rolling_hash,
            B256::repeat_byte(0x44)
        );
        assert_eq!(canonical.l2_to_l1_logs_root_hash, B256::repeat_byte(0x55));
        assert_eq!(canonical.upgrade_tx_hash, Some(B256::repeat_byte(0x66)));
        assert_eq!(canonical.chain_id, 270);
        assert_eq!(canonical.sl_chain_id, 123);
        assert_eq!(canonical.pubdata, vec![9, 8, 7]);
    }
}
