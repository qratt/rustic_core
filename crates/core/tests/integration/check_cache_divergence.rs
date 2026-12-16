//! Regression: `check`'s cache-divergence verification must compare the cache
//! against the TRUE backend, not the cache-first `dbe()` stack.
//!
//! `check_cache_files` (commands/check.rs) received `repo.dbe()` =
//! DecryptBackend(CachedBackend(..)). For cacheable file types (Snapshot/Index,
//! `FileType::is_cacheable`) a cache hit returns the cached bytes without
//! touching the backend — the comparison was cache-vs-cache and could never
//! diverge (`CheckError::CacheMismatch` was unreachable for those types).
//! Backend damage to a cached snapshot/index file was therefore invisible to
//! `check` (warm cache: rc=0, "checking Snapshot in cache..." passing) —
//! exp25, 2026-12-12. The fix passes the backend stack WITHOUT the cache
//! layer (`Repository::raw_be`), so divergence is detected.

use std::{fs, sync::Arc};

use anyhow::Result;
use rstest::rstest;
use tempfile::tempdir;

use rustic_backend::LocalBackend;
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, KeyOptions, PathList,
    Repository, RepositoryBackends, RepositoryOptions, SnapshotOptions,
};

/// Distinct fixed-pattern filler. The test needs two distinct backed-up files;
/// pack-size heuristics are irrelevant here, so incompressible data is not needed.
fn filler(b: u8, n: usize) -> Vec<u8> {
    vec![b; n]
}

#[rstest]
fn test_check_detects_warm_cache_backend_divergence() -> Result<()> {
    let dir = tempdir()?;
    let repo_path = dir.path().join("repo");
    let backends = RepositoryBackends::new(
        Arc::new(LocalBackend::new(repo_path.to_str().unwrap(), None)?),
        None,
    );
    let options = RepositoryOptions::default().cache_dir(dir.path().join("cache"));
    let creds = Credentials::password("geheim");

    // --- two backups: the cache ends up holding healthy snapshot copies ---
    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;
    let src = tempdir()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;

    fs::write(src.path().join("a.bin"), filler(0xa5, 40_000))?;
    let _snap1 = repo.backup(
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

    // --- control: the healthy repo passes check (warm cache) ---
    let results = repo.check(CheckOptions::default())?;
    assert!(
        results.is_ok().is_ok(),
        "healthy repo must pass check, got: {results:?}"
    );

    // --- corrupt the NEWER snapshot file on the backend (id known from the
    // backup result); the client cache keeps its healthy copy ---
    let victim = repo_path.join("snapshots").join(snap2.id.to_hex().as_str());
    let mut data = fs::read(&victim)?;
    assert!(!data.is_empty(), "snapshot file is empty?");
    let idx = data.len() / 3;
    data[idx] ^= 0x01; // bitflip -> bytes differ from the cached copy
    fs::write(&victim, data)?;

    // --- check must flag the cache-vs-backend divergence (warm cache) ---
    let results = repo.check(CheckOptions::default())?;
    assert!(
        results.is_ok().is_err(),
        "check must detect backend divergence of a cached snapshot under a warm \
         cache; the divergence comparison was cache-vs-cache and stayed blind"
    );
    Ok(())
}