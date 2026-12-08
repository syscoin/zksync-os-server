use super::{
    State, Storage,
    registered_frames::{Registered, VerifiedWorker},
};
use alloy::eips::Encodable2718;
use alloy::primitives::{B256, Bytes, address, ruint::aliases::B160};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::path::Path;
use tempfile::TempDir;
use zk_ee_0_5_6::common_structs::derive_flat_storage_key;
use zksync_os_batch_types::BlockMerkleTreeData;
use zksync_os_merkle_tree::{MerkleTree, RocksDBWrapper, TreeEntry};
use zksync_os_native_pig::{NativeBatchBlock, generate_syscoin_poda_batch_run, v33_chain_config};
use zksync_os_sequencer::model::blocks::{AppliedBlock, BlockOutputWithReads};
use zksync_os_server::batcher::{
    util::{chain_state_commitment, genesis_batch_from_header},
    write_worker_input,
};
use zksync_os_server::tree_manager::apply_private_replay;
use zksync_os_storage_api::ReplayRecord;
use zksync_os_types::BlockOutput;

const CHAIN: u64 = 31337;
const PRIVATE_SETTLEMENT: u64 = 31338;
#[derive(serde::Deserialize)]
pub(super) struct ExpectedSpend {
    id: B256,
    raw: Bytes,
}

fn locked_guest_revision() -> Result<&'static str> {
    let mut sources = include_str!("../../../../Cargo.lock")
        .lines()
        .filter_map(|line| {
            line.strip_prefix("source = \"git+https://github.com/syscoin/zksync-os?rev=")
        });
    let first = sources.next().context("missing locked Syscoin guest")?;
    ensure!(
        sources.all(|source| source == first),
        "multiple locked Syscoin guests"
    );
    let (requested, resolved) = first
        .trim_end_matches('"')
        .split_once('#')
        .context("missing guest commit")?;
    ensure!(
        requested == resolved
            && resolved.len() == 40
            && resolved.bytes().all(|b| b.is_ascii_hexdigit()),
        "guest must use an immutable commit"
    );
    Ok(resolved)
}

pub(super) fn initialize_settlement_context(state: &mut State) -> Result<()> {
    // The batch guest reads the direct settlement chain ID from SystemContext slot zero.
    let key = derive_flat_storage_key(
        &B160::from_be_bytes(address!("000000000000000000000000000000000000800b").into_array()),
        &Default::default(),
    );
    let previous = state.values.insert(
        B256::from(key.as_u8_array()),
        B256::left_padding_from(&PRIVATE_SETTLEMENT.to_be_bytes()),
    );
    ensure!(
        previous.is_none(),
        "private fixture already assigns the settlement domain"
    );
    Ok(())
}

pub(super) struct Capture {
    tree: MerkleTree<RocksDBWrapper>,
    spends: Vec<ExpectedSpend>,
    service: Vec<zksync_os_types::ZkTransaction>,
    registration: Option<serde_json::Value>,
    blocks: Vec<(ReplayRecord, BlockMerkleTreeData, B256)>,
    _scratch: TempDir,
}
impl Capture {
    pub(super) fn new(
        entries: &[TreeEntry],
        genesis_root: B256,
        spends: Vec<ExpectedSpend>,
        registration: Option<&Registered>,
    ) -> Result<Self> {
        let scratch = tempfile::tempdir()?;
        let mut tree = MerkleTree::<RocksDBWrapper>::new(RocksDBWrapper::new(scratch.path())?)?;
        ensure!(
            tree.extend(entries)?.root_hash == genesis_root,
            "scratch genesis differs from the private node"
        );
        Ok(Self {
            tree,
            spends,
            service: registration
                .map(|r| r.transactions.clone())
                .unwrap_or_default(),
            registration: registration.map(|r| r.evidence.clone()),
            blocks: vec![],
            _scratch: scratch,
        })
    }
    pub(super) fn apply(
        &mut self,
        output: BlockOutputWithReads,
        record: &ReplayRecord,
    ) -> Result<BlockOutput> {
        let index = self.blocks.len();
        if index == 0 && !self.service.is_empty() {
            ensure!(
                record.transactions == self.service,
                "first block differs from registered GenesisUpgrade and settlement update"
            );
        } else {
            let position = index - usize::from(!self.service.is_empty());
            let expected = self
                .spends
                .get(position)
                .context("unexpected private batch length")?;
            ensure!(
                record.transactions.len() == 1 && record.transactions[0].hash() == &expected.id,
                "unexpected signed transaction ID in block {}",
                index + 1
            );
            // VERIFY calldata is excluded from frame transaction IDs.
            ensure!(
                record.transactions[0].envelope().encoded_2718().as_slice()
                    == expected.raw.as_ref(),
                "unexpected signed witness in block {}",
                index + 1
            );
        }
        let block = apply_private_replay(
            &self.tree,
            AppliedBlock {
                output,
                record: record.clone(),
            },
        )?;
        self.blocks
            .push((block.record, block.tree, block.output.header.hash()));
        Ok(block.output)
    }
    pub(super) fn export(
        self,
        storage: &Storage,
        genesis: B256,
        dest: &Path,
        worker: Option<VerifiedWorker>,
    ) -> Result<()> {
        ensure!(
            dest.is_absolute() && !dest.try_exists()?,
            "specify a new absolute output directory"
        );
        let height = self.spends.len() as u64 + u64::from(!self.service.is_empty());
        ensure!(
            height > 0 && self.blocks.len() as u64 == height,
            "expected both accepted private blocks"
        );
        let blocks: Vec<_> = self
            .blocks
            .iter()
            .map(|(replay_record, tree_data, _)| NativeBatchBlock {
                replay_record,
                tree_data: Some(tree_data),
            })
            .collect();
        let (genesis_root, genesis_leaves) = self.tree.root_info(0)?.context("missing genesis")?;
        let previous = genesis_batch_from_header(genesis, genesis_root, genesis_leaves);
        let run = generate_syscoin_poda_batch_run(&blocks, storage, self.tree.clone())?;
        let (batch, publication) = run.seal_syscoin_poda_batch(
            &previous,
            1,
            1..=height,
            &self.blocks[0].0.protocol_version,
            CHAIN,
            PRIVATE_SETTLEMENT,
        )?;
        ensure!(
            run.number_of_layer1_txs == 0
                && run.number_of_layer2_txs == height
                && !run.prover_input.is_empty(),
            "native batch omitted a private spend"
        );
        ensure!(
            batch.upgrade_tx_hash == self.service.first().map(|tx| *tx.hash()),
            "guest upgrade digest differs from registration"
        );
        let (last, final_tree, last_hash) = self.blocks.last().context("missing final block")?;
        let history = last
            .block_context
            .block_hashes
            .0
            .iter()
            .skip(1)
            .map(|h| B256::from(h.to_be_bytes::<32>()))
            .chain([*last_hash]);
        ensure!(
            chain_state_commitment(
                final_tree.output.root_hash,
                final_tree.output.leaf_count,
                height,
                history,
                last.block_context.timestamp
            ) == run.new_state_commitment,
            "native batch state differs from the node's final accepted block"
        );
        let chain_config = B256::from(v33_chain_config(CHAIN)?.hash());
        let public_input = batch.guest_public_input(previous.state_commitment, chain_config);
        ensure!(
            public_input == run.batch_public_input_hash,
            "settlement public input mismatch"
        );
        let dir = dest.parent().context("missing output parent")?;
        let staging = tempfile::Builder::new()
            .prefix(".private-pig-")
            .tempdir_in(dir)?;
        let witness = staging.path().join("prover-input.json");
        write_worker_input(&witness, &run.prover_input)?;
        let mut hash = Sha256::new();
        std::io::copy(&mut File::open(witness)?, &mut hash)?;
        let statement = serde_json::json!({
            "scope": if self.registration.is_some() {"registered-private-batch"} else {"offline-private-batch"}, "registration":self.registration, "guest_source": locked_guest_revision()?,
            "genesis_block": genesis, "blocks": self.blocks.iter().map(|x| x.2).collect::<Vec<_>>(), "transaction_ids": self.spends.iter().map(|s| s.id).collect::<Vec<_>>(),
            "previous": previous, "batch": batch, "chain_config_hash": chain_config,
            "batch_output_hash": batch.v32_batch_output_hash(), "public_input": public_input,
            "worker_json_sha256": B256::from_slice(&hash.finalize()), "input_words": run.prover_input.len()
        });
        let poda = staging.path().join("poda");
        fs::create_dir(&poda)?;
        for chunk in publication.chunks() {
            let identifier = alloy::hex::encode(blake2::Blake2s256::digest(chunk));
            fs::write(poda.join(format!("{identifier}.bin")), chunk)?;
        }
        if let Some(mut worker) = worker {
            let jobs = staging.path().join("jobs");
            fs::create_dir(&jobs)?;
            worker.config.job_directory = jobs.canonicalize()?;
            zksync_os_server::batcher::export_job(
                &worker.config,
                worker.core_genesis,
                worker.diamond,
                &previous,
                &batch,
                public_input,
                &run.prover_input,
            )?;
        }
        let data = staging.path().join("statement.json");
        serde_json::to_writer_pretty(File::create_new(&data)?, &statement)?;
        File::open(data)?.sync_all()?;
        File::open(staging.path())?.sync_all()?;
        fs::rename(staging.path(), dest)?;
        File::open(dir)?.sync_all()?;
        println!(
            "PRIVATE_FRAME_PIG {public_input} {} words",
            run.prover_input.len()
        );
        Ok(())
    }
}
