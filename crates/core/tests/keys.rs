#![allow(missing_docs)]
use std::{fs::File, io::Read, sync::Arc};

use anyhow::Result;
use rstest::rstest;
use rustic_core::{
    ConfigOptions, Credentials, FileType, Id, KeyOptions, ReadBackend, Repository,
    RepositoryBackends, RepositoryOptions, WriteBackend,
};
use rustic_testing::backend::in_memory_backend::InMemoryBackend;
use sha2::{Digest, Sha256};

#[rstest]
#[case("test", true)]
#[case("test2", true)]
#[case("wrong", false)]
fn test_working_keys_passes(#[case] password: &str, #[case] should_work: bool) -> Result<()> {
    let be = InMemoryBackend::new();
    add_to_be(&be, FileType::Config, "tests/fixtures/config")?;
    add_to_be(&be, FileType::Key, "tests/fixtures/key1")?;
    add_to_be(&be, FileType::Key, "tests/fixtures/key2")?;

    let be = RepositoryBackends::new(Arc::new(be), None);
    let options = RepositoryOptions::default();
    let credentials = Credentials::password(password);
    let repo = Repository::new(&options, &be)?;
    if should_work {
        assert!(repo.open(&credentials).is_ok());
    } else {
        assert!(
            repo.open(&credentials)
                .is_err_and(|err| err.is_incorrect_password())
        );
    }
    Ok(())
}

#[test]
// using an invalid keyfile: Here the data in the keyfile is not valid
fn test_keys_failing_passes() -> Result<()> {
    let be = InMemoryBackend::new();
    add_to_be(&be, FileType::Config, "tests/fixtures/config")?;
    add_to_be(&be, FileType::Key, "tests/fixtures/key-failing")?;

    let be = RepositoryBackends::new(Arc::new(be), None);
    let options = RepositoryOptions::default();
    let repo = Repository::new(&options, &be)?;
    assert!(
        repo.open(&Credentials::password("test"))
            .is_err_and(|err| !err.is_incorrect_password())
    );
    Ok(())
}

#[rstest]
#[case::zero_n(0, 8, 6)]
#[case::excessive_memory(1 << 31, 8, 1)]
#[case::excessive_work(1 << 15, 8, 1 << 20)]
// using a keyfile with invalid or excessive scrypt parameters: The key must be rejected
// before running scrypt instead of panicking, aborting on allocation failure or running for hours
fn test_keys_with_excessive_scrypt_params_fail(
    #[case] n: u32,
    #[case] r: u32,
    #[case] p: u32,
) -> Result<()> {
    let mut key: serde_json::Value =
        serde_json::from_slice(&std::fs::read("tests/fixtures/key1")?)?;
    key["N"] = n.into();
    key["r"] = r.into();
    key["p"] = p.into();

    let be = InMemoryBackend::new();
    add_to_be(&be, FileType::Config, "tests/fixtures/config")?;
    add_bytes_to_be(&be, FileType::Key, serde_json::to_vec(&key)?)?;

    let be = RepositoryBackends::new(Arc::new(be), None);
    let options = RepositoryOptions::default();
    let repo = Repository::new(&options, &be)?;
    assert!(
        repo.open(&Credentials::password("test"))
            .is_err_and(|err| !err.is_incorrect_password())
    );
    Ok(())
}

fn add_to_be(be: &impl WriteBackend, tpe: FileType, file: &str) -> Result<()> {
    let mut bytes = Vec::new();
    _ = File::open(file)?.read_to_end(&mut bytes)?;
    add_bytes_to_be(be, tpe, bytes)
}

fn add_bytes_to_be(be: &impl WriteBackend, tpe: FileType, bytes: Vec<u8>) -> Result<()> {
    let id = Id::new(Sha256::digest(&bytes).into());
    be.write_bytes(tpe, &id, true, bytes.into())?;
    Ok(())
}

#[test]
// A stray key file from an interrupted `init` unwraps with the correct password but
// wraps a different master key; `open` must skip it and find the key that decrypts
// the config (rustic_core#684). Two independent inits with the same password give
// two valid key files; the in-memory backend lists keys by id, so planting the
// smaller-id key file into the larger-id repo makes the stray sort first
// deterministically - that is the order under which the old code failed with C001
// despite the correct password. (An earlier harvest-until-first-sort loop had a
// ~1% flake: P(no draw sorts first in K) = 1/(K+1).)
fn test_stray_key_listed_first_is_skipped() -> Result<()> {
    let options = RepositoryOptions::default();
    let be_a = Arc::new(InMemoryBackend::new());
    Repository::new(&options, &RepositoryBackends::new(be_a.clone(), None))?
        .init(
            &Credentials::password("test"),
            &KeyOptions::default(),
            &ConfigOptions::default(),
        )?;
    let id_a = be_a.list(FileType::Key)?[0];
    let be_b = Arc::new(InMemoryBackend::new());
    Repository::new(&options, &RepositoryBackends::new(be_b.clone(), None))?
        .init(
            &Credentials::password("test"),
            &KeyOptions::default(),
            &ConfigOptions::default(),
        )?;
    let id_b = be_b.list(FileType::Key)?[0];
    // stray = smaller id, planted into the repo whose real key has the larger id
    let (be_real, id_stray, src_be, src_id) = if id_a < id_b {
        (be_b, id_a, be_a, id_a)
    } else {
        (be_a, id_b, be_b, id_b)
    };
    be_real.write_bytes(
        FileType::Key,
        &id_stray,
        true,
        src_be.read_full(FileType::Key, &src_id)?.into(),
    )?;

    let backends = RepositoryBackends::new(be_real, None);
    let repo = Repository::new(&options, &backends)?;
    assert!(repo.open(&Credentials::password("test")).is_ok());
    assert!(Repository::new(&options, &backends)?
        .open(&Credentials::password("wrong"))
        .is_err_and(|err| err.is_incorrect_password()));
    Ok(())
}
