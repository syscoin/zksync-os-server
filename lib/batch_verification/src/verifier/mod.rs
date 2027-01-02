use crate::verifier::metrics::BATCH_VERIFICATION_RESPONDER_METRICS;
use crate::verify_batch_wire::{VerificationRequest, normalized_commit_data};
use alloy::primitives::Address;
use alloy::signers::local::LocalSigner;
use async_trait::async_trait;
use block_cache::BlockCache;
use secrecy::{ExposeSecret, SecretString};
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};
use zksync_os_batch_types::{BatchSignature, PendingBatchInfo};
use zksync_os_contract_interface::l1_discovery::{BatchVerificationSL, L1State};
use zksync_os_crypto::host_signer::HostSigningKey;
use zksync_os_merkle_tree::{MerkleTree, RocksDBWrapper};
use zksync_os_native_pig::{NativeBatchBlock, generate_batch_run, generate_syscoin_poda_batch_run};
use zksync_os_network::{
    PeerVerifyBatch, PeerVerifyBatchResult, VerifyBatch, VerifyBatchOutcome, VerifyBatchResult,
};
use zksync_os_observability::{ComponentStateReporter, GenericComponentState};
use zksync_os_pipeline::{PeekableReceiver, PipelineComponent};
use zksync_os_storage_api::{ReadFinality, ReadStateHistory};
use zksync_os_storage_api::{StateError, TreeBlock, read_multichain_root};
use zksync_os_types::ProvingVersion;

mod block_cache;
mod metrics;

type VerificationInput = TreeBlock;

/// Batch verification responder that consumes requests from the network.
pub struct BatchVerificationResponder<Finality, ReadState> {
    chain_id: u64,
    diamond_proxy: Address,
    l1_state: L1State,
    signer: LocalSigner<HostSigningKey>,
    // `Arc` so verification requests can hand the blocks to a blocking task without
    // deep-cloning replay records and tree data.
    block_cache: BlockCache<Finality, Arc<TreeBlock>>,
    read_state: ReadState,
    merkle_tree: MerkleTree<RocksDBWrapper>,
    verify_request_rx: mpsc::Receiver<PeerVerifyBatch>,
    outgoing_verify_results: broadcast::Sender<PeerVerifyBatchResult>,
}

#[derive(Debug, thiserror::Error)]
enum BatchVerificationError {
    #[error("Missing records for block {0}")]
    MissingBlock(u64),
    #[error("Batch data mismatch")]
    BatchDataMismatch,
    #[error("State error: {0}")]
    State(#[from] StateError),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl<Finality: ReadFinality, ReadState: ReadStateHistory + Clone>
    BatchVerificationResponder<Finality, ReadState>
{
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain_id: u64,
        diamond_proxy: Address,
        private_key: SecretString,
        finality: Finality,
        l1_state: L1State,
        read_state: ReadState,
        merkle_tree: MerkleTree<RocksDBWrapper>,
        verify_request_rx: mpsc::Receiver<PeerVerifyBatch>,
        outgoing_verify_results: broadcast::Sender<PeerVerifyBatchResult>,
    ) -> Self {
        let signer = HostSigningKey::from_str(private_key.expose_secret())
            .map(HostSigningKey::into_signer)
            .expect("Invalid batch verification private key");
        if let BatchVerificationSL::Enabled(l1_config) = l1_state.batch_verification.clone()
            && !l1_config.validators.contains(&signer.address())
        {
            tracing::warn!(
                address = %signer.address(),
                "Your address is not authorized to verify batches on L1",
            );
        }

        Self {
            chain_id,
            diamond_proxy,
            l1_state,
            signer,
            block_cache: BlockCache::new(finality),
            read_state,
            merkle_tree,
            verify_request_rx,
            outgoing_verify_results,
        }
    }

    async fn handle_verification_request(
        &self,
        request: VerifyBatch,
    ) -> Result<BatchSignature, BatchVerificationError> {
        tracing::info!(
            batch_number = request.batch_number,
            request_id = request.request_id,
            "Handling batch verification request (blocks {}-{})",
            request.first_block_number,
            request.last_block_number,
        );

        let blocks = (request.first_block_number..=request.last_block_number)
            .map(|block_number| {
                self.block_cache
                    .get(block_number)
                    .cloned()
                    .ok_or(BatchVerificationError::MissingBlock(block_number))
            })
            .collect::<Result<Vec<_>, BatchVerificationError>>()?;

        // Match the local replay version before decoding peer-supplied fields.
        // An older ABI would omit the signed chain configuration.
        let first = blocks
            .first()
            .ok_or(BatchVerificationError::BatchDataMismatch)?;
        let protocol_version = first.record.protocol_version.clone();
        if protocol_version.minor != u64::from(request.execution_protocol_version) {
            return Err(BatchVerificationError::BatchDataMismatch);
        }
        let request = VerificationRequest::try_from(request)?;
        let state_view = self.read_state.state_view_at(request.last_block_number)?;
        let multichain_root = read_multichain_root(state_view);
        let last_replay_record = &blocks.last().unwrap().record;
        let direct = protocol_version.is_direct_poda_v33();
        let legacy_proving = if direct {
            None
        } else {
            Some(ProvingVersion::try_from(protocol_version.clone()).map_err(anyhow::Error::from)?)
        };

        let batch_info = if direct || legacy_proving == Some(ProvingVersion::V8) {
            // Native batch PIG re-executes the whole batch - run it on a blocking
            // thread to avoid stalling the async runtime.
            let native_run_blocks = blocks.clone();
            let read_state = self.read_state.clone();
            let merkle_tree = self.merkle_tree.clone();
            let pubdata_mode = request.pubdata_mode;
            let native_batch_run = tokio::task::spawn_blocking(move || {
                let native_blocks = native_run_blocks
                    .iter()
                    .map(|block| NativeBatchBlock {
                        replay_record: &block.record,
                        tree_data: Some(&block.tree),
                    })
                    .collect::<Vec<_>>();
                if direct {
                    generate_syscoin_poda_batch_run(&native_blocks, &read_state, merkle_tree)
                } else {
                    generate_batch_run(
                        ProvingVersion::V8,
                        &native_blocks,
                        &read_state,
                        merkle_tree,
                        pubdata_mode,
                    )
                }
            })
            .await
            .map_err(anyhow::Error::from)??;
            tracing::info!(
                batch_number = request.batch_number,
                request_id = request.request_id,
                first_block_number = request.first_block_number,
                last_block_number = request.last_block_number,
                block_count = blocks.len(),
                ?protocol_version,
                ?legacy_proving,
                pubdata_mode = ?request.pubdata_mode,
                prover_input_words = native_batch_run.prover_input.len(),
                canonical_pubdata_bytes = native_batch_run.pubdata.len(),
                "Using native batch PIG for batch verification",
            );
            if direct {
                native_batch_run
                    .seal_syscoin_poda_batch(
                        &request.prev_commit_data,
                        request.batch_number,
                        request.first_block_number..=request.last_block_number,
                        &protocol_version,
                        self.chain_id,
                        self.l1_state.l1_chain_id,
                    )?
                    .0
            } else {
                native_batch_run
                    .build_batch_info(
                        request.batch_number,
                        request.first_block_number,
                        request.last_block_number,
                        request.pubdata_mode,
                        &protocol_version,
                        self.chain_id,
                        self.l1_state.l1_chain_id,
                    )?
                    .0
            }
        } else {
            PendingBatchInfo::build(
                blocks
                    .iter()
                    .map(|block| {
                        (
                            &block.output,
                            block.record.transactions.as_slice(),
                            &block.tree.output,
                        )
                    })
                    .collect(),
                self.chain_id,
                request.batch_number,
                request.pubdata_mode,
                self.l1_state.l1_chain_id,
                multichain_root,
                &protocol_version,
                &last_replay_record.block_context.block_hashes.0,
            )
            .0
        };

        let expected_commit_data = normalized_commit_data(
            batch_info.commit_info.clone(),
            request.execution_protocol_version,
        );
        if expected_commit_data != request.commit_data {
            return Err(BatchVerificationError::BatchDataMismatch);
        }

        let signature = BatchSignature::sign_batch(
            &request.prev_commit_data,
            &batch_info.commit_info,
            self.diamond_proxy,
            self.l1_state.l1_chain_id,
            self.l1_state.validator_timelock,
            &protocol_version,
            &self.signer,
        )
        .await;

        Ok(signature)
    }

    async fn handle_verification_message(&self, request: VerifyBatch) -> VerifyBatchResult {
        let request_id = request.request_id;
        let batch_number = request.batch_number;
        let result = match self.handle_verification_request(request).await {
            Ok(signature) => {
                BATCH_VERIFICATION_RESPONDER_METRICS
                    .record_request_success(request_id, batch_number);
                VerifyBatchOutcome::Approved(signature.into_raw().to_vec().into())
            }
            Err(reason) => {
                BATCH_VERIFICATION_RESPONDER_METRICS
                    .record_request_failure(request_id, batch_number);
                VerifyBatchOutcome::Refused(reason.to_string())
            }
        };
        VerifyBatchResult {
            request_id,
            batch_number,
            result,
        }
    }
}

#[async_trait]
impl<Finality: ReadFinality, ReadState: ReadStateHistory + Clone> PipelineComponent
    for BatchVerificationResponder<Finality, ReadState>
{
    type Input = VerificationInput;
    type Output = ();

    const COMPONENT_ID: zksync_os_pipeline::ComponentId =
        zksync_os_pipeline::ComponentId::BatchVerificationResponder;

    async fn run(
        mut self,
        mut input: PeekableReceiver<Self::Input>,
        _output: mpsc::Sender<Self::Output>,
        state_reporter: ComponentStateReporter,
    ) -> anyhow::Result<()> {
        tracing::info!("starting batch verification responder");
        loop {
            state_reporter.enter_state(GenericComponentState::Idle);
            tokio::select! {
                block = input.recv() => {
                    match block {
                        Some(tree_block) => {
                            state_reporter.enter_state(GenericComponentState::Active);
                            let block_number = tree_block.record.block_context.block_number;
                            let block_timestamp = tree_block.record.block_context.timestamp;
                            self.block_cache.insert(block_number, Arc::new(tree_block))?;
                            state_reporter.record_processed(block_number, Some(block_timestamp), None);
                        }
                        None => return Ok(()),
                    }
                }
                request = self.verify_request_rx.recv() => {
                    let Some(request) = request else {
                        return Ok(());
                    };
                    state_reporter.enter_state(GenericComponentState::Active);
                    let peer_id = request.peer_id;
                    let request_id = request.message.request_id;
                    let batch_number = request.message.batch_number;
                    let result = self.handle_verification_message(request.message).await;
                    tracing::info!(%peer_id, request_id, batch_number, "handled batch verification request");
                    let _ = self.outgoing_verify_results.send(PeerVerifyBatchResult {
                        peer_id,
                        message: result,
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    mod syscoin;

    use super::*;
    use crate::tests::DummyFinality;
    use crate::verify_batch_wire::encode_verify_batch_request;
    use alloy::consensus::{Header, Sealable};
    use alloy::eips::eip1559::INITIAL_BASE_FEE;
    use alloy::network::EthereumWallet;
    use alloy::primitives::{Address, B256, U256, address, keccak256};
    use alloy::providers::ProviderBuilder;
    use alloy::transports::mock::Asserter;
    use blake2::{Blake2s256, Digest};
    use std::collections::{BTreeMap, HashMap};
    use std::ops::RangeInclusive;
    use std::path::PathBuf;
    use std::str::FromStr;
    use std::sync::Arc;
    use zksync_os_batch_types::BlockMerkleTreeData;
    use zksync_os_batch_types::PendingBatchInfo;
    use zksync_os_batch_types::batcher_model::{BatchEnvelope, BatchMetadata, ProverInput};
    use zksync_os_contract_interface::models::{BatchDaInputMode, StoredBatchInfo};
    use zksync_os_contract_interface::{Bridgehub, ZkChain};
    use zksync_os_genesis::{FileGenesisInputSource, GenesisState, build_genesis};
    use zksync_os_interface::traits::{PreimageSource, ReadStorage};
    use zksync_os_merkle_tree::{MerkleTree, RocksDBWrapper, TreeBatchOutput, TreeEntry};
    use zksync_os_merkle_tree_api::BatchTreeProof;
    use zksync_os_provider::NodeProvider;
    use zksync_os_storage_api::{
        BlockContext, BlockHashes, ReplayRecord, StateError, read_multichain_root,
    };
    use zksync_os_types::{
        BlockOutput, BlockPubdata, BlockStartCursors, ExecutionVersion, ProtocolSemanticVersion,
        PubdataMode, SystemTxEnvelope, ZkTransaction,
    };

    const CHAIN_ID: u64 = 270;
    const SL_CHAIN_ID: u64 = 9;
    const BATCH_NUMBER: u64 = 1;
    const REQUEST_ID: u64 = 4242;
    const PRIVATE_KEY: &str = "0x7726827caac94a7f9e1b160f7ea819f172f7b6f9d2a97f992c38edeab82d4110";
    const DIAMOND_PROXY_SL: Address = address!("0x00000000000000000000000000000000000000d1");
    const VALIDATOR_TIMELOCK: Address = address!("0x00000000000000000000000000000000000000e1");

    #[derive(Clone, Debug)]
    struct MemoryStateView {
        storage: Arc<HashMap<B256, B256>>,
        preimages: Arc<HashMap<B256, Vec<u8>>>,
    }

    impl ReadStorage for MemoryStateView {
        fn read(&mut self, key: B256) -> Option<B256> {
            self.storage.get(&key).copied()
        }
    }

    impl PreimageSource for MemoryStateView {
        fn get_preimage(&mut self, hash: B256) -> Option<Vec<u8>> {
            self.preimages.get(&hash).cloned()
        }
    }

    #[derive(Clone, Debug)]
    struct MemoryStateHistory {
        view: MemoryStateView,
        block_range: RangeInclusive<u64>,
    }

    impl MemoryStateHistory {
        fn from_genesis_state(genesis_state: &GenesisState) -> Self {
            let storage = genesis_state
                .storage_logs
                .iter()
                .copied()
                .collect::<HashMap<_, _>>();
            let preimages = genesis_state
                .preimages
                .iter()
                .cloned()
                .collect::<HashMap<_, _>>();

            Self {
                view: MemoryStateView {
                    storage: Arc::new(storage),
                    preimages: Arc::new(preimages),
                },
                block_range: 0..=1,
            }
        }
    }

    impl ReadStateHistory for MemoryStateHistory {
        fn state_view_at(
            &self,
            block_number: u64,
        ) -> Result<impl zksync_os_storage_api::ViewState, StateError> {
            if self.block_range.contains(&block_number) {
                Ok(self.view.clone())
            } else {
                Err(StateError::NotFound(block_number))
            }
        }

        fn block_range_available(&self) -> RangeInclusive<u64> {
            self.block_range.clone()
        }
    }

    #[tokio::test]
    async fn v8_verifier_approves_batch_built_from_native_run() {
        let protocol_version = ProtocolSemanticVersion::new(0, 32, 0);
        let genesis_state = build_genesis_state_for_test(&protocol_version).await;
        let read_state = MemoryStateHistory::from_genesis_state(&genesis_state);

        let temp_dir = tempfile::tempdir().unwrap();
        let tree = genesis_tree(&genesis_state, temp_dir.path());
        let prev_batch_info = genesis_stored_batch_info(&genesis_state, &tree);
        let tree_block = empty_tree_block(&tree, protocol_version.clone());

        let batch_envelope = v8_batch_for_signing(
            &tree_block,
            prev_batch_info,
            &read_state,
            &tree,
            protocol_version.clone(),
        );
        let request = encode_verify_batch_request(&batch_envelope, REQUEST_ID).unwrap();

        let (_verify_request_tx, verify_request_rx) = mpsc::channel(1);
        let (outgoing_verify_results, _) = broadcast::channel(1);
        let mut responder = BatchVerificationResponder::new(
            CHAIN_ID,
            DIAMOND_PROXY_SL,
            SecretString::from(PRIVATE_KEY.to_owned()),
            DummyFinality::zero(),
            test_l1_state().await,
            read_state.clone(),
            tree.clone(),
            verify_request_rx,
            outgoing_verify_results,
        );
        responder
            .block_cache
            .insert(1, Arc::new(tree_block))
            .unwrap();

        let result = responder.handle_verification_message(request).await;

        assert_eq!(result.request_id, REQUEST_ID);
        assert_eq!(result.batch_number, BATCH_NUMBER);

        let signature = match result.result {
            VerifyBatchOutcome::Approved(signature) => {
                let signature: [u8; 65] = signature.as_ref().try_into().unwrap();
                BatchSignature::from_raw_array(&signature).unwrap()
            }
            VerifyBatchOutcome::Refused(reason) => panic!("verification refused: {reason}"),
        };

        let validated = signature
            .verify_signature(
                &batch_envelope.batch.previous_stored_batch_info,
                &batch_envelope.batch.batch_info.commit_info,
                DIAMOND_PROXY_SL,
                SL_CHAIN_ID,
                VALIDATOR_TIMELOCK,
                &protocol_version,
            )
            .unwrap();
        let expected_signer = alloy::signers::local::PrivateKeySigner::from_str(PRIVATE_KEY)
            .unwrap()
            .address();
        assert_eq!(*validated.signer(), expected_signer);
    }

    /// The server-side V8 batch public-input reconstruction (used to verify V8 FRI proofs in
    /// `fri_proof_verifier::verify_fri_proof_v8`) must match the public input the zksync-os
    /// 0.4.0 batch program computes natively:
    /// `keccak(state_before || state_after || chain_config_hash || batch_output)`.
    #[tokio::test]
    async fn v8_public_input_reconstruction_matches_native_run() {
        let protocol_version = ProtocolSemanticVersion::new(0, 32, 0);
        let genesis_state = build_genesis_state_for_test(&protocol_version).await;
        let read_state = MemoryStateHistory::from_genesis_state(&genesis_state);

        let temp_dir = tempfile::tempdir().unwrap();
        let tree = genesis_tree(&genesis_state, temp_dir.path());
        let tree_block = empty_tree_block(&tree, protocol_version.clone());

        let native_batch_run = generate_batch_run(
            ProvingVersion::V8,
            &[NativeBatchBlock {
                replay_record: &tree_block.record,
                tree_data: Some(&tree_block.tree),
            }],
            &read_state,
            tree.clone(),
            PubdataMode::Calldata,
        )
        .unwrap();

        let (batch_info, _) = PendingBatchInfo::build_from_canonical_output(
            BATCH_NUMBER,
            PubdataMode::Calldata,
            &protocol_version,
            native_batch_run.canonical_commit_data(1, 1),
        )
        .unwrap();

        let chain_config_hash =
            zksync_os_native_pig::v32_chain_config_hash(batch_info.commit_info.chain_id).unwrap();
        let reconstructed = keccak256(
            [
                native_batch_run.previous_state_commitment.0,
                batch_info.commit_info.new_state_commitment.0,
                chain_config_hash.0,
                batch_info.v32_batch_output_hash().0,
            ]
            .concat(),
        );

        assert_eq!(
            reconstructed, native_batch_run.batch_public_input_hash,
            "server-side V8 public input reconstruction diverges from the batch program"
        );
    }

    #[tokio::test]
    #[ignore = "set ZKSYS_V33_GENESIS to the v33.2 Era contracts genesis JSON"]
    async fn v33_poda_uses_the_guest_chain_and_settlement_inputs() {
        let path = PathBuf::from(std::env::var_os("ZKSYS_V33_GENESIS").expect("ZKSYS_V33_GENESIS"));
        let bytes = std::fs::read(&path).unwrap();
        // The upstream genesis-generator's execution-version field uses its own numbering.
        // Pin its actual contracts and slots so a v32 fixture cannot satisfy this check.
        assert_eq!(
            B256::from_slice(&Blake2s256::digest(&bytes)),
            alloy::primitives::b256!(
                "db91b46c1c6a6a69a9f8b5657c86ef2740e6cba1133858586b5234a7f831b0d5"
            ),
        );
        let protocol = ProtocolSemanticVersion::new(0, 33, 2);
        let genesis = build_genesis(&FileGenesisInputSource::new(path), CHAIN_ID, &protocol)
            .await
            .unwrap();
        let state = MemoryStateHistory::from_genesis_state(&genesis);
        let dir = tempfile::tempdir().unwrap();
        let tree = genesis_tree(&genesis, dir.path());
        let mut previous = genesis_stored_batch_info(&genesis, &tree);
        let mut block = empty_tree_block(&tree, protocol.clone());
        block.record.block_context.block_hashes =
            genesis.context.block_hashes.push(genesis.header.hash());
        let run = zksync_os_native_pig::generate_syscoin_poda_batch_run(
            &[NativeBatchBlock {
                replay_record: &block.record,
                tree_data: Some(&block.tree),
            }],
            &state,
            tree.clone(),
        )
        .unwrap();

        let historical = generate_syscoin_poda_batch_run(
            &[NativeBatchBlock {
                replay_record: &block.record,
                tree_data: None,
            }],
            &state,
            tree,
        )
        .unwrap();
        assert_eq!(
            historical.batch_public_input_hash,
            run.batch_public_input_hash
        );
        assert_eq!(historical.pubdata, run.pubdata);
        let (from_history, _) = historical
            .seal_syscoin_poda_batch(
                &previous,
                BATCH_NUMBER,
                1..=1,
                &protocol,
                CHAIN_ID,
                SL_CHAIN_ID,
            )
            .unwrap();
        assert_eq!((run.chain_id, run.sl_chain_id), (CHAIN_ID, SL_CHAIN_ID));
        assert!(!run.prover_input.is_empty());
        assert!(run.pubdata.starts_with(&[3, 0]));
        let mut framed = Vec::with_capacity(31 + run.pubdata.len());
        framed.extend_from_slice(&(run.pubdata.len() as u64).to_be_bytes());
        framed.resize(31, 0);
        framed.extend_from_slice(&run.pubdata);
        let ids: Vec<u8> = framed
            .chunks(2 * 1024 * 1024)
            .flat_map(|chunk| Blake2s256::digest(chunk).to_vec())
            .collect();
        let (pending, publication) = run
            .seal_syscoin_poda_batch(
                &previous,
                BATCH_NUMBER,
                1..=1,
                &protocol,
                CHAIN_ID,
                SL_CHAIN_ID,
            )
            .unwrap();
        assert_eq!(
            (pending.first_block_number, pending.last_block_number),
            (Some(1), Some(1))
        );
        let stored = pending.clone().into_stored(previous.state_commitment);
        assert_eq!(
            from_history.into_stored(previous.state_commitment).hash(),
            stored.hash()
        );
        assert_eq!(stored.commitment, run.batch_public_input_hash);
        assert_eq!(pending.operator_da_input, ids);
        assert_eq!(pending.da_commitment, keccak256(&ids));
        assert!(publication.chunks().eq(framed.chunks(2 * 1024 * 1024)));
        assert!(
            run.build_syscoin_poda_batch_info(BATCH_NUMBER, &protocol, CHAIN_ID, SL_CHAIN_ID + 1)
                .is_err()
        );
        for (number, blocks) in [(BATCH_NUMBER + 1, 1..=1), (BATCH_NUMBER, 2..=2)] {
            assert!(
                run.seal_syscoin_poda_batch(
                    &previous,
                    number,
                    blocks,
                    &protocol,
                    CHAIN_ID,
                    SL_CHAIN_ID
                )
                .is_err()
            );
        }
        previous.state_commitment = !previous.state_commitment;
        assert!(
            run.seal_syscoin_poda_batch(
                &previous,
                BATCH_NUMBER,
                1..=1,
                &protocol,
                CHAIN_ID,
                SL_CHAIN_ID
            )
            .is_err()
        );
        let mut changed_run = run;
        changed_run.batch_public_input_hash = !changed_run.batch_public_input_hash;
        assert!(
            changed_run
                .build_syscoin_poda_batch_info(BATCH_NUMBER, &protocol, CHAIN_ID, SL_CHAIN_ID)
                .is_err()
        );
    }

    /// Utility (not a real test): runs the V8 native batch PIG for the simplest possible batch
    /// (a single empty block at protocol v32.0) and dumps the resulting prover input in the
    /// formats the `zksync-airbender` CLI understands, so it can be proven/verified on CPU
    /// elsewhere (e.g. `cli prove --bin multiblock_batch.bin --input-file <hex> --backend cpu`).
    ///
    /// Run with:
    ///   V8_PROVER_INPUT_OUT=/tmp/v8-prover-input \
    ///   cargo test -p zksync_os_batch_verification dump_v8_simplest_batch_prover_input \
    ///     -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "utility: dumps the V8 simplest-batch prover input to files"]
    async fn dump_v8_simplest_batch_prover_input() {
        let protocol_version = ProtocolSemanticVersion::new(0, 32, 0);
        let genesis_state = build_genesis_state_for_test(&protocol_version).await;
        let read_state = MemoryStateHistory::from_genesis_state(&genesis_state);

        let temp_dir = tempfile::tempdir().unwrap();
        let tree = genesis_tree(&genesis_state, temp_dir.path());
        let tree_block = empty_tree_block(&tree, protocol_version.clone());

        let native_batch_run = generate_batch_run(
            ProvingVersion::V8,
            &[NativeBatchBlock {
                replay_record: &tree_block.record,
                tree_data: Some(&tree_block.tree),
            }],
            &read_state,
            tree.clone(),
            PubdataMode::Calldata,
        )
        .expect("V8 native batch run failed");

        let words = native_batch_run.prover_input;

        let out_dir = std::env::var("V8_PROVER_INPUT_OUT")
            .expect("set V8_PROVER_INPUT_OUT to the output directory for the dumped files");
        std::fs::create_dir_all(&out_dir).unwrap();

        // `--input-type hex` (the CLI default): each u32 word as 8 lowercase hex chars, concatenated.
        let hex: String = words.iter().map(|w| format!("{w:08x}")).collect();
        let hex_path = format!("{out_dir}/v8_simplest_prover_input.hex");
        std::fs::write(&hex_path, &hex).unwrap();

        // Raw little-endian words (useful for other tooling / re-encoding as base64 prover-input-json).
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let bin_path = format!("{out_dir}/v8_simplest_prover_input.le.bin");
        std::fs::write(&bin_path, &bytes).unwrap();

        println!("=== V8 simplest-batch prover input ===");
        println!("protocol_version: v32.0  proving_version: V8  pubdata_mode: Calldata");
        println!(
            "prover_input words: {}  ({} bytes)",
            words.len(),
            bytes.len()
        );
        println!("first words: {:?}", &words[..words.len().min(8)]);
        println!(
            "new_state_commitment: {:?}",
            native_batch_run.new_state_commitment
        );
        println!("da_commitment:        {:?}", native_batch_run.da_commitment);
        println!("wrote hex : {hex_path}");
        println!("wrote bin : {bin_path}");
    }

    fn v8_batch_for_signing<ReadState: ReadStateHistory>(
        tree_block: &TreeBlock,
        prev_batch_info: StoredBatchInfo,
        read_state: &ReadState,
        tree: &MerkleTree<RocksDBWrapper>,
        protocol_version: ProtocolSemanticVersion,
    ) -> zksync_os_batch_types::batcher_model::BatchForSigning<ProverInput> {
        let native_batch_run = generate_batch_run(
            ProvingVersion::V8,
            &[NativeBatchBlock {
                replay_record: &tree_block.record,
                tree_data: Some(&tree_block.tree),
            }],
            read_state,
            tree.clone(),
            PubdataMode::Calldata,
        )
        .unwrap();
        let (batch_info, blob_sidecar) = PendingBatchInfo::build_from_canonical_output(
            BATCH_NUMBER,
            PubdataMode::Calldata,
            &protocol_version,
            native_batch_run.canonical_commit_data(1, 1),
        )
        .unwrap();

        let multichain_root = read_multichain_root(read_state.state_view_at(1).unwrap());

        BatchEnvelope::new(
            BatchMetadata {
                previous_stored_batch_info: prev_batch_info,
                batch_info,
                chain_address: DIAMOND_PROXY_SL,
                blob_sidecar,
                first_block_number: 1,
                last_block_number: 1,
                last_block_hash: Some(tree_block.output.header.hash()),
                pubdata_mode: PubdataMode::Calldata,
                tx_count: tree_block.output.tx_results.len(),
                computational_native_used: Some(tree_block.output.computational_native_used),
                logs: vec![],
                messages: vec![],
                multichain_root,
                set_sl_chain_id_migration_number: None,
            },
            ProverInput::Real(native_batch_run.prover_input),
        )
    }

    #[tokio::test]
    #[ignore = "set ZKSYS_V33_GENESIS to the v33.2 Era contracts genesis JSON"]
    async fn registered_v33_batch_extends_the_private_nevm_diamond() {
        use alloy::sol_types::SolEvent;
        use zksync_os_contract_interface::IL1GenesisUpgrade::GenesisUpgrade;
        use zksync_os_types::L1UpgradeEnvelope;

        const EDGE: u64 = 6565;
        const NEVM: u64 = 31337;
        let registered = alloy::primitives::b256!(
            "63cdd29fd84683302a9472e47fe77756b8f8042bf2b5f13ed1988ff75f799789"
        );
        let l1_block = alloy::primitives::b256!(
            "03725267f9ade4a74f168ae033fcbc0852069b13753d02238762807fbc7734e1"
        );
        let l1_tx = alloy::primitives::b256!(
            "cf352c7bceb89f9be07ee93aef5e7e212cf1706da120d2dd1ec9638c1d1764f7"
        );
        let diamond = address!("2ed813775c8d13b1d0dc1d96acffb28a31511235");
        let log: alloy::rpc::types::Log =
            serde_json::from_slice(include_bytes!("fixtures/private-v33-genesis-upgrade.json"))
                .unwrap();
        assert_eq!(log.address(), diamond);
        assert_eq!(log.block_hash, Some(l1_block));
        assert_eq!(log.transaction_hash, Some(l1_tx));
        let event = GenesisUpgrade::decode_log(&log.inner).unwrap().data;
        assert_eq!(event._zkChain, diamond);
        assert!(event._factoryDeps.is_empty());
        let protocol = ProtocolSemanticVersion::try_from(event._protocolVersion).unwrap();
        assert_eq!(protocol, ProtocolSemanticVersion::new(0, 33, 2));
        let upgrade = L1UpgradeEnvelope::try_from(event._l2Transaction).unwrap();
        let upgrade_hash = *upgrade.hash();
        let path = PathBuf::from(std::env::var_os("ZKSYS_V33_GENESIS").unwrap());
        let genesis = build_genesis(&FileGenesisInputSource::new(path), EDGE, &protocol)
            .await
            .unwrap();
        let state = MemoryStateHistory::from_genesis_state(&genesis);
        let dir = tempfile::tempdir().unwrap();
        let tree = genesis_tree(&genesis, dir.path());
        let previous = genesis_stored_batch_info(&genesis, &tree);
        assert_eq!(previous.hash(), registered);
        let mut block = empty_tree_block(&tree, protocol.clone());
        let ctx = &mut block.record.block_context;
        ctx.chain_id = EDGE;
        ctx.block_hashes = genesis.context.block_hashes.push(genesis.header.hash());
        // First candidate block, one second after the canonical NEVM registration block.
        ctx.timestamp = 1_796_675_561;
        block.record.transactions = vec![
            ZkTransaction::from(upgrade),
            ZkTransaction::from(SystemTxEnvelope::set_sl_chain_id(NEVM, u64::MAX)),
        ];
        let timestamp = ctx.timestamp;
        let run = zksync_os_native_pig::generate_syscoin_poda_batch_run(
            &[NativeBatchBlock {
                replay_record: &block.record,
                tree_data: Some(&block.tree),
            }],
            &state,
            tree,
        )
        .unwrap();
        assert_eq!(run.upgrade_tx_hash, Some(upgrade_hash));
        assert_eq!(run.previous_state_commitment, previous.state_commitment);
        let (pending, blobs) = run
            .seal_syscoin_poda_batch(&previous, 1, 1..=1, &protocol, EDGE, NEVM)
            .unwrap();
        assert_eq!(
            pending
                .clone()
                .into_stored(previous.state_commitment)
                .commitment,
            run.batch_public_input_hash
        );
        assert_eq!(
            run.batch_public_input_hash,
            alloy::primitives::b256!(
                "50cb189c59460505649cd48e1e4ef934a03bbbadd5d0c96794518133cded597f"
            )
        );
        assert_eq!(
            B256::from_slice(&Blake2s256::digest(&run.pubdata)),
            alloy::primitives::b256!(
                "e8d46c95c53bdbe06b38a75d2940cfd2cbcf58c2e3d0fe99a7689d397b0aa726"
            )
        );
        let Some(evidence) = std::env::var_os("ZKSYS_REGISTERED_EVIDENCE").map(PathBuf::from)
        else {
            return;
        };
        std::fs::write(
            evidence.join("batch1-witness.le32"),
            run.prover_input
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        std::fs::write(
            evidence.join("batch1-public-input.bin"),
            run.batch_public_input_hash,
        )
        .unwrap();
        std::fs::write(evidence.join("batch1-pubdata.bin"), &run.pubdata).unwrap();
        std::fs::write(
            evidence.join("batch1-pending.json"),
            serde_json::to_vec_pretty(&pending).unwrap(),
        )
        .unwrap();
        std::fs::write(
            evidence.join("batch0-stored.json"),
            serde_json::to_vec_pretty(&previous).unwrap(),
        )
        .unwrap();
        let context = serde_json::json!({
            "l2_genesis_header_hash": genesis.header.hash(),
            "registration_block": l1_block,
            "registration_tx": l1_tx,
            "timestamp": timestamp,
            "upgrade_tx": upgrade_hash,
            "os_public_input":run.batch_public_input_hash,
            "block_interval": [1, 1],
            "words": run.prover_input.len(),
            "da_chunks": blobs.chunks().len(),
        });
        std::fs::write(
            evidence.join("batch1-context.json"),
            serde_json::to_vec_pretty(&context).unwrap(),
        )
        .unwrap();
    }

    fn empty_tree_block(
        tree: &MerkleTree<RocksDBWrapper>,
        protocol_version: ProtocolSemanticVersion,
    ) -> TreeBlock {
        let (root_hash, leaf_count) = tree.root_info(0).unwrap().unwrap();
        let tree_output = TreeBatchOutput {
            root_hash,
            leaf_count,
        };

        TreeBlock {
            output: empty_block_output(),
            record: empty_replay_record(protocol_version),
            tree: BlockMerkleTreeData {
                input: tree_output,
                output: TreeBatchOutput {
                    root_hash,
                    leaf_count,
                },
                written_keys: vec![],
                read_keys: vec![],
                proof: BatchTreeProof {
                    operations: vec![],
                    read_operations: vec![],
                    sorted_leaves: BTreeMap::new(),
                    hashes: vec![],
                },
            },
        }
    }

    fn empty_block_output() -> BlockOutput {
        let header = Header {
            number: 1,
            timestamp: 1,
            ..Default::default()
        }
        .seal_slow();

        BlockOutput {
            header,
            tx_results: vec![],
            frame_receipts: Default::default(),
            frame_fee_payments: Default::default(),
            storage_writes: vec![],
            account_diffs: vec![],
            published_preimages: vec![],
            pubdata: BlockPubdata::Length(0),
            computational_native_used: 0,
        }
    }

    fn empty_replay_record(protocol_version: ProtocolSemanticVersion) -> ReplayRecord {
        ReplayRecord::new(
            BlockContext {
                chain_id: CHAIN_ID,
                block_number: 1,
                block_hashes: BlockHashes::default(),
                timestamp: 1,
                eip1559_basefee: U256::from(INITIAL_BASE_FEE),
                pubdata_price: U256::ZERO,
                native_price: U256::ONE,
                coinbase: Address::ZERO,
                gas_limit: 100_000_000,
                pubdata_limit: 100_000_000,
                mix_hash: U256::ZERO,
                execution_version: ExecutionVersion::try_from(&protocol_version).unwrap() as u32,
                blob_fee: U256::ONE,
            },
            // A fresh chain establishes the settlement-layer chain id in its first block
            // (see the sequencer's SetSLChainId injection); the V8 batch program reads it
            // from state, and batch-info construction cross-checks it against the node.
            vec![ZkTransaction::from(SystemTxEnvelope::set_sl_chain_id(
                SL_CHAIN_ID,
                u64::MAX,
            ))],
            0,
            semver::Version::new(0, 0, 0),
            protocol_version,
            B256::ZERO,
            vec![],
            BlockStartCursors::default(),
        )
    }

    async fn test_l1_state() -> L1State {
        let asserter = Asserter::new();
        let provider = ProviderBuilder::new()
            .disable_recommended_fillers()
            .wallet(EthereumWallet::default())
            .connect_mocked_client(asserter.clone());
        let provider = NodeProvider::new(provider).await.unwrap();

        let diamond_proxy_l1 = ZkChain::new(
            address!("0x00000000000000000000000000000000000000c1"),
            provider.clone(),
        );

        L1State {
            bridgehub_l1: Bridgehub::new(
                address!("0x00000000000000000000000000000000000000a1"),
                provider,
                CHAIN_ID,
            ),
            diamond_proxy_l1,
            validator_timelock: VALIDATOR_TIMELOCK,
            batch_verification: BatchVerificationSL::Disabled,
            last_committed_batch: 0,
            last_proved_batch: 0,
            last_executed_batch: 0,
            last_finalized_executed_batch: 0,
            l1_block_number: 0,
            finalized_l1_block_number: 0,
            da_input_mode: BatchDaInputMode::Rollup,
            l1_chain_id: SL_CHAIN_ID,
        }
    }

    async fn build_genesis_state_for_test(
        protocol_version: &ProtocolSemanticVersion,
    ) -> GenesisState {
        // Must be the v32.0 genesis: the zksync-os 0.4.0 STF calls the L2AssetTracker in
        // every block and fails fatally on the v31.0 genesis's uninitialized predeploy.
        let genesis_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../local-chains/v32.0/genesis.json");
        let source = FileGenesisInputSource::new(genesis_path);
        build_genesis(&source, CHAIN_ID, protocol_version)
            .await
            .unwrap()
    }

    fn genesis_tree(
        genesis_state: &GenesisState,
        path: &std::path::Path,
    ) -> MerkleTree<RocksDBWrapper> {
        let db = RocksDBWrapper::new(path).unwrap();
        let mut tree = MerkleTree::new(db).unwrap();
        let tree_entries = genesis_state
            .storage_logs
            .iter()
            .map(|(key, value)| TreeEntry {
                key: *key,
                value: *value,
            })
            .collect::<Vec<_>>();
        tree.extend(&tree_entries).unwrap();
        tree
    }

    fn genesis_stored_batch_info(
        genesis_state: &GenesisState,
        tree: &MerkleTree<RocksDBWrapper>,
    ) -> StoredBatchInfo {
        let (genesis_root_hash, genesis_root_leaves) = tree.root_info(0).unwrap().unwrap();

        let last_256_block_hashes_blake = {
            let mut blocks_hasher = Blake2s256::new();
            for _ in 0..255 {
                blocks_hasher.update([0u8; 32]);
            }
            blocks_hasher.update(genesis_state.header.hash());
            blocks_hasher.finalize()
        };

        let mut hasher = Blake2s256::new();
        hasher.update(genesis_root_hash.as_slice());
        hasher.update(genesis_root_leaves.to_be_bytes());
        hasher.update(0u64.to_be_bytes());
        hasher.update(last_256_block_hashes_blake);
        hasher.update(0u64.to_be_bytes());
        let state_commitment = B256::from_slice(&hasher.finalize());

        assert_eq!(genesis_state.expected_genesis_root, state_commitment);

        StoredBatchInfo {
            batch_number: 0,
            state_commitment,
            number_of_layer1_txs: 0,
            priority_operations_hash: keccak256([]),
            dependency_roots_rolling_hash: B256::ZERO,
            l2_to_l1_logs_root_hash: B256::ZERO,
            commitment: B256::from(U256::ONE.to_be_bytes()),
            last_block_timestamp: Some(0),
        }
    }
}
