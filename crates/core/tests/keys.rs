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
// the config (rustic_core#684). The in-memory backend lists keys by id, so harvest
// the stray until its id sorts before the real key's id: that is the order under
// which the old code failed with C001 despite the correct password.
fn test_stray_key_listed_first_is_skipped() -> Result<()> {
    let options = RepositoryOptions::default();
    let be_a = Arc::new(InMemoryBackend::new());
    let repo_a = Repository::new(&options, &RepositoryBackends::new(be_a.clone(), None))?
        .init(
            &Credentials::password("test"),
            &KeyOptions::default(),
            &ConfigOptions::default(),
        )?;
    drop(repo_a);
    let id_real = be_a.list(FileType::Key)?[0];

    let mut planted = false;
    for _ in 0..100 {
        let arc_b = Arc::new(InMemoryBackend::new());
        let _ = Repository::new(&options, &RepositoryBackends::new(arc_b.clone(), None))?
            .init(
                &Credentials::password("test"),
                &KeyOptions::default(),
                &ConfigOptions::default(),
            )?;
        let id = arc_b.list(FileType::Key)?[0];
        if id.to_hex().to_string() < id_real.to_hex().to_string() {
            be_a.write_bytes(
                FileType::Key,
                &id,
                true,
                arc_b.read_full(FileType::Key, &id)?.into(),
            )?;
            planted = true;
            break;
        }
    }
    assert!(planted, "no stray key id sorted first in 100 harvests");

    let backends = RepositoryBackends::new(be_a, None);
    let repo = Repository::new(&options, &backends)?;
    assert!(repo.open(&Credentials::password("test")).is_ok());
    assert!(Repository::new(&options, &backends)?
        .open(&Credentials::password("wrong"))
        .is_err_and(|err| err.is_incorrect_password()));
    Ok(())
}
