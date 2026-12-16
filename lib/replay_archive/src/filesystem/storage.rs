use crate::{ReplayArchiveStorage, ReplayArchiver, ReplayRecordArchiver, format_block_hash};
use alloy::primitives::{BlockHash, BlockNumber};
use anyhow::Context as _;
use async_trait::async_trait;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

/// File-system implementation of [`ReplayArchiveStorage`].
///
/// Objects are written to `<root>/<block_number>/<block_hash>`. A complete temporary file is
/// hard-linked to the final path so concurrent writers cannot overwrite each other and a crash
/// cannot leave a partial payload at the final key.
#[derive(Debug, Clone)]
pub struct FileSystemReplayArchiveStorage {
    root_path: PathBuf,
}

impl FileSystemReplayArchiveStorage {
    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    fn block_dir_path(&self, block_number: BlockNumber) -> PathBuf {
        self.root_path.join(block_number.to_string())
    }

    fn object_path(&self, block_number: BlockNumber, block_hash: BlockHash) -> PathBuf {
        self.block_dir_path(block_number)
            .join(format_block_hash(block_hash))
    }
}

// SYSCOIN: Containers sharing a mount can have identical PIDs. Reserve a fresh
// sibling exclusively, even when a previous writer left its partial file behind.
fn publish_object(path: &Path, object: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .expect("object file name")
        .to_string_lossy();
    let mut attempt = 0u64;
    let (partial, mut file) = loop {
        let sibling =
            path.with_file_name(format!("{name}.partial-{}-{attempt}", std::process::id()));
        match std::fs::File::create_new(&sibling) {
            Ok(file) => break (sibling, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
            Err(err) => return Err(err),
        }
    };
    let written = file.write_all(object);
    drop(file);
    let linked = written.and_then(|()| match std::fs::hard_link(&partial, path) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    });
    linked.and(std::fs::remove_file(partial))
}

#[async_trait]
impl ReplayArchiveStorage for FileSystemReplayArchiveStorage {
    type Config = PathBuf;

    async fn init(root_path: Self::Config, _writer_node_id: String) -> anyhow::Result<Self> {
        tokio::fs::create_dir_all(&root_path)
            .await
            .with_context(|| {
                format!(
                    "failed to create replay archive root {}",
                    root_path.display()
                )
            })?;
        Ok(Self { root_path })
    }

    async fn put_object_if_absent(
        &self,
        block_number: BlockNumber,
        block_hash: BlockHash,
        object: Vec<u8>,
    ) -> anyhow::Result<()> {
        let dir = self.block_dir_path(block_number);
        let path = self.object_path(block_number, block_hash);
        // Keep the blocking work and cleanup together if the caller stops waiting.
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&dir)?;
            publish_object(&path, &object)
        })
        .await
        .context("replay archive writer task failed")?
        .with_context(|| format!("failed to archive block #{block_number}, {block_hash}"))
    }

    async fn contains_object(
        &self,
        block_number: BlockNumber,
        block_hash: BlockHash,
    ) -> anyhow::Result<bool> {
        let object_path = self.object_path(block_number, block_hash);
        match tokio::fs::metadata(&object_path).await {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err).with_context(|| {
                format!(
                    "failed to read replay archive object metadata {}",
                    object_path.display()
                )
            }),
        }
    }
}

/// File-system replay archiver that stores plaintext JSON replay records.
#[derive(Debug, Clone)]
pub struct FileSystemReplayArchiver {
    inner: ReplayRecordArchiver<FileSystemReplayArchiveStorage>,
}

impl FileSystemReplayArchiver {
    pub fn new(storage: FileSystemReplayArchiveStorage) -> Self {
        Self {
            inner: ReplayRecordArchiver::new(storage),
        }
    }

    pub async fn init(root_path: PathBuf, writer_node_id: String) -> anyhow::Result<Self> {
        let storage = FileSystemReplayArchiveStorage::init(root_path, writer_node_id).await?;
        Ok(Self::new(storage))
    }
}

#[async_trait]
impl ReplayArchiver for FileSystemReplayArchiver {
    async fn ensure_replay_record(
        &self,
        block_hash: BlockHash,
        replay_record: zksync_os_storage_api::ReplayRecord,
    ) -> anyhow::Result<()> {
        self.inner
            .ensure_replay_record(block_hash, replay_record)
            .await
    }

    async fn contains_replay_record(
        &self,
        block_number: BlockNumber,
        block_hash: BlockHash,
    ) -> anyhow::Result<bool> {
        self.inner
            .contains_replay_record(block_number, block_hash)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_writer_retains_an_existing_partial() {
        let root = tempfile::tempdir().unwrap();
        let storage =
            FileSystemReplayArchiveStorage::init(root.path().to_path_buf(), "second".to_owned())
                .await
                .unwrap();
        let hash = BlockHash::with_last_byte(3);
        let path = storage.object_path(0, hash);
        std::fs::create_dir(storage.block_dir_path(0)).unwrap();
        // Two containers can have the same process ID and both begin with counter zero.
        let partial = path.with_file_name(format!(
            "{}.partial-{}-0",
            format_block_hash(hash),
            std::process::id()
        ));
        std::fs::write(&partial, b"other writer").unwrap();
        storage
            .put_object_if_absent(0, hash, b"complete".to_vec())
            .await
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"complete");
        assert_eq!(std::fs::read(partial).unwrap(), b"other writer");
    }
}
