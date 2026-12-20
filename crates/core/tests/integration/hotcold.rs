use std::{path::PathBuf, str::FromStr, sync::Arc};

use anyhow::Result;
use pretty_assertions::assert_eq;
use rstest::rstest;

use bytes::Bytes;
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, FileType, Id, IndexedIdsStatus,
    KeyOptions, ReadBackend, Repository, RepositoryBackends, RepositoryOptions, WriteBackend,
    repofile::{IndexId, SnapshotFile},
};
use rustic_testing::backend::in_memory_backend::InMemoryBackend;

use super::{TestSource, tar_gz_testdata};

#[rstest]
fn hot_cold(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    // Fixtures
    let source = tar_gz_testdata?;

    let be_hot = InMemoryBackend::new();
    let be_cold = InMemoryBackend::new_cold();
    let be_cold = Arc::new(be_cold);
    let be = RepositoryBackends::new(be_cold.clone(), Some(Arc::new(be_hot)));
    let options = RepositoryOptions::default();
    let repo = Repository::new(&options, &be)?;
    let key_opts = KeyOptions::default();
    let config_opts = &ConfigOptions::default();
    let creds = Credentials::password("test");
    let repo = repo
        .init(&creds, &key_opts, config_opts)?
        .to_indexed_ids()?;

    let paths = &source.path_list();

    // we use as_path to not depend on the actual tempdir
    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);

    // backup
    let snapshot = repo.backup(&opts, paths, SnapshotFile::default())?;

    // get all snapshots and check them
    let all_snapshots = repo.get_all_snapshots()?;
    assert_eq!(vec![snapshot], all_snapshots);
    repo.check(CheckOptions::default().read_data(true))?
        .is_ok()?;

    // remove keys, config and index files from hot repository
    for tpe in [FileType::Key, FileType::Config, FileType::Index] {
        for id in be.repo_hot().unwrap().list(tpe)? {
            be.repo_hot().unwrap().remove(tpe, &id, false)?;
        }
    }
    assert!(repo.check(CheckOptions::default())?.is_ok().is_err());

    // repo cannot be opened normally
    let repo = Repository::new(&options, &be)?;
    assert!(repo.open(&creds).is_err());

    // but with open_with_password_only_cold
    let repo = Repository::new(&options, &be)?;
    let repo = repo.open_only_cold(&Credentials::password("test"))?;

    // repair repository
    repo.init_hot()?;
    repo.repair_hotcold_except_packs(false)?;

    // now we should be able to open the repository again.
    let repo = Repository::new(&options, &be)?.open(&creds)?;

    // remove pack files from hot repository
    for id in be.repo_hot().unwrap().list(FileType::Pack)? {
        be.repo_hot().unwrap().remove(FileType::Pack, &id, true)?;
    }
    assert!(repo.check(CheckOptions::default())?.is_ok().is_err());

    // repair
    repo.repair_hotcold_packs(false)?;
    repo.check(CheckOptions::default())?.is_ok()?;

    // remove index files from cold repository
    for id in be_cold.list(FileType::Index)? {
        be_cold.remove(FileType::Index, &id, true)?;
    }
    assert!(repo.check(CheckOptions::default())?.is_ok().is_err());

    // repair
    repo.repair_hotcold_except_packs(false)?;
    repo.check(CheckOptions::default())?.is_ok()?;

    // remove tree pack files from cold repository
    for id in be.repo_hot().unwrap().list(FileType::Pack)? {
        be_cold.remove(FileType::Pack, &id, true)?;
    }
    assert!(repo.check(CheckOptions::default())?.is_ok().is_err());

    // repair
    repo.repair_hotcold_packs(false)?;
    repo.check(CheckOptions::default())?.is_ok()?;
    Ok(())
}

/// Regression test for the hot/cold content-verify reconciliation gap (exp102 F1).
///
/// A same-size corruption on the hot tier (torn write / bit-rot that preserves
/// the length) of a content-addressed repository file (here an Index file) whose
/// cold twin is intact was previously invisible to the hot/cold reconciliation:
/// the size+presence gate considered the hot file present and correctly sized,
/// so it was never re-copied and the damaged hot file survived. This test
/// corrupts a hot Index file in place (same id, same length, different bytes),
/// asserts the damaged hot tier is detected, repairs via
/// `repair_hotcold_except_packs`, and asserts the hot tier is refreshed from the
/// healthy cold tier so the file hashes to its id again.
///
/// (Pack files are intentionally NOT used here: a pack id is a *structural* hash
/// over the blob chunks plus encrypted header/trailer, not the hash of the whole
/// stored file, so a whole-file content hash cannot validate a pack. A
/// same-size-corrupt hot pack is detected by `check --read-data` but not
/// recovered by any existing repair path; see the gate in `get_missing_files`.)
#[rstest]
fn hotcold_same_size_hot_corruption_is_repaired(tar_gz_testdata: Result<TestSource>) -> Result<()> {
    let source = tar_gz_testdata?;

    // Arc-wrap BEFORE handing to RepositoryBackends so the repo shares this
    // exact backend instance (InMemoryBackend::clone deep-copies, so cloning
    // before Arc-wrapping would give the repo a separate, unobservable copy).
    let be_hot = Arc::new(InMemoryBackend::new());
    let be_cold = Arc::new(InMemoryBackend::new_cold());
    let be = RepositoryBackends::new(be_cold.clone(), Some(be_hot.clone()));
    let options = RepositoryOptions::default();
    let repo = Repository::new(&options, &be)?;
    let creds = Credentials::password("test");
    let repo = repo
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;

    let opts = BackupOptions::default().as_path(PathBuf::from_str("test")?);
    let _snapshot = repo.backup(&opts, &source.path_list(), SnapshotFile::default())?;
    repo.check(CheckOptions::default().read_data(true))?.is_ok()?;

    // pick an Index file present on BOTH tiers (content-addressed, on hot+cold)
    let Some(index_id) = find_index_on_both(&repo, &be_hot, &be_cold)? else {
        // no index file to test (degenerate); nothing to corrupt
        return Ok(());
    };

    // capture the healthy bytes from the HOT tier (always readable; the cold
    // tier would require warm-up), then corrupt the hot copy in place.
    let healthy = be_hot.read_full(FileType::Index, &index_id)?;
    let mut damaged = healthy.to_vec();
    let flip = damaged.len() / 2;
    damaged[flip] ^= 0xFF;
    assert_eq!(damaged.len(), healthy.len());
    be_hot.corrupt_object(FileType::Index, &index_id, Bytes::from(damaged))?;

    // the damaged hot file no longer hashes to its id -> content-verify flags it
    assert!(
        !hot_is_healthy(&be_hot, FileType::Index, &index_id)?,
        "same-size hot-tier corruption must break the content-addressed id"
    );

    // repair refreshes the damaged hot tier from the healthy cold tier
    repo.repair_hotcold_except_packs(false)?;

    // after repair the hot copy is byte-identical to the healthy copy again
    let repaired_hot = be_hot.read_full(FileType::Index, &index_id)?;
    assert_eq!(
        repaired_hot, healthy,
        "repair must refresh the damaged hot index file from the healthy cold twin"
    );
    assert!(
        hot_is_healthy(&be_hot, FileType::Index, &index_id)?,
        "repaired hot index file must hash to its id again"
    );
    Ok(())
}

/// Whether the bytes stored on the hot tier hash to the file's id
/// (content-addressed health check).
fn hot_is_healthy(be: &InMemoryBackend, file_type: FileType, id: &Id) -> Result<bool> {
    // rustic_core::crypto::hasher::hash is pub(crate); recompute via the same
    // sha256 the hasher uses to keep this test independent of internals.
    use sha2::{Digest, Sha256};
    let data = be.read_full(file_type, id)?;
    let digest = Sha256::digest(&data);
    Ok(id.to_hex().to_string() == hex::encode(digest))
}

/// Return the id of an Index file present on both the hot and cold tier, if any.
fn find_index_on_both(
    repo: &Repository<IndexedIdsStatus>,
    be_hot: &InMemoryBackend,
    be_cold: &InMemoryBackend,
) -> Result<Option<Id>> {
    let hot: Vec<Id> = be_hot
        .list_with_size(FileType::Index)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let cold: Vec<Id> = be_cold
        .list_with_size(FileType::Index)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    // prefer an index the repository actually references
    for index_id in repo.list::<IndexId>()? {
        let id: Id = *index_id;
        if hot.contains(&id) && cold.contains(&id) {
            return Ok(Some(id));
        }
    }
    Ok(hot.into_iter().find(|id| cold.contains(id)))
}

fn backends(hot_cold: bool) -> RepositoryBackends {
    if hot_cold {
        RepositoryBackends::new(
            Arc::new(InMemoryBackend::new_cold()),
            Some(Arc::new(InMemoryBackend::new())),
        )
    } else {
        RepositoryBackends::new(Arc::new(InMemoryBackend::new()), None)
    }
}

#[rstest]
fn init_with_config_from_other_repo(
    #[values(false, true)] source_hot_cold: bool,
    #[values(false, true)] target_hot_cold: bool,
) -> Result<()> {
    let options = RepositoryOptions::default();
    let key_opts = KeyOptions::default();
    let creds = Credentials::password("test");
    let source = Repository::new(&options, &backends(source_hot_cold))?.init(
        &creds,
        &key_opts,
        &ConfigOptions::default(),
    )?;

    // initialize the target with the config of the source, like `copy --init` does
    let mut config = source.config().clone();
    config.id = Id::random().into();
    let be = backends(target_hot_cold);
    let target = Repository::new(&options, &be)?.init_with_config(&creds, &key_opts, config)?;
    target.check(CheckOptions::default())?.is_ok()?;

    // the target can be opened again
    let target = Repository::new(&options, &be)?.open(&creds)?;
    target.check(CheckOptions::default())?.is_ok()?;
    Ok(())
}


