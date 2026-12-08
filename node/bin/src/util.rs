use anyhow::{Context, ensure};
use flate2::read::GzDecoder;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path};

fn snapshot_root(path: &Path) -> anyhow::Result<&OsStr> {
    let mut components = path
        .components()
        .skip_while(|part| *part == Component::CurDir);
    let Some(Component::Normal(root)) = components.next() else {
        anyhow::bail!("expected a relative snapshot path with a top-level directory");
    };
    ensure!(
        components.all(|part| matches!(part, Component::Normal(_))),
        "invalid snapshot path"
    );
    Ok(root)
}

fn unpack_snapshot(reader: impl Read, dest: &Path) -> anyhow::Result<()> {
    ensure!(!dest.try_exists()?, "snapshot destination already exists");
    let parent = dest.parent().context("missing snapshot parent")?;
    let staging = tempfile::tempdir_in(parent)?;
    let mut root: Option<OsString> = None;
    for item in tar::Archive::new(reader).entries()? {
        let mut entry = item?;
        let path = entry.path()?.into_owned();
        let kind = entry.header().entry_type();
        // GNU tar can emit a leading './' directory entry.
        if path == Path::new(".") && kind.is_dir() {
            continue;
        }
        let name = snapshot_root(&path)?;
        ensure!(
            root.get_or_insert_with(|| name.to_owned()).as_os_str() == name,
            "multiple snapshot roots"
        );
        ensure!(
            kind.is_file() || kind.is_dir() || kind.is_hard_link(),
            "unsupported snapshot entry type"
        );
        if kind.is_hard_link() {
            let link = entry
                .link_name()?
                .context("missing snapshot hard link target")?;
            ensure!(
                snapshot_root(&link)? == name,
                "snapshot hard link uses a different root"
            );
        }
        // Keep the archive path intact so tar can validate parents and hard link targets.
        ensure!(
            entry.unpack_in(staging.path())?,
            "snapshot entry outside staging directory"
        );
    }
    let root = staging.path().join(root.context("empty snapshot")?);
    ensure!(
        fs::symlink_metadata(&root)?.is_dir(),
        "snapshot root must be a directory"
    );
    fs::rename(root, dest)?;
    Ok(())
}

/// Installs a plain or gzipped node snapshot under a fresh private data directory.
pub fn unpack_ephemeral_state(archive_path: &Path, dest: &Path) -> anyhow::Result<()> {
    let mut file = BufReader::new(fs::File::open(archive_path)?);
    if file.fill_buf()?.starts_with(&[0x1f, 0x8b]) {
        unpack_snapshot(GzDecoder::new(file), dest)?;
    } else {
        unpack_snapshot(file, dest)?;
    }
    tracing::info!(dest = %dest.display(), "Ephemeral state unpacked");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_a_complete_snapshot_with_an_internal_hard_link() {
        let tmp = tempfile::tempdir().unwrap();
        let mut tar = tar::Builder::new(Vec::new());
        let mut file = tar::Header::new_gnu();
        file.set_mode(0o600);
        file.set_size(4);
        tar.append_data(&mut file, "node/db/state", &b"data"[..])
            .unwrap();
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Link);
        link.set_mode(0o600);
        link.set_size(0);
        tar.append_link(&mut link, "node/db/copy", "node/db/state")
            .unwrap();
        let bytes = tar.into_inner().unwrap();
        let dest = tmp.path().join("database");
        unpack_snapshot(&bytes[..], &dest).unwrap();
        assert_eq!(fs::read(dest.join("db/copy")).unwrap(), b"data");
        assert!(unpack_snapshot(&bytes[..], &dest).is_err());
    }

    #[test]
    fn a_snapshot_needs_one_root_and_only_supported_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("database");
        for second in ["other/note", "node/alias"] {
            let mut tar = tar::Builder::new(Vec::new());
            let mut file = tar::Header::new_gnu();
            file.set_mode(0o600);
            file.set_size(0);
            tar.append_data(&mut file, "node/note", std::io::empty())
                .unwrap();
            if second == "node/alias" {
                file.set_entry_type(tar::EntryType::Symlink);
                tar.append_link(&mut file, second, "note").unwrap();
            } else {
                tar.append_data(&mut file, second, std::io::empty())
                    .unwrap();
            }
            assert!(unpack_snapshot(&tar.into_inner().unwrap()[..], &dest).is_err());
            assert!(!dest.exists());
        }
    }
}
