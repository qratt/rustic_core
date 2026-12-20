use std::{path::PathBuf, str::FromStr};

use anyhow::Result;
use pretty_assertions::assert_eq;
use rstest::rstest;

use rustic_core::{BackupOptions, CheckOptions, CopySnapshot, repofile::SnapshotFile};

use super::{RepoOpen, TestSource, set_up_repo, tar_gz_testdata};

#[rstest]
fn test_copy(tar_gz_testdata: Result<TestSource>, set_up_repo: Result<RepoOpen>) -> Result<()> {
    // uncomment for logging output
    // SimpleLogger::init(log::LevelFilter::Debug, Config::default())?;

    // Fixtures
    let (source, repo) = (tar_gz_testdata?, set_up_repo?.to_indexed_ids()?);

    let paths = &source.path_list();

    // we use as_path to not depend on the actual tempdir
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);

    // first backup
    let snap = repo.backup(&opts, paths, SnapshotFile::default())?;

    // re-read index
    let repo = repo.to_indexed()?;

    let target = super::set_up_repo()?;
    let relevant_snaps = target.relevant_copy_snapshots(|_| true, std::slice::from_ref(&snap))?;
    assert_eq!(
        relevant_snaps,
        vec![CopySnapshot {
            sn: snap.clone(),
            relevant: true
        }]
    );

    let target = target.to_indexed_ids()?;
    repo.copy(&target, Some(&snap))?;
    let check_opts = CheckOptions::default();
    target.check(check_opts)?.is_ok()?;

    Ok(())
}

/// #28 / J4 regression: `copy` must dedup snapshots by **id** (identity), not by `time`.
///
/// `SnapshotFile`'s `Eq`/`Ord` compare `time` only (meant for grouping/sorting). `copy`'s
/// `relevant_snapshots` used to treat a source snapshot as "already in the destination" if any
/// destination snapshot shared its `time` — so a destination snapshot with the same timestamp
/// but different content/id made `copy` silently skip the source (its data never copied). The
/// dedup now keys on the snapshot id. This test builds a destination snapshot and a source
/// snapshot with the **same `time`** but different content (hence different id/tree), and
/// asserts the source is still `relevant` (would be `false` under the old time-equality dedup).
#[rstest]
fn test_copy_dedups_by_id_not_time(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use rustic_core::{PathList, repofile::RusticTime};

    // a fixed timestamp shared by both snapshots (UTC, so both repos agree regardless of TZ)
    let fixed = RusticTime::parse_utc("2020-01-01T00:00:00")?;

    // source repo + a snapshot at `fixed` with content "source"
    let source = set_up_repo?.to_indexed_ids()?;
    let src_dir = tempfile::tempdir()?;
    std::fs::write(src_dir.path().join("f.txt"), b"source content")?;
    let src_snap = SnapshotFile {
        time: fixed.clone(),
        ..SnapshotFile::default()
    };
    let src_opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let source_snap = source.backup(
        &src_opts,
        &PathList::from_iter(Some(src_dir.path().join("f.txt"))),
        src_snap,
    )?;
    let source = source.to_indexed()?; // `copy` needs IndexedFull on the source side

    // destination repo + a DIFFERENT snapshot at the SAME `fixed` time (content "dest")
    let dest = super::set_up_repo()?.to_indexed_ids()?;
    let dest_dir = tempfile::tempdir()?;
    std::fs::write(dest_dir.path().join("g.txt"), b"dest content different")?;
    let dest_snap = SnapshotFile {
        time: fixed,
        ..SnapshotFile::default()
    };
    let dest_opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let dest_snap = dest.backup(
        &dest_opts,
        &PathList::from_iter(Some(dest_dir.path().join("g.txt"))),
        dest_snap,
    )?;
    let dest = dest.to_indexed_ids()?;

    // sanity: same time, different id (different content => different content hash)
    assert_eq!(
        source_snap.time, dest_snap.time,
        "test setup: times must match"
    );
    assert_ne!(source_snap.id, dest_snap.id, "test setup: ids must differ");

    // the source snapshot must still be relevant (different id => not already copied),
    // even though the destination holds a snapshot at the same time. Under the old
    // time-equality dedup this was `false` (the source was silently skipped).
    let relevant = dest.relevant_copy_snapshots(|_| true, std::slice::from_ref(&source_snap))?;
    assert_eq!(relevant.len(), 1);
    assert!(
        relevant[0].relevant,
        "source snapshot with same time but different id must be relevant for copying \
         (dedup by id, not time)"
    );

    // end-to-end sanity: copy runs clean with the same-time dest snapshot present
    source.copy(&dest, [&source_snap])?;

    // NOTE: upstream `copy` stores snapshots with `clear_ids()` (id zeroed, re-hashed from
    // content on save), so the destination copy does not carry the source snapshot's id and
    // the source stays "relevant" afterwards - unchanged upstream behavior, out of scope here.

    Ok(())
}
