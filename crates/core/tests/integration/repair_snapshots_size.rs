//! Regression for `rustic_core#700`: `repair snapshots` must persist file-size
//! corrections.
//!
//! Natural trigger, no corruption needed: a file whose `st_size` is 0 while
//! reading yields content (procfs files like `/proc/version`). Backup stores
//! `meta.size` from the walk-time stat and the content from the actual read,
//! so the tree carries size 0 with real blobs. `repair snapshots` notices
//! ("corrected file size"), but the correction was returned without a change
//! flag, so `modify_tree` never re-saved the tree: rc=0, "snapshot ... is ok.",
//! wrong size kept.
#![cfg(target_os = "linux")]
use std::{fs, path::Path, sync::Arc};

use anyhow::Result;
use tempfile::tempdir;

use rustic_backend::LocalBackend;
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, KeyOptions, PathList,
    RepairSnapshotsOptions, Repository, RepositoryBackends, RepositoryOptions, SnapshotOptions,
};

const PROC_FILE: &str = "/proc/version";

#[test]
fn test_repair_snapshots_persists_size_correction() -> Result<()> {
    if !Path::new(PROC_FILE).exists() {
        eprintln!("skipping: {PROC_FILE} not present");
        return Ok(());
    }
    let expected_size = fs::read(PROC_FILE)?.len() as u64;
    assert!(expected_size > 0, "{PROC_FILE} must have content");

    let dir = tempdir()?;
    let repo_path = dir.path().join("repo");
    let cache_path = dir.path().join("cache");
    let backends = RepositoryBackends::new(
        Arc::new(LocalBackend::new(repo_path.to_str().unwrap(), None)?),
        None,
    );
    let options = RepositoryOptions::default().cache_dir(cache_path);
    let creds = Credentials::password("geheim");

    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;
    let paths = PathList::from_iter(Some(Path::new(PROC_FILE).to_path_buf())).sanitize()?;
    let _snap = repo.backup(
        &BackupOptions::default(),
        &paths,
        SnapshotOptions::default().to_snapshot()?,
    )?;
    let repo = repo.to_indexed()?;

    // the mismatch is stored silently: node size 0 while content blobs exist
    let node = repo.node_from_snapshot_path("latest:proc/version", |_sn| true)?;
    assert_eq!(
        node.meta.size, 0,
        "backup is expected to store st_size (0) for {PROC_FILE}"
    );
    let results = repo.check(CheckOptions::default())?;
    assert!(
        results.is_ok().is_ok(),
        "check passes over the size mismatch: {results:?}"
    );

    // repair must persist the corrected size
    let snapshots = repo.get_all_snapshots()?;
    let opts = RepairSnapshotsOptions::default();
    repo.repair_snapshots(&opts, snapshots, false)?;
    let repo = repo.to_indexed()?;

    let node = repo.node_from_snapshot_path("latest:proc/version", |_sn| true)?;
    assert_eq!(
        node.meta.size, expected_size,
        "repair snapshots must persist the corrected file size (`rustic_core#700`)"
    );
    Ok(())
}
