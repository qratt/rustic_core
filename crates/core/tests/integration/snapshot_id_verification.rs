//! Regression: snapshot/index file identity must be verified on load.
//!
//! The file id is the hash of the stored (encrypted) bytes (`hash_write_full`,
//! backend/decrypt.rs), but it is not stored within the JSON ("The snapshot Id
//! (not stored within the JSON)", repofile/snapshotfile.rs) and the load path
//! stamped the requested id without verifying it (`SnapshotFile::from_backend`
//! -> `set_id`). A substituted/rolled-back snapshot file - valid AEAD content of
//! a different id - was therefore accepted silently at every entry point:
//! `check` passed, `repair snapshots` reported "is ok.", and `restore latest`
//! served the wrong snapshot's data with rc=0 (exp31, 2026-12-12; report
//! 2026-12-12-rustic-snapshot-id-unverified). restic verifies on every load
//! (`id != restic.Hash(buf)` -> `ErrInvalidData`, internal/repository/raw.go).
//! The fix verifies `hash(stored_bytes) == id` in `DecryptBackend::read_full`.

use std::{fs, sync::Arc};

use anyhow::Result;
use rstest::rstest;
use tempfile::tempdir;

use rustic_backend::LocalBackend;
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, KeyOptions, PathList, Repository,
    RepositoryBackends, RepositoryOptions, SnapshotOptions,
};

/// Distinct fixed-pattern filler. The test needs two distinct backed-up files;
/// pack-size heuristics are irrelevant here, so incompressible data is not needed.
fn filler(b: u8, n: usize) -> Vec<u8> {
    vec![b; n]
}

#[rstest]
fn test_substituted_snapshot_file_is_rejected() -> Result<()> {
    let dir = tempdir()?;
    let repo_path = dir.path().join("repo");
    let cache_path = dir.path().join("cache");
    let backends = RepositoryBackends::new(
        Arc::new(LocalBackend::new(repo_path.to_str().unwrap(), None)?),
        None,
    );
    let options = RepositoryOptions::default().cache_dir(cache_path.clone());
    let creds = Credentials::password("geheim");

    // --- two backups: snap1 (a.bin), snap2 (b.bin, the latest) ---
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

    // --- control: the healthy repo passes check ---
    let results = repo.check(CheckOptions::default())?;
    assert!(
        results.is_ok().is_ok(),
        "healthy repo must pass check, got: {results:?}"
    );

    // --- substitution: snap1's stored bytes under snap2's filename
    // (valid content, wrong identity) ---
    let s1_file = repo_path.join("snapshots").join(snap1.id.to_hex().as_str());
    let s2_file = repo_path.join("snapshots").join(snap2.id.to_hex().as_str());
    let s1_bytes = fs::read(&s1_file)?;
    assert!(!s1_bytes.is_empty(), "snapshot file is empty?");
    fs::write(&s2_file, s1_bytes)?;

    // --- cold cache: the warm cache holds the healthy snap2 copy and would
    // mask the substitution on the read path (cache-first, report 9); isolate
    // the backend read path this fix targets ---
    let _ = fs::remove_dir_all(&cache_path);

    // --- reading the substituted snapshot must fail loud ---
    let res = repo.get_snapshots(&[snap2.id.to_hex().as_str()]);
    assert!(
        res.is_err(),
        "substituted snapshot file (stored-bytes hash != id) must be rejected \
         on read; it was silently accepted and the wrong snapshot's data served"
    );

    // --- control: the intact snap1 still reads fine (the error is specific
    // to the substitution, not a general read failure) ---
    let res1 = repo.get_snapshots(&[snap1.id.to_hex().as_str()]);
    assert!(
        res1.is_ok(),
        "intact snapshot must still read, got: {res1:?}"
    );

    // --- end-to-end: check must fail (enumeration reads the substituted file) ---
    let check_res = repo.check(CheckOptions::default());
    assert!(
        check_res.is_err() || check_res.unwrap().is_ok().is_err(),
        "check must detect the substituted snapshot file"
    );
    Ok(())
}
/// Regression (warm-cache path, exp34 D1/D2): the cache dir is a second
/// substitution surface (write access only, no backend/key access). A poisoned
/// cache entry holding a same-size valid replay of a *different* snapshot must
/// be rejected on the cache-hit read path, not served as the requested
/// snapshot's data. The existing test above isolates the cold-cache (backend)
/// path by wiping the cache; this one keeps the cache WARM and poisons the
/// cached bytes, which is the path `DecryptBackend::read_full`'s identity check
/// must also cover (it sits above `CachedBackend`, so cache hits are verified).
#[rstest]
fn test_poisoned_warm_cache_entry_is_rejected() -> Result<()> {
    let dir = tempdir()?;
    let repo_path = dir.path().join("repo");
    let cache_path = dir.path().join("cache");
    let backends = RepositoryBackends::new(
        Arc::new(LocalBackend::new(repo_path.to_str().unwrap(), None)?),
        None,
    );
    let options = RepositoryOptions::default().cache_dir(cache_path.clone());
    let creds = Credentials::password("geheim");

    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;
    let src = tempdir()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;

    // snap1 (a.bin) then snap2 (b.bin, the latest). Backups write through the
    // cache, so both snapshots' encrypted bytes are cached.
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
    let repo = repo.to_indexed_ids()?;

    // control: healthy warm cache reads both snapshots fine
    assert!(repo.get_snapshots(&[snap1.id.to_hex().as_str()]).is_ok());
    assert!(repo.get_snapshots(&[snap2.id.to_hex().as_str()]).is_ok());

    // --- poison: overwrite snap2's *cached* bytes with snap1's cached bytes
    // (a same-size valid replay of a different snapshot; the backend copies are
    // untouched and healthy). Cache layout: <cache>/<repoid>/snapshots/<xx>/<id>
    // (Cache::path appends the repository id), so locate the entries by walking
    // the cache tree for each snapshot id's hex name.
    let find_cached = |id_hex: &str| -> Option<std::path::PathBuf> {
        fn walk(dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
            for entry in fs::read_dir(dir).ok()? {
                let path = entry.ok()?.path();
                if path.is_dir() {
                    if let Some(found) = walk(&path, name) {
                        return Some(found);
                    }
                } else if path.file_name().is_some_and(|n| n == name) {
                    return Some(path);
                }
            }
            None
        }
        walk(&cache_path, id_hex)
    };
    let cache_snap2 = find_cached(&snap2.id.to_hex());
    let cache_snap1 = find_cached(&snap1.id.to_hex());
    assert!(cache_snap2.is_some(), "snap2 cache entry must exist (warm)");
    assert!(cache_snap1.is_some(), "snap1 cache entry must exist (warm)");
    let snap1_cached = fs::read(cache_snap1.as_ref().unwrap())?;
    fs::write(cache_snap2.as_ref().unwrap(), &snap1_cached)?;

    // --- reading snap2 must now fail loud (cached hash != snap2 id), not serve
    // snap1's data. The backend still holds the healthy snap2, but the cache hit
    // is returned first and must be identity-checked.
    let res = repo.get_snapshots(&[snap2.id.to_hex().as_str()]);
    assert!(
        res.is_err(),
        "poisoned warm-cache entry (stored-bytes hash != id) must be rejected \
         on the cache-hit path; it was silently accepted and the wrong snapshot \
         served"
    );

    // --- control: snap1's own (unpoisoned) cache entry still reads fine
    let res1 = repo.get_snapshots(&[snap1.id.to_hex().as_str()]);
    assert!(
        res1.is_ok(),
        "unpoisoned snap1 must still read, got: {res1:?}"
    );
    Ok(())
}
