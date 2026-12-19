use std::{collections::BTreeMap, fs, sync::Arc};

use anyhow::Result;
use insta::{Settings, assert_ron_snapshot};
use rstest::rstest;
use tempfile::tempdir;

use rustic_backend::LocalBackend;
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, KeyOptions, LsOptions, PathList,
    RepairSnapshotsOptions, Repository, RepositoryBackends, RepositoryOptions, RusticResult,
    SnapshotOptions,
};

use crate::{insta_node_redaction, repo_from_fixture};

#[rstest]
// #[case("repo-data-missing.tar.gz")]
#[case("repo-index-missing-blob.tar.gz")]
fn test_repair_snapshots(#[case] repo_file: &str, insta_node_redaction: Settings) -> Result<()> {
    // unpack repo
    let dir = tempdir()?;
    let repo = repo_from_fixture(&dir, repo_file)?;

    let check_opts = CheckOptions::default().read_data(true);
    assert!(repo.check(check_opts)?.is_ok().is_err());

    let snapshots = repo.get_all_snapshots()?;
    let repo = repo.to_indexed()?;

    let opts = RepairSnapshotsOptions::default()
        .delete(true)
        .suffix(".repaired");
    repo.repair_snapshots(&opts, snapshots, false)?;

    // reread index
    let repo = repo.to_indexed()?;

    // check should now return no critical error anymore
    assert!(repo.check(check_opts)?.is_ok().is_ok());

    let node = repo.node_from_snapshot_path("latest:home/thinkpad/data", |_sn| true)?;
    let entries: BTreeMap<_, _> = repo
        .ls(&node, &LsOptions::default())?
        .collect::<RusticResult<_>>()?;

    insta_node_redaction.bind(|| {
        assert_ron_snapshot!("repair-snapshots", &entries);
    });

    Ok(())
}

/// G8 regression: `repair snapshots` must verify each snapshot's identity
/// against the RAW backend, not the cache-first `dbe()` stack. With a warm
/// cache, a damaged/substituted backend snapshot file was masked by the healthy
/// cached copy and `repair snapshots` reported a false all-clear ("snapshot …
/// is ok.", rc=0) from the *recovery* command. The fix reads the stored bytes
/// from `Repository::raw_be()` and rejects a hash mismatch, so the warm cache
/// can no longer hide backend damage. Mirrors the `check` cache-divergence fix
/// (fix/check-cache-verify-raw) and the load-path identity check
/// (fix/snapshot-id-verify).
#[rstest]
fn test_repair_snapshots_rejects_warm_cache_backend_damage() -> Result<()> {
    use rustic_core::repofile::SnapshotFile;
    let dir = tempdir()?;
    let repo_path = dir.path().join("repo");
    let backends = RepositoryBackends::new(
        Arc::new(LocalBackend::new(repo_path.to_str().unwrap(), None)?),
        None,
    );
    let options = RepositoryOptions::default().cache_dir(dir.path().join("cache"));
    let creds = Credentials::password("geheim");

    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;
    let src = tempdir()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;

    fs::write(src.path().join("a.bin"), vec![0xa5u8; 40_000])?;
    let _snap1 = repo.backup(
        &BackupOptions::default(),
        &paths,
        SnapshotOptions::default().to_snapshot()?,
    )?;
    let repo = repo.to_indexed_ids()?;
    fs::write(src.path().join("b.bin"), vec![0x5cu8; 40_000])?;
    let snap2 = repo.backup(
        &BackupOptions::default(),
        &paths,
        SnapshotOptions::default().to_snapshot()?,
    )?;
    let repo = repo.to_indexed_ids()?;

    // warm the cache: a read through dbe() populates it with healthy copies
    let _ = repo.get_snapshots(&[snap2.id.to_hex().as_str()])?;

    // control: the healthy repo passes repair snapshots
    let healthy = repo.get_snapshots(&[snap2.id.to_hex().as_str()])?;
    let repo = repo.to_indexed()?;
    repo.repair_snapshots(&RepairSnapshotsOptions::default(), healthy, true)?;

    // --- damage the backend snapshot file (bitflip); the cache keeps its
    // healthy copy ---
    let victim = repo_path.join("snapshots").join(snap2.id.to_hex().as_str());
    let mut data = fs::read(&victim)?;
    assert!(!data.is_empty(), "snapshot file is empty?");
    let idx = data.len() / 3;
    data[idx] ^= 0x01;
    fs::write(&victim, data)?;

    // --- repair snapshots must NOT report a false all-clear: it verifies the
    // stored bytes against the id via the raw backend and errors ---
    // get_snapshots itself may surface the damage (the load-path identity check
    // is a sibling fix); the G8 contract is about repair_snapshots' own raw-be
    // verification, so ensure the snapshot list carries the damaged id either way.
    let snaps = match repo.get_snapshots(&[snap2.id.to_hex().as_str()]) {
        Ok(s) => s,
        // load path already rejected it (sibling fix firing): build a minimal
        // SnapshotFile carrying the damaged id so repair_snapshots' raw-be
        // verification is what fires.
        Err(_) => vec![SnapshotFile {
            id: snap2.id,
            ..Default::default()
        }],
    };
    let res = repo.repair_snapshots(&RepairSnapshotsOptions::default(), snaps, true);
    assert!(
        res.is_err(),
        "repair snapshots must reject a backend-damaged snapshot under a warm \
         cache instead of reporting a false all-clear; got: {res:?}"
    );
    Ok(())
}
