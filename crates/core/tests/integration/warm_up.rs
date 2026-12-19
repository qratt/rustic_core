use std::{str::FromStr, sync::Arc};

use anyhow::Result;
use rstest::rstest;
use tempfile::tempdir;

use rustic_backend::LocalBackend;
use rustic_core::{
    BackupOptions, CommandInput, ConfigOptions, Credentials, KeyOptions, PathList, Repository,
    RepositoryBackends, RepositoryOptions, SnapshotOptions, repofile::PackId,
};

/// `warm_up_batch` is a user-settable config value passed to
/// `Iterator::chunks`. A value of `0` makes `chunks` panic (`assertion failed:
/// size != 0`), crashing every warm-up command that runs with a non-empty id
/// list. The fix rejects `0` with a clean `InvalidInput` error instead.
#[rstest]
fn test_warm_up_batch_zero_is_rejected_cleanly() -> Result<()> {
    let dir = tempdir()?;
    let repo_path = dir.path().join("repo");
    let backends = RepositoryBackends::new(
        Arc::new(LocalBackend::new(repo_path.to_str().unwrap(), None)?),
        None,
    );
    // a valid warm-up command (has a %ids placeholder) + batch size 0
    let warm_up_cmd = CommandInput::from_str("true %ids")?;
    let options = RepositoryOptions::default()
        .warm_up_command(warm_up_cmd)
        .warm_up_batch(0usize);
    let creds = Credentials::password("geheim");

    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;
    let src = tempdir()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;

    std::fs::write(src.path().join("a.bin"), vec![0xa5u8; 40_000])?;
    let _snap = repo.backup(
        &BackupOptions::default(),
        &paths,
        SnapshotOptions::default().to_snapshot()?,
    )?;
    let repo = repo.to_indexed_ids()?;

    // collect the pack ids so the id list is non-empty (the warm-up command only
    // runs when there is at least one id)
    let packs: Vec<PackId> = repo.list::<PackId>()?.collect();
    assert!(!packs.is_empty(), "expected at least one pack");

    // RED on main: `repo.warm_up(packs)` panics (`chunks(0)` assertion).
    // GREEN with the fix: returns Err(InvalidInput), no panic.
    let res = repo.warm_up(packs.into_iter());
    assert!(
        res.is_err(),
        "warm-up with batch size 0 must be rejected, not accepted/panicked"
    );
    let err = format!("{}", res.unwrap_err());
    assert!(
        err.contains("warm-up batch size must be greater than 0"),
        "expected a clean batch-size error, got: {err}"
    );

    Ok(())
}

/// Control: a non-zero batch size is accepted (the warm-up command runs).
#[rstest]
fn test_warm_up_batch_nonzero_runs() -> Result<()> {
    let dir = tempdir()?;
    let repo_path = dir.path().join("repo");
    let backends = RepositoryBackends::new(
        Arc::new(LocalBackend::new(repo_path.to_str().unwrap(), None)?),
        None,
    );
    // `true %ids` exits 0, so the warm-up command succeeds
    let warm_up_cmd = CommandInput::from_str("true %ids")?;
    let options = RepositoryOptions::default()
        .warm_up_command(warm_up_cmd)
        .warm_up_batch(1usize);
    let creds = Credentials::password("geheim");

    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;
    let src = tempdir()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;

    std::fs::write(src.path().join("a.bin"), vec![0x5cu8; 40_000])?;
    let _snap = repo.backup(
        &BackupOptions::default(),
        &paths,
        SnapshotOptions::default().to_snapshot()?,
    )?;
    let repo = repo.to_indexed_ids()?;

    let packs: Vec<PackId> = repo.list::<PackId>()?.collect();
    assert!(!packs.is_empty(), "expected at least one pack");

    // batch size 1 -> the warm-up command runs and succeeds
    let res = repo.warm_up(packs.into_iter());
    assert!(
        res.is_ok(),
        "warm-up with batch size 1 must succeed: {res:?}"
    );

    Ok(())
}
