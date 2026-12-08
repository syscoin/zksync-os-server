use super::canonical_genesis;
use alloy::primitives::{B256, b256};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::Path;
use zksync_os_genesis::{GenesisInput, GenesisState, build_genesis};
use zksync_os_merkle_tree::{MerkleTree, PatchSet, TreeBatchOutput, TreeEntry};
use zksync_os_server::batcher::util::{genesis_batch_from_header, load_genesis_stored_batch_info};
use zksync_os_types::ProtocolSemanticVersion;

fn commitment_tree(state: &GenesisState) -> Result<TreeBatchOutput> {
    let mut tree = MerkleTree::<PatchSet>::new(Default::default())?;
    let entries: Vec<_> = state
        .storage_logs
        .iter()
        .map(|&(key, value)| TreeEntry { key, value })
        .collect();
    tree.extend(&entries)
}

/// Produce the exact normal-node genesis input for a private registration, before any L1 transactions.
pub(super) async fn prepare(base: &Path, priced_path: &Path, output: &Path) -> Result<()> {
    ensure!(
        !output.try_exists()? && output.is_absolute(),
        "a new absolute destination is required"
    );
    let base_bytes = fs::read(base)?;
    let base_digest = B256::from_slice(&Sha256::digest(&base_bytes));
    ensure!(
        base_digest == b256!("a9c6c2a4b0dc4bc8b347ea8c821efb94aca4ac30102724f527b5601ef9a8b228"),
        "unknown v33.2 Era genesis"
    );
    let mut input: GenesisInput = serde_json::from_slice(&base_bytes)?;
    let version = ProtocolSemanticVersion::new(0, 33, 2);
    let original = build_genesis(&input, 31337, &version).await?;
    let original_tree = commitment_tree(&original)?;
    let original_batch = load_genesis_stored_batch_info(
        &original,
        original_tree.root_hash,
        original_tree.leaf_count,
    )
    .await?;
    let (overlay, _) = canonical_genesis(priced_path, false, true)?;
    // The factory is already installed in the official genesis. Require byte-for-byte identity for every shared entry.
    let entries: BTreeMap<_, _> = original.storage_logs.iter().copied().collect();
    for (key, value) in overlay.values {
        match entries.get(&key) {
            Some(old) => ensure!(
                old == &value,
                "private allocation would replace official storage at {key}"
            ),
            None => input.additional_storage_raw.push((key, value)),
        }
    }
    let images: BTreeMap<_, _> = original.preimages.iter().cloned().collect();
    for (key, value) in overlay.preimages {
        match images.get(&key) {
            Some(old) => ensure!(old == &value, "conflicting official preimage {key}"),
            None => input
                .additional_preimages
                .push((key, alloy::hex::encode(value))),
        }
    }
    // SystemContext slot zero is installed by the registered upgrade, never by this overlay.
    let state = build_genesis(&input, 31337, &version).await?;
    let updated = commitment_tree(&state)?;
    input.genesis_root =
        genesis_batch_from_header(state.header.hash(), updated.root_hash, updated.leaf_count)
            .state_commitment;
    let root = output.parent().context("no output parent")?;
    let scratch = tempfile::Builder::new()
        .prefix(".registration-genesis-")
        .tempdir_in(root)?;
    let file = scratch.path().join("genesis.json");
    serde_json::to_writer(File::create_new(&file)?, &input)?;
    let exact = fs::read(&file)?;
    let loaded = zksync_os_genesis::FileGenesisInputSource::new(file);
    let roundtrip = build_genesis(&loaded, 31337, &version).await?;
    let verified_tree = commitment_tree(&roundtrip)?;
    let batch = load_genesis_stored_batch_info(
        &roundtrip,
        verified_tree.root_hash,
        verified_tree.leaf_count,
    )
    .await?;
    ensure!(
        roundtrip.storage_logs == state.storage_logs
            && roundtrip.preimages == state.preimages
            && roundtrip.header == original.header,
        "normal genesis loader changed the private image"
    );
    let summary = serde_json::json!({
        "l2_chain_id":31337,"intended_settlement_chain_id":31338,"protocol_version":version,
        "era_genesis_sha256":base_digest,"original_stored_batch":original_batch,
        "genesis_sha256":B256::from_slice(&Sha256::digest(&exact)),"typed_genesis_header":roundtrip.header.inner(), "genesis_block_hash":roundtrip.header.hash(),
        "tree_root":verified_tree.root_hash, "tree_leaves":verified_tree.leaf_count,
        "stored_batch_hash":batch.hash(),"stored_batch":batch,"private_fixture_sha256":B256::from_slice(&Sha256::digest(fs::read(priced_path)?))
    });
    serde_json::to_writer_pretty(
        File::create_new(scratch.path().join("genesis-identity.json"))?,
        &summary,
    )?;
    fs::rename(scratch.path(), output)?;
    println!(
        "PRIVATE_REGISTRATION_GENESIS {} {}",
        input.genesis_root,
        batch.hash()
    );
    Ok(())
}
