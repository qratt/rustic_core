//! Regression test: a torn (shortened) tree pack must surface as clean check
//! errors — the tree-loader panic is contained, not a process hang/panic.
//! See notes/2026-12-10-torn-pack-finding.md (TreeStreamer deadlock).

use std::{fs, sync::Arc};

use anyhow::Result;
use rstest::rstest;
use tempfile::tempdir;

use rustic_backend::LocalBackend;
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, KeyOptions, PathList, Repository,
    RepositoryBackends, RepositoryOptions, SnapshotOptions,
};

#[rstest]
fn test_torn_tree_pack_check_contained() -> Result<()> {
    let dir = tempdir()?;
    let repo_path = dir.path().join("repo");
    let be = LocalBackend::new(repo_path.to_str().unwrap(), None)?;
    let backends = RepositoryBackends::new(Arc::new(be), None);
    let options = RepositoryOptions::default().cache_dir(dir.path().join("cache"));
    let creds = Credentials::password("geheim");
    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?;

    // backup a 40 KB file so the tree pack is clearly the smallest pack
    let src = tempdir()?;
    // pseudo-random (incompressible) data so the data pack is clearly larger
    // than the tree pack — the "smallest pack" heuristic then picks the tree pack
    let mut data = Vec::with_capacity(40_000);
    let mut state = 0x1234_5678_9abc_def0u64;
    for _ in 0..40_000 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        data.push((state >> 33) as u8);
    }
    fs::write(src.path().join("big.bin"), data)?;
    let repo = repo.to_indexed_ids()?;
    let source = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;
    let snap = SnapshotOptions::default().to_snapshot()?;
    repo.backup(&BackupOptions::default(), &source, snap)?;

    // cold cache at check time — the backup warmed the tree-pack cache entry,
    // which would serve the healthy copy and hide the tear (cache-interaction
    // matrix, notes/2026-12-10-torn-pack-finding.md)
    fs::remove_dir_all(dir.path().join("cache"))?;

    // tear the smallest pack (the tree pack) to half its size
    let data_dir = repo_path.join("data");
    let mut smallest: Option<(std::path::PathBuf, u64)> = None;
    for sub in fs::read_dir(&data_dir)? {
        let sub = sub?;
        if !sub.file_type()?.is_dir() {
            continue;
        }
        for f in fs::read_dir(sub.path())? {
            let f = f?;
            let len = f.metadata()?.len();
            if smallest.as_ref().is_none_or(|(_, l)| len < *l) {
                smallest = Some((f.path(), len));
            }
        }
    }
    let (pack, _len) = smallest.expect("no packs found");
    let data = fs::read(&pack)?;
    fs::write(&pack, &data[..data.len() / 2])?;

    // check must surface the damage as errors — the tree-loader panic is
    // contained (clean error propagation), not a hang or process panic.
    let results =
        Repository::new(&options, &backends)?.open(&creds)?.check(CheckOptions::default())?;
    assert!(
        results.is_ok().is_err(),
        "torn tree pack must produce check errors"
    );
    Ok(())
}
