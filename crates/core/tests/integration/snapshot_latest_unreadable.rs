//! Regression: resolving "latest" must fail loud — not silently fall back to
//! an older snapshot (rc=0, newest backup omitted, WARN-only) — when the
//! latest snapshot file is unreadable.
//! See reports/2026-12-10-rustic-restore-latest-silent-fallback.md (E7, exp21).
//!
//! Deterministic construction: two backups (ids known from the backup return
//! values), then corrupt the NEWER snapshot file with a single bitflip (AEAD
//! failure on read). Before the fix `get_snapshot_from_str("latest")` silently
//! returned the OLDER snapshot; after the fix it errors. The older snapshot
//! stays directly addressable by id (control: corruption is isolated to the
//! latest snapshot; the id path does not go through the fixed code).

use std::{fs, sync::Arc};

use anyhow::Result;
use rstest::rstest;
use tempfile::tempdir;

use rustic_backend::LocalBackend;
use rustic_core::{
    BackupOptions, ConfigOptions, Credentials, KeyOptions, PathList, Repository,
    RepositoryBackends, RepositoryOptions, SnapshotOptions,
};

/// Distinct fixed-pattern filler. The test needs two distinct backed-up files;
/// pack-size heuristics are irrelevant here, so incompressible data is not needed.
fn filler(b: u8, n: usize) -> Vec<u8> {
    vec![b; n]
}

#[rstest]
fn test_latest_unreadable_fails_loud() -> Result<()> {
    let dir = tempdir()?;
    let repo_path = dir.path().join("repo");
    let backends = RepositoryBackends::new(
        Arc::new(LocalBackend::new(repo_path.to_str().unwrap(), None)?),
        None,
    );
    let options = RepositoryOptions::default().cache_dir(dir.path().join("cache"));
    let creds = Credentials::password("geheim");

    // --- two backups, each adding a distinct file ---
    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;
    let src = tempdir()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;

    fs::write(src.path().join("a.bin"), filler(0xa5, 40_000))?;
    let snap1 = repo.backup(
        &BackupOptions::default(),
        &paths,
        SnapshotOptions::default().to_snapshot()?,
    )?;
    let repo = repo.to_indexed_ids()?;
    fs::write(src.path().join("b.bin"), filler(0x5c, 40_000))?;
    let snap2 = repo.backup(
        &BackupOptions::default(),
        &paths,
        SnapshotOptions::default().to_snapshot()?,
    )?;

    // --- corrupt the NEWER snapshot file (id known from the backup result) ---
    let victim = repo_path.join("snapshots").join(snap2.id.to_hex().as_str());
    let mut data = fs::read(&victim)?;
    assert!(!data.is_empty(), "snapshot file is empty?");
    let idx = data.len() / 3;
    data[idx] ^= 0x01; // bitflip -> AEAD failure on read
    fs::write(&victim, data)?;

    // --- drop the client cache: snapshot files ARE cached (FileType::Snapshot
    // is cacheable), so a warm cache would serve the healthy pre-corruption
    // copy and mask the damage. Cold cache is the scenario where the silent
    // fallback manifests (new machine, CI, cache eviction; exp21). ---
    let _ = fs::remove_dir_all(dir.path().join("cache"));

    // --- "latest" resolution must fail loud, not silently return the older snapshot ---
    let res = repo.get_snapshot_from_str("latest", |_| true);
    assert!(
        res.is_err(),
        "resolving latest must fail when the latest snapshot is unreadable, \
         not silently fall back to an older snapshot"
    );

    // --- control: the older snapshot is still directly addressable by id ---
    let older = repo.get_snapshot_from_str(snap1.id.to_hex().as_str(), |_| true)?;
    assert_eq!(older.id, snap1.id);
    Ok(())
}