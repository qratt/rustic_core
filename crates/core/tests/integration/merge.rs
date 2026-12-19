#![allow(missing_docs)]

use std::{ffi::OsStr, path::PathBuf, str::FromStr};

use anyhow::Result;
use rstest::rstest;

use rustic_core::{
    BackupOptions, LsOptions, PathList, RusticResult, last_modified_node,
    repofile::{Metadata, Node, NodeType, SnapshotFile},
};

use super::{RepoOpen, set_up_repo};

fn merged_names(repo: &Repository<IndexedIdsStatus>, snap: &SnapshotFile) -> Result<Vec<String>> {
    let mut root = Node::new_node(OsStr::new(""), NodeType::Dir, Metadata::default());
    root.subtree = Some(snap.tree);
    let mut names: Vec<String> = repo
        .ls(&root, &LsOptions::default())?
        .collect::<RusticResult<Vec<_>>>()?
        .into_iter()
        .map(|(p, _)| p.to_string_lossy().to_string())
        .collect();
    names.sort();
    Ok(names)
}

use rustic_core::IndexedIdsStatus;
use rustic_core::Repository;

/// `merge` must produce the **union** of the merged snapshots' trees, and the merged
/// snapshot must be resolvable as `latest` even though `merge` stamps it with the **max
/// input time** — an exact timestamp tie with its latest input (the tie the id
/// tie-break in `SnapshotFile`'s ordering resolves deterministically).
#[rstest]
fn test_merge_union_and_latest_resolution(set_up_repo: Result<RepoOpen>) -> Result<()> {
    let repo = set_up_repo?.to_indexed_ids()?;
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();

    // snapshot 1: only a.txt
    std::fs::write(base.join("a.txt"), b"aaa")?;
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let paths = PathList::from_iter(Some(base.to_path_buf()));
    let snap1 = repo.backup(&opts, &paths, SnapshotFile::default())?;

    // snapshot 2: only b.txt (a.txt removed) -> disjoint from snap1
    std::fs::remove_dir_all(base)?;
    std::fs::create_dir_all(base)?;
    std::fs::write(base.join("b.txt"), b"bbb")?;
    let repo = repo.to_indexed_ids()?;
    let snap2 = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let repo = repo.to_indexed_ids()?;
    let merged = repo.merge_snapshots(
        &[snap1.clone(), snap2.clone()],
        &last_modified_node,
        SnapshotFile::default(),
    )?;

    // 1. the merged tree is the union of both inputs
    let repo = repo.to_indexed_ids()?;
    let names = merged_names(&repo, &merged)?;
    assert!(
        names.iter().any(|n| n.ends_with("a.txt")),
        "merged tree must contain a.txt (from snap1), got: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.ends_with("b.txt")),
        "merged tree must contain b.txt (from snap2), got: {names:?}"
    );

    // 2. `merge` stamps the merged snapshot with the max input time -> an exact tie
    //    with the latest input (snap2). `latest` must resolve deterministically to
    //    the snapshot with the greatest id among all tied-at-max-time snapshots
    //    (the id tie-break), not flip with backend listing order.
    assert_eq!(
        merged.time, snap2.time,
        "merge must stamp the merged snapshot with the max input time"
    );
    let repo = repo.to_indexed_ids()?;
    let all = repo.get_all_snapshots()?;
    let max_time = all.iter().map(|sn| sn.time.clone()).max().unwrap();
    let mut tied: Vec<_> = all
        .iter()
        .filter(|sn| sn.time == max_time)
        .map(|sn| sn.id)
        .collect();
    tied.sort();
    tied.reverse(); // decreasing id order == the tie-break order
    let latest = repo.get_snapshot_from_str("latest", |_sn| true)?;
    assert_eq!(
        latest.id, tied[0],
        "latest must resolve to the greatest-id snapshot of the time tie, got {} vs expected {}",
        latest.id, tied[0]
    );

    // 3. latest~N walks the tie deterministically: latest~1 the second-greatest id,
    //    latest~2 the third (when the tie has three members).
    let repo = repo.to_indexed_ids()?;
    let latest_n1 = repo.get_snapshot_from_str("latest~1", |_sn| true)?;
    assert_eq!(
        latest_n1.id, tied[1],
        "latest~1 must be the second-greatest id of the tie"
    );
    if tied.len() > 2 {
        let repo = repo.to_indexed_ids()?;
        let latest_n2 = repo.get_snapshot_from_str("latest~2", |_sn| true)?;
        assert_eq!(
            latest_n2.id, tied[2],
            "latest~2 must be the third-greatest id"
        );
    }

    Ok(())
}
