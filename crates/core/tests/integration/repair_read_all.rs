//! Regression test: `repair index --read-all` must not destroy a repo with
//! dormant header-only damage (payload intact, index healthy). The pack's
//! index entry is kept when sizes match and only the header is unreadable;
//! torn packs (size mismatch) are still dropped.
//! See reports/2026-12-10-rustic-repair-read-all-destruction.md

use std::{fs, sync::Arc};

use anyhow::Result;
use rstest::rstest;
use tempfile::tempdir;

use rustic_backend::LocalBackend;
use rustic_core::{
    BackupOptions, CheckOptions, ConfigOptions, Credentials, KeyOptions, PathList,
    RepairIndexOptions, Repository, RepositoryBackends, RepositoryOptions, SnapshotOptions,
};

fn pseudo_random(len: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(len);
    let mut state = 0x1234_5678_9abc_def0u64;
    for _ in 0..len {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        data.push((state >> 33) as u8);
    }
    data
}

#[rstest]
fn test_repair_read_all_keeps_dormant_header_damage() -> Result<()> {
    let dir = tempdir()?;
    let repo_path = dir.path().join("repo");
    let be = LocalBackend::new(repo_path.to_str().unwrap(), None)?;
    let backends = RepositoryBackends::new(Arc::new(be), None);
    let options = RepositoryOptions::default().cache_dir(dir.path().join("cache"));
    let creds = Credentials::password("geheim");
    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?;

    let src = tempdir()?;
    fs::write(src.path().join("big.bin"), pseudo_random(40_000))?;
    let repo = repo.to_indexed_ids()?;
    let source = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;
    let snap = SnapshotOptions::default().to_snapshot()?;
    repo.backup(&BackupOptions::default(), &source, snap)?;

    // dormant header-only damage: flip the last 40 bytes (encrypted chunk
    // table + hlen field) of the LARGEST pack; payload untouched, sizes match
    let data_dir = repo_path.join("data");
    let mut largest: Option<(std::path::PathBuf, u64)> = None;
    for sub in fs::read_dir(&data_dir)? {
        let sub = sub?;
        if !sub.file_type()?.is_dir() {
            continue;
        }
        for f in fs::read_dir(sub.path())? {
            let f = f?;
            let len = f.metadata()?.len();
            if largest.as_ref().is_none_or(|(_, l)| len > *l) {
                largest = Some((f.path(), len));
            }
        }
    }
    let (pack, _len) = largest.expect("no packs found");
    let mut data = fs::read(&pack)?;
    for b in data.iter_mut().rev().take(40) {
        *b ^= 0xA5;
    }
    fs::write(&pack, &data)?;

    // cold cache: the backup warmed cache entries; a warm cache would flag
    // CacheMismatch against the damaged backend file and mask the test signal
    fs::remove_dir_all(dir.path().join("cache"))?;

    // sanity: repo is dormant-healthy before the repair (default check passes)
    let repo = Repository::new(&options, &backends)?.open(&creds)?;
    assert!(
        repo.check(CheckOptions::default())?.is_ok().is_ok(),
        "repo should pass default check before repair"
    );

    // repair index --read-all: with the fix, the pack's index entry is KEPT
    // (sizes match, header unreadable) and the repo stays usable. Without the
    // fix the pack is dropped -> "blob ... missing in index" -> check fails.
    let repo = repo.to_indexed()?;
    repo.repair_index(&RepairIndexOptions::default().read_all(true), false)?;

    let repo = Repository::new(&options, &backends)?.open(&creds)?;
    let results = repo.check(CheckOptions::default())?;
    assert!(
        results.is_ok().is_ok(),
        "dormant header damage must survive repair --read-all (entry kept), got: {results:?}"
    );
    Ok(())
}
