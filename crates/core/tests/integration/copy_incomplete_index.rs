//! Regression: `copy` must fail loud — not silently produce a corrupt,
//! unrestorable target (rc=0) — when the source index is incomplete, i.e. a
//! snapshot's tree references a blob that has no index entry.
//! See reports/2026-12-11-rustic-copy-silent-index-loss.md (exp23 S3).
//!
//! Deterministic construction: two backups, each writing its own consolidated
//! (incremental) index file. Deleting the OLDEST index file by mtime un-indexes
//! the first backup's data pack while the latest snapshot's tree stays indexed,
//! so the latest tree references a data blob with no index entry. Before the
//! fix `copy` silently dropped that blob (rc=0, unrestorable target); after the
//! fix it errors, pointing at `repair index`. The oldest-mtime index file is
//! reliably the first backup's (verified empirically, exp23 reproducer).

use std::{fs, sync::Arc, thread, time::Duration};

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
fn test_copy_incomplete_index_fails_loud() -> Result<()> {
    let dir = tempdir()?;
    let repo_path = dir.path().join("repo");
    let backends = RepositoryBackends::new(
        Arc::new(LocalBackend::new(repo_path.to_str().unwrap(), None)?),
        None,
    );
    let options = RepositoryOptions::default().cache_dir(dir.path().join("cache"));
    let creds = Credentials::password("geheim");

    // --- source: two backups, each adding a distinct file ---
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
    thread::sleep(Duration::from_millis(100)); // separate index-file mtimes
    let repo = repo.to_indexed_ids()?;
    fs::write(src.path().join("b.bin"), filler(0x5c, 40_000))?;
    let snap2 = repo.backup(
        &BackupOptions::default(),
        &paths,
        SnapshotOptions::default().to_snapshot()?,
    )?;

    // --- delete the OLDEST index file (bk1's): un-indexes a.bin, keeps bk2's tree ---
    let index_dir = repo_path.join("index");
    let mut idx: Vec<(std::time::SystemTime, std::path::PathBuf)> = fs::read_dir(&index_dir)?
        .filter_map(|e| {
            let e = e.ok()?;
            let m = e.metadata().ok()?.modified().ok()?;
            Some((m, e.path()))
        })
        .collect();
    assert!(!idx.is_empty(), "source repo has no index files");
    idx.sort_by_key(|(m, _)| *m);
    let oldest = idx[0].1.clone();
    fs::remove_file(&oldest)?;

    // --- reopen source so the in-memory index reflects the deletion (cold cache) ---
    let _ = fs::remove_dir_all(dir.path().join("cache"));
    let source = Repository::new(&options, &backends)?.open(&creds)?.to_indexed()?;

    // --- target: fresh repo (core copy does not check chunker parameters) ---
    let target_path = dir.path().join("target");
    let target_backends = RepositoryBackends::new(
        Arc::new(LocalBackend::new(target_path.to_str().unwrap(), None)?),
        None,
    );
    let target_options = RepositoryOptions::default().cache_dir(dir.path().join("cache_target"));
    let target = Repository::new(&target_options, &target_backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;

    // --- copy the LATEST snapshot (its tree references a.bin [now un-indexed] + b.bin) ---
    let res = source.copy(&target, std::slice::from_ref(&snap2));
    assert!(
        res.is_err(),
        "copy with an incomplete source index must fail loud, not silently produce a \
         corrupt target; got {res:?}"
    );

    // --- and no partial target was left behind: no snapshot was saved ---
    let snap_dir = target_path.join("snapshots");
    let saved = if snap_dir.exists() {
        fs::read_dir(&snap_dir)?.count()
    } else {
        0
    };
    assert_eq!(saved, 0, "failed copy must not save a snapshot to the target");
    Ok(())
}