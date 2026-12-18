use anyhow::{Context, ensure};
use std::{fs, io::Write, path::Path};
use tokio::sync::Semaphore;

// Job directories are immutable history. Only the active generation is work to pick.
pub(crate) struct DirectQueue {
    active: tempfile::TempDir,
    slots: Semaphore,
    _live: fs::File,
    _owner: fs::File,
}

impl DirectQueue {
    pub(crate) fn start(
        root: &Path,
        capacity: usize,
        qualification_sha256: alloy::primitives::B256,
    ) -> anyhow::Result<Self> {
        ensure!(
            root.canonicalize()? == root && root.is_dir(),
            "invalid GKR spool"
        );
        ensure!(
            (1..=256).contains(&capacity),
            "direct job window must be in 1..=256"
        );
        let owner = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(".owner"))?;
        owner.try_lock().context("GKR spool already in use")?;
        let active = tempfile::Builder::new()
            .prefix(".active-")
            .tempdir_in(root)?;
        let mut live = fs::File::create_new(active.path().join(".live"))?;
        // The publisher looks up results by the complete qualification as well as the job.
        // Publish the pin on the locked inode before workers can observe this generation.
        live.write_all(alloy::hex::encode(qualification_sha256).as_bytes())?;
        live.try_lock()?;
        let name = active.path().file_name().unwrap().as_encoded_bytes();
        super::direct_poda::persist(&root.join("active"), name, true)?;
        Ok(Self {
            active,
            slots: Semaphore::new(capacity),
            _live: live,
            _owner: owner,
        })
    }

    pub(super) async fn announce(&self, job: &Path) -> anyhow::Result<String> {
        let permit = self.slots.acquire().await?;
        let name = job
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid GKR job name")?;
        let digest = super::direct_gkr::file_digest(&job.join("manifest.json"))?;
        super::direct_poda::persist(
            &self.active.path().join(name),
            alloy::hex::encode(digest).as_bytes(),
            false,
        )?;
        permit.forget();
        Ok(name.to_owned())
    }

    fn marker(&self, name: &str) -> anyhow::Result<std::path::PathBuf> {
        ensure!(
            Path::new(name).file_name().is_some_and(|n| n == name),
            "invalid GKR job name"
        );
        Ok(self.active.path().join(name))
    }

    pub(crate) fn assignment(&self, name: &str) -> anyhow::Result<alloy::primitives::B256> {
        Ok(fs::read_to_string(self.marker(name)?)?.parse()?)
    }

    pub(crate) fn complete(&self, name: &str) -> anyhow::Result<()> {
        fs::remove_file(self.marker(name)?)?;
        self.slots.add_permits(1);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::B256;

    #[tokio::test]
    async fn replay_selects_a_fresh_window_and_completion_releases_one_slot() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let queue = DirectQueue::start(&root, 2, B256::repeat_byte(0xab))?;
        assert!(DirectQueue::start(&root, 2, B256::repeat_byte(0xab)).is_err());
        let active = root.join(fs::read_to_string(root.join("active"))?);
        assert_eq!(fs::read_to_string(active.join(".live"))?, "ab".repeat(32));
        for name in ["a", "b", "c"] {
            fs::create_dir(root.join(name))?;
            fs::write(root.join(name).join("manifest.json"), b"abc")?;
        }
        queue.announce(&root.join("a")).await?;
        queue.announce(&root.join("b")).await?;
        assert_eq!(
            fs::read_to_string(active.join("a"))?,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            queue.assignment("a")?,
            super::super::direct_gkr::file_digest(&root.join("a/manifest.json"))?
        );
        let third = root.join("c");
        let next = queue.announce(&third);
        tokio::pin!(next);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut next)
                .await
                .is_err()
        );
        queue.complete("a")?;
        assert!(queue.complete("a").is_err());
        assert_eq!(next.await?, "c");
        assert!(queue.slots.try_acquire().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn old_files_are_not_work_after_restart() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let queue = DirectQueue::start(&root, 1, B256::repeat_byte(0x11))?;
        let first = queue.active.path().to_owned();
        drop(queue);
        let queue = DirectQueue::start(&root, 1, B256::repeat_byte(0x22))?;
        assert_ne!(first, queue.active.path());
        assert_eq!(
            fs::read_to_string(queue.active.path().join(".live"))?,
            "22".repeat(32)
        );
        assert_eq!(queue.active.path().read_dir()?.count(), 1);
        Ok(())
    }
}
