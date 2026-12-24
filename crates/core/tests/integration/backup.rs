use std::{
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::Result;
use insta::Settings;
use pretty_assertions::assert_eq;
use rstest::rstest;

use rustic_core::{
    BackupOptions, CommandInput, Grouped, ParentOptions, PathList, SnapshotGroupCriterion,
    SnapshotOptions, StringList,
    repofile::{PackId, SnapshotFile},
};

use super::{
    RepoOpen, TestSource, assert_with_win, insta_node_redaction, insta_snapshotfile_redaction,
    set_up_repo, tar_gz_testdata,
};

#[rstest]
fn test_backup_with_tar_gz_passes(
    tar_gz_testdata: Result<TestSource>,
    set_up_repo: Result<RepoOpen>,
    insta_snapshotfile_redaction: Settings,
    insta_node_redaction: Settings,
) -> Result<()> {
    // uncomment for logging output
    // SimpleLogger::init(log::LevelFilter::Debug, Config::default())?;

    // Fixtures
    let (source, repo) = (tar_gz_testdata?, set_up_repo?.to_indexed_ids()?);

    let paths = &source.path_list();

    // we use as_path to not depend on the actual tempdir
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);

    // first backup
    let first_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;

    // We can also bind to scope ( https://docs.rs/insta/latest/insta/struct.Settings.html#method.bind_to_scope )
    // But I think that can get messy with a lot of tests, also checking which settings are currently applied
    // will be probably harder
    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-summary-first", &first_snapshot);
    });

    assert_eq!(first_snapshot.get_parents(), []);

    // tree of first backup
    // re-read index
    let repo = repo.to_indexed_ids()?;
    let tree = repo.node_from_path(first_snapshot.tree, Path::new("test/0/tests"))?;
    let tree: rustic_core::repofile::Tree = repo.get_tree(&tree.subtree.expect("Sub tree"))?;

    insta_node_redaction.bind(|| {
        assert_with_win("backup-tar-tree", tree);
    });

    // get all snapshots and check them
    let all_snapshots = repo.get_all_snapshots()?;
    assert_eq!(vec![first_snapshot.clone()], all_snapshots);
    // save list of pack files
    let packs1: Vec<PackId> = repo.list()?.collect();

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // second backup
    let second_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-summary-second", &second_snapshot);
    });

    assert_eq!(second_snapshot.get_parents(), &[first_snapshot.id]);
    assert_eq!(first_snapshot.tree, second_snapshot.tree);

    // pack files should be unchanged
    let packs2: Vec<_> = repo.list()?.collect();
    assert_eq!(packs1, packs2);

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // third backup with tags and explicitly given parent
    let snap = SnapshotOptions::default()
        .tags([StringList::from_str("a,b")?])
        .to_snapshot()?;
    let opts =
        opts.parent_opts(ParentOptions::default().parents(vec![second_snapshot.id.to_string()]));
    let third_snapshot = repo.backup(&opts, paths, snap)?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-summary-third", &third_snapshot);
    });
    assert_eq!(third_snapshot.get_parents(), &[second_snapshot.id]);
    assert_eq!(third_snapshot.tree, second_snapshot.tree);

    // get all snapshots and check them
    let mut all_snapshots = repo.get_all_snapshots()?;
    all_snapshots.sort_unstable();
    assert_eq!(
        vec![first_snapshot.clone(), second_snapshot, third_snapshot],
        all_snapshots
    );

    // pack files should be unchanged
    let packs2: Vec<_> = repo.list()?.collect();
    assert_eq!(packs1, packs2);
    let packs3: Vec<_> = repo.list()?.collect();
    assert_eq!(packs1, packs3);

    // Check if snapshots can be retrieved
    let mut ids: Vec<_> = all_snapshots.iter().map(|sn| sn.id.to_string()).collect();
    let snaps = repo.get_snapshots(&ids)?;
    assert_eq!(snaps, all_snapshots);

    // reverse order and add duplicate snapshot - test if update_snapshots works as expected
    all_snapshots.reverse();
    all_snapshots.push(first_snapshot.clone());
    ids.reverse();
    ids.push(first_snapshot.id.to_string());
    let snaps = repo.update_snapshots(snaps, &ids)?;
    assert_eq!(snaps, all_snapshots);

    // get snapshot group
    let group_by = SnapshotGroupCriterion::new().tags(true);
    let mut snapshots = repo.get_all_snapshots()?;

    // sort to get unique result
    snapshots.sort();

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win(
            "backup-tar-groups",
            Grouped::from_items(snapshots, group_by).groups,
        );
    });

    // filter snapshots by tag
    let filter = |snap: &SnapshotFile| snap.tags.contains("a");
    let snaps = repo.get_matching_snapshots(filter)?;
    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("backup-tar-matching-snaps", &snaps);
    });

    Ok(())
}

#[rstest]
fn test_backup_dry_run_with_tar_gz_passes(
    tar_gz_testdata: Result<TestSource>,
    set_up_repo: Result<RepoOpen>,
    insta_snapshotfile_redaction: Settings,
    insta_node_redaction: Settings,
) -> Result<()> {
    // Fixtures
    let (source, repo) = (tar_gz_testdata?, set_up_repo?.to_indexed_ids()?);

    let paths = &source.path_list();

    // we use as_path to not depend on the actual tempdir
    let opts = BackupOptions::default()
        .as_path(PathBuf::from_str("test")?)
        .dry_run(true);

    // dry-run backup
    let snap_dry_run = repo.backup(&opts, paths, SnapshotFile::default())?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("dryrun-tar-summary-first", &snap_dry_run);
    });

    // check that repo is still empty
    let snaps = repo.get_all_snapshots()?;
    assert_eq!(snaps.len(), 0);
    assert_eq!(repo.list::<PackId>()?.count(), 0);
    assert_eq!(repo.list::<PackId>()?.count(), 0);

    // first real backup
    let opts = opts.dry_run(false);
    let first_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;
    assert_eq!(snap_dry_run.tree, first_snapshot.tree);
    let packs: Vec<_> = repo.list::<PackId>()?.collect();

    // tree of first backup
    // re-read index
    let repo = repo.to_indexed_ids()?;
    let tree = repo.node_from_path(first_snapshot.tree, Path::new("test/0/tests"))?;
    let tree = repo.get_tree(&tree.subtree.expect("Sub tree"))?;

    insta_node_redaction.bind(|| {
        assert_with_win("dryrun-tar-tree", tree);
    });

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // second dry-run backup
    let opts = opts.dry_run(true);
    let snap_dry_run = repo.backup(&opts, paths, SnapshotFile::default())?;

    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("dryrun-tar-summary-second", &snap_dry_run);
    });

    // check that no data has been added
    let snaps = repo.get_all_snapshots()?;
    assert_eq!(snaps, vec![first_snapshot]);
    let packs_dry_run: Vec<PackId> = repo.list()?.collect();
    assert_eq!(packs_dry_run, packs);

    // re-read index
    let repo = repo.to_indexed_ids()?;
    // second real backup
    let opts = opts.dry_run(false);
    let second_snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;
    assert_eq!(snap_dry_run.tree, second_snapshot.tree);
    Ok(())
}

#[rstest]
fn test_backup_stdin_command(
    set_up_repo: Result<RepoOpen>,
    insta_snapshotfile_redaction: Settings,
) -> Result<()> {
    // Fixtures
    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_string("-")?;

    let cmd: CommandInput = "echo test".parse()?;
    let opts = BackupOptions::default()
        .stdin_filename("test")
        .stdin_command(cmd);
    // backup data from cmd
    let snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;
    insta_snapshotfile_redaction.bind(|| {
        assert_with_win("stdin-command-summary", &snapshot);
    });

    // re-read index
    let repo = repo.to_indexed()?;

    // check content
    let node = repo.node_from_snapshot_path("latest:test", |_| true)?;
    let mut content = Vec::new();
    repo.dump(&node, &mut content)?;
    assert_eq!(content, b"test\n");
    Ok(())
}

#[cfg(not(any(windows, target_os = "openbsd")))]
#[rstest]
fn test_backup_excludes_xattr_entries(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::ffi::OsStr;
    use std::fs;

    use rustic_core::{
        LocalSourceFilterOptions, LsOptions, RusticResult,
        repofile::{Metadata, Node, NodeType},
    };

    if !xattr::SUPPORTED_PLATFORM {
        return Ok(());
    }

    let tmp = tempfile::tempdir()?;
    let base = tmp.path();

    fs::write(base.join("keep.txt"), "keep")?;
    fs::create_dir(base.join("keep-dir"))?;
    fs::write(base.join("keep-dir").join("nested.txt"), "nested")?;

    let exclude_file = base.join("exclude.txt");
    fs::write(&exclude_file, "excluded")?;
    xattr::set(&exclude_file, "user.rustic_test_exclude", b"")?;

    let exclude_dir = base.join("exclude-dir");
    fs::create_dir(&exclude_dir)?;
    fs::write(exclude_dir.join("nested.txt"), "nested-excluded")?;
    xattr::set(&exclude_dir, "user.rustic_test_exclude", b"")?;

    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_iter(Some(base.to_path_buf()));

    let filter_opts = LocalSourceFilterOptions::default()
        .exclude_if_xattr(vec!["user.rustic_test_exclude".to_string()]);
    let opts = BackupOptions::default()
        .as_path(PathBuf::from("test"))
        .ignore_filter_opts(filter_opts);

    let snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let repo = repo.to_indexed_ids()?;
    let mut root_node = Node::new_node(OsStr::new(""), NodeType::Dir, Metadata::default());
    root_node.subtree = Some(snapshot.tree);

    let mut paths: Vec<PathBuf> = repo
        .ls(&root_node, &LsOptions::default())?
        .collect::<RusticResult<Vec<_>>>()?
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    paths.sort();

    assert_with_win("backup-exclude-xattr", &paths);

    Ok(())
}

#[cfg(unix)]
#[rstest]
fn test_backup_unreadable_file_sets_error_count(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use std::fs::{self, File, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    fs::write(base.join("ok.txt"), "ok")?;
    let secret = base.join("secret.txt");
    fs::write(&secret, "secret")?;
    fs::set_permissions(&secret, Permissions::from_mode(0o000))?;

    if File::open(&secret).is_ok() {
        // e.g. running as root; mode bits are not enforced
        return Ok(());
    }

    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_iter(Some(base.to_path_buf()));
    let opts = BackupOptions::default().as_path(PathBuf::from("test"));
    let snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let summary = snapshot.summary.as_ref().expect("backup sets a summary");
    assert!(
        summary.error_count >= 1,
        "expected at least one source-file error, got {}",
        summary.error_count
    );
    assert_ne!(snapshot.id, SnapshotFile::default().id);
    assert!(summary.total_files_processed >= 1);

    let loaded = repo.get_snapshot_from_str(&snapshot.id.to_string(), |_| true)?;
    assert_eq!(
        loaded.summary.as_ref().map(|s| s.error_count),
        Some(summary.error_count),
        "error_count should be persisted in the snapshot file when non-zero"
    );

    Ok(())
}

/// #33 regression: exclude-if-present must FAIL CLOSED when the marker check errors.
///
/// The old implementation used `Path::exists()` on the marker, which cannot distinguish
/// "marker absent" from "marker stat failed" — a marker whose stat fails (e.g. a dangling
/// symlink marker, or a permission-denied parent) was treated as absent and the directory
/// was backed up (silent over-inclusion of data the user explicitly excluded). The fix
/// uses `symlink_metadata` and excludes the entry on any non-NotFound stat error.
///
/// Deterministic trigger: a dangling symlink used as the exclusion marker. `exists()`
/// follows the link and returns `false` (old: NOT excluded), while `symlink_metadata`
/// succeeds (the link itself is present) -> excluded.
#[cfg(unix)]
#[rstest]
fn test_backup_exclude_if_present_fails_closed(set_up_repo: Result<RepoOpen>) -> Result<()> {
    use rustic_core::{
        LocalSourceFilterOptions, LsOptions, RusticResult,
        repofile::{Metadata, Node, NodeType},
    };
    use std::ffi::OsStr;
    use std::fs;

    let tmp = tempfile::tempdir()?;
    let base = tmp.path();

    fs::write(base.join("keep.txt"), "keep")?;

    // a directory the user wants excluded, marked by a DANGLING SYMLINK marker
    let protected = base.join("protected");
    fs::create_dir(&protected)?;
    fs::write(protected.join("secret.txt"), "secret")?;
    std::os::unix::fs::symlink("/nonexistent/rustic-test-marker", protected.join(".marker"))?;

    let repo = set_up_repo?.to_indexed_ids()?;
    let paths = PathList::from_iter(Some(base.to_path_buf()));

    let filter_opts =
        LocalSourceFilterOptions::default().exclude_if_present(vec![".marker".to_string()]);
    let opts = BackupOptions::default()
        .as_path(PathBuf::from("test"))
        .ignore_filter_opts(filter_opts);

    let snapshot = repo.backup(&opts, &paths, SnapshotFile::default())?;

    let repo = repo.to_indexed_ids()?;
    let mut root_node = Node::new_node(OsStr::new(""), NodeType::Dir, Metadata::default());
    root_node.subtree = Some(snapshot.tree);

    let mut paths: Vec<PathBuf> = repo
        .ls(&root_node, &LsOptions::default())?
        .collect::<RusticResult<Vec<_>>>()?
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    paths.sort();

    assert!(
        !paths
            .iter()
            .any(|p| p.starts_with("protected") || p.to_string_lossy().contains("protected")),
        "directory marked by a (dangling-symlink) exclusion marker must be excluded \
         (fail-closed), got paths: {paths:?}"
    );
    assert!(
        paths
            .iter()
            .any(|p| p.to_string_lossy().ends_with("keep.txt")),
        "unmarked files must still be backed up, got paths: {paths:?}"
    );

    Ok(())
}

/// #33 regression (walker level): the exclude-if-present / exclude-if-xattr filters fail
/// CLOSED on a check error instead of warn-and-include.
///
/// Exercises `LocalSource::entries()` directly (no repo needed): a directory whose
/// exclusion-marker stat fails must not appear in the source entries. Uses a dangling
/// symlink marker (deterministic, no permissions/root needed): the old `exists()`-based
/// filter treated it as absent and INCLUDED the directory.
#[cfg(unix)]
#[rstest]
fn test_local_source_exclude_if_present_fails_closed() -> Result<()> {
    use rustic_core::{
        Excludes, LocalSource, LocalSourceFilterOptions, LocalSourceSaveOptions, ReadSource,
    };
    use std::fs;

    let tmp = tempfile::tempdir()?;
    let base = tmp.path();

    fs::write(base.join("keep.txt"), "keep")?;
    let protected = base.join("protected");
    fs::create_dir(&protected)?;
    fs::write(protected.join("secret.txt"), "secret")?;
    std::os::unix::fs::symlink("/nonexistent/rustic-test-marker", protected.join(".marker"))?;

    let filter_opts =
        LocalSourceFilterOptions::default().exclude_if_present(vec![".marker".to_string()]);
    let source = LocalSource::new(
        LocalSourceSaveOptions::default(),
        &Excludes::default(),
        &filter_opts,
        &[base.to_path_buf()],
    )?;

    let mut entries: Vec<PathBuf> = source
        .entries()
        .collect::<rustic_core::RusticResult<Vec<_>>>()?
        .into_iter()
        .map(|e| e.path)
        .collect();
    entries.sort();

    assert!(
        !entries
            .iter()
            .any(|p| p.starts_with(protected.join("secret.txt"))),
        "marker-checked directory must be excluded fail-closed, got: {entries:?}"
    );
    assert!(
        entries.iter().any(|p| p == &base.join("keep.txt")),
        "unmarked file must still be a source entry, got: {entries:?}"
    );

    Ok(())
}
