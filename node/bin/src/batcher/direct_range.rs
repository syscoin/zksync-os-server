use crate::config::DirectPodaRehearsalConfig;
use alloy::primitives::{Address, B256, keccak256};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Selection {
    first: u64,
    last: u64,
    opening: B256,
}

pub(super) fn path(
    deployment: &DirectPodaRehearsalConfig,
    chain: u64,
    diamond: Address,
    parent: B256,
) -> anyhow::Result<PathBuf> {
    let root = &deployment.publication_journal;
    ensure!(
        root.canonicalize()? == *root && root.is_dir(),
        "invalid Core publication journal"
    );
    // A different parent can legitimately start a new batch at the same height.
    Ok(root.join(format!(
        "batch-{}-{}-{chain}-{diamond}-{parent}.json",
        deployment.core_genesis_hash, deployment.settlement_chain_id
    )))
}

impl Selection {
    pub(super) fn load(path: &Path) -> anyhow::Result<Option<Self>> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let saved: Self = serde_json::from_slice(&bytes)?;
        ensure!(saved.first <= saved.last, "invalid saved PoDA block range");
        Ok(Some(saved))
    }

    pub(super) fn replay(&mut self, number: u64) -> anyhow::Result<bool> {
        ensure!(number == self.first, "unexpected block in saved PoDA range");
        if number == self.last {
            return Ok(true);
        }
        self.first += 1;
        Ok(false)
    }

    pub(super) fn pin(path: &Path, first: u64, last: u64, opening: &[u8]) -> anyhow::Result<()> {
        ensure!(first <= last, "invalid PoDA block range");
        let selected = Self {
            first,
            last,
            opening: keccak256(opening),
        };
        let root = path.parent().context("publication journal path")?;
        if let Some(saved) = Self::load(path)? {
            ensure!(saved == selected, "replayed PoDA range or opening changed");
            fs::File::open(root)?.sync_all()?;
            return Ok(());
        }
        let mut staged = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer(&mut staged, &selected)?;
        staged.as_file().sync_all()?;
        staged.persist_noclobber(path)?;
        fs::File::open(root)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_stops_at_selected_range_even_if_more_blocks_were_persisted() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("batch.json");
        assert!(Selection::load(&path)?.is_none());
        Selection::pin(&path, 12, 13, &[1])?;
        let mut saved = Selection::load(&path)?.unwrap();
        let mut persisted = 12..=17;
        for number in persisted.by_ref() {
            if saved.replay(number)? {
                break;
            }
        }
        assert_eq!(persisted.next(), Some(14));
        Selection::pin(&path, 12, 13, &[1])?;
        assert!(Selection::pin(&path, 12, 17, &[1]).is_err());
        assert!(Selection::pin(&path, 12, 13, &[2]).is_err());
        assert!(Selection::load(&path)?.unwrap().replay(13).is_err());
        fs::write(&path, b"{")?;
        assert!(Selection::pin(&path, 12, 13, &[1]).is_err());
        Ok(())
    }
}
