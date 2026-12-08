use alloy::primitives::{Address, B256};
use anyhow::{Context, ensure};
use base64::{engine::general_purpose::STANDARD, write::EncoderWriter};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use zksync_os_batch_types::PendingBatchInfo;
use zksync_os_contract_interface::models::StoredBatchInfo;

#[derive(Serialize)]
struct Job<'a> {
    schema: u8,
    core_genesis: B256,
    diamond: Address,
    guest_sha256: B256,
    public_input: B256,
    adapter: Address,
    adapter_code_hash: B256,
    verification_key_hash: B256,
    worker_json_sha256: B256,
    previous: &'a StoredBatchInfo,
    batch: &'a PendingBatchInfo,
}

fn json_file(path: &Path, value: &impl Serialize) -> anyhow::Result<()> {
    let mut writer = BufWriter::new(File::create_new(path)?);
    serde_json::to_writer(&mut writer, value)?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    Ok(())
}

pub fn write_worker_input(path: &Path, words: &[u32]) -> anyhow::Result<()> {
    // The Airbender CLI accepts standard padded base64 over little-endian words.
    // Stream it so large jobs do not allocate a second witness or encoded string.
    let mut out = BufWriter::new(File::create_new(path)?);
    out.write_all(br#"{"prover_input":""#)?;
    let mut encoder = EncoderWriter::new(&mut out, &STANDARD);
    let mut bytes = [0u8; 4096];
    for chunk in words.chunks(bytes.len() / 4) {
        for (slot, word) in bytes.chunks_exact_mut(4).zip(chunk) {
            slot.copy_from_slice(&word.to_le_bytes());
        }
        encoder.write_all(&bytes[..chunk.len() * 4])?;
    }
    encoder.finish()?;
    drop(encoder);
    out.write_all(br#""}"#)?;
    out.flush()?;
    out.get_ref().sync_all()?;
    Ok(())
}

fn file_digest(path: &Path) -> anyhow::Result<B256> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "expected a regular GKR job file"
    );
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(B256::from_slice(&hash.finalize()))
}

/// Workers see the manifest and witness together. A retry may reuse only the same job.
pub(super) fn export_job(
    config: &crate::config::DirectGkrWorkerConfig,
    core_genesis: B256,
    diamond: Address,
    previous: &StoredBatchInfo,
    batch: &PendingBatchInfo,
    public_input: B256,
    words: &[u32],
) -> anyhow::Result<PathBuf> {
    config.check_identity()?;
    ensure!(
        core_genesis != B256::ZERO && diamond != Address::ZERO,
        "missing direct GKR deployment identity"
    );
    ensure!(!words.is_empty(), "missing direct GKR witness");
    let root = &config.job_directory;
    ensure!(
        root.canonicalize()? == *root && root.is_dir(),
        "GKR jobs require an existing canonical directory"
    );
    let mut builder = tempfile::Builder::new();
    builder.prefix(".gkr-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let staging = builder.tempdir_in(root)?;
    let witness = staging.path().join("prover-input.json");
    write_worker_input(&witness, words)?;
    let input_digest = file_digest(&witness)?;
    let manifest = staging.path().join("manifest.json");
    json_file(
        &manifest,
        &Job {
            schema: 1,
            core_genesis,
            diamond,
            guest_sha256: config.guest_sha256,
            adapter: config.adapter,
            adapter_code_hash: config.adapter_code_hash,
            verification_key_hash: config.verification_key_hash,
            public_input,
            worker_json_sha256: input_digest,
            previous,
            batch,
        },
    )?;
    File::open(staging.path())?.sync_all()?;
    // An uncommitted batch can be resealed at the same height with a different statement.
    let dest = root.join(format!(
        "{core_genesis}-{}-{diamond}-{}-{public_input}",
        batch.sl_chain_id, batch.batch_number
    ));
    match fs::rename(staging.path(), &dest) {
        Ok(()) => (),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::AlreadyExists | ErrorKind::DirectoryNotEmpty
            ) =>
        {
            ensure!(
                fs::symlink_metadata(&dest)?.is_dir(),
                "invalid existing GKR job directory"
            );
            ensure!(
                file_digest(&dest.join("manifest.json"))? == file_digest(&manifest)?
                    && file_digest(&dest.join("prover-input.json"))? == input_digest,
                "existing GKR job differs from sealed batch"
            );
        }
        Err(e) => return Err(e).context("publish direct GKR worker job"),
    }
    File::open(root)?.sync_all()?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DirectGkrWorkerConfig;

    #[test]
    fn restart_reuses_only_identical_worker_jobs() {
        let previous: StoredBatchInfo = serde_json::from_str(include_str!(
            "../../examples/fixtures/registered_batch0.json"
        ))
        .unwrap();
        let batch: PendingBatchInfo = serde_json::from_str(include_str!(
            "../../examples/fixtures/registered_batch1.json"
        ))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = DirectGkrWorkerConfig {
            job_directory: dir.path().canonicalize().unwrap(),
            guest_sha256: B256::repeat_byte(1),
            adapter: Address::repeat_byte(2),
            adapter_code_hash: B256::repeat_byte(3),
            verification_key_hash: B256::repeat_byte(4),
        };
        let config_hash = B256::from(
            zksync_os_native_pig::v33_chain_config(batch.chain_id)
                .unwrap()
                .hash(),
        );
        let statement = batch.guest_public_input(previous.state_commitment, config_hash);
        let export = |config: &DirectGkrWorkerConfig, words: &[u32]| {
            export_job(
                config,
                B256::repeat_byte(9),
                Address::repeat_byte(10),
                &previous,
                &batch,
                statement,
                words,
            )
        };
        let words = [0, u32::MAX, 0x12345678, 42];
        let path = export(&config, &words).unwrap();
        assert_eq!(export(&config, &words).unwrap(), path);
        assert_eq!(
            std::fs::read(path.join("prover-input.json")).unwrap(),
            br#"{"prover_input":"AAAAAP////94VjQSKgAAAA=="}"#
        );
        let job: serde_json::Value =
            serde_json::from_reader(File::open(path.join("prover-input.json")).unwrap()).unwrap();
        use base64::Engine as _;
        let bytes = STANDARD
            .decode(job["prover_input"].as_str().unwrap())
            .unwrap();
        let (chunks, rest) = bytes.as_chunks::<4>();
        assert!(rest.is_empty());
        assert_eq!(
            chunks
                .iter()
                .map(|word| u32::from_le_bytes(*word))
                .collect::<Vec<_>>(),
            words
        );
        assert!(export(&config, &[0, 0]).is_err());
        assert!(
            export(
                &DirectGkrWorkerConfig {
                    verification_key_hash: !config.verification_key_hash,
                    ..config.clone()
                },
                &words
            )
            .is_err()
        );
        let mut resealed = batch.clone();
        resealed.commit_info.new_state_commitment = !batch.new_state_commitment;
        let new_statement = resealed.guest_public_input(previous.state_commitment, config_hash);
        assert_ne!(new_statement, statement);
        let new_path = export_job(
            &config,
            B256::repeat_byte(9),
            Address::repeat_byte(10),
            &previous,
            &resealed,
            new_statement,
            &[42],
        )
        .unwrap();
        assert_ne!(path, new_path);
        assert!(path.is_dir() && new_path.is_dir());
        std::fs::write(path.join("prover-input.json"), b"{}").unwrap();
        assert!(export(&config, &words).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
