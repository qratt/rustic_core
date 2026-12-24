use std::collections::{BTreeMap, BTreeSet};

use log::{debug, info, warn};
use rayon::prelude::{IntoParallelIterator, ParallelIterator};

use crate::{
    ALL_FILE_TYPES, ErrorKind, FileType, Id, Progress, ReadBackend, Repository, RusticError,
    RusticResult, WriteBackend,
    backend::decrypt::DecryptReadBackend,
    repofile::{BlobType, IndexFile, PackId},
    repository::{Open, warm_up::warm_up_wait},
};

/// Repairs a hot/cold repository by copying missing files (except pack files) over from one to the other part.
pub(crate) fn repair_hotcold<S>(repo: &Repository<S>, dry_run: bool) -> RusticResult<()> {
    for file_type in ALL_FILE_TYPES {
        if file_type != FileType::Pack {
            correct_missing_files(repo, file_type, |_| true, dry_run)?;
        }
    }
    Ok(())
}

/// Repairs a hot/cold repository by copying missing tree packs over from one to the other part.
pub(crate) fn repair_hotcold_packs<S: Open>(
    repo: &Repository<S>,
    dry_run: bool,
) -> RusticResult<()> {
    let tree_packs = get_tree_packs(repo)?;
    correct_missing_files(
        repo,
        FileType::Pack,
        |id| tree_packs.contains(&PackId::from(*id)),
        dry_run,
    )
}

/// Copy relevant+missing files in a hot/cold repository from one to the other part.
pub(crate) fn correct_missing_files<S>(
    repo: &Repository<S>,
    file_type: FileType,
    is_relevant: impl Fn(&Id) -> bool,
    dry_run: bool,
) -> RusticResult<()> {
    let Some(repo_hot) = &repo.be_hot else {
        return Err(RusticError::new(
            ErrorKind::Repository,
            "Repository is no hot/cold repository.",
        ));
    };

    let (missing_hot, missing_hot_size, missing_cold, missing_cold_size) =
        get_missing_files(repo, file_type, is_relevant)?;

    // copy missing files from hot to cold repo
    if !missing_cold.is_empty() {
        if dry_run {
            info!(
                "would have copied {} hot {file_type:?} files to cold",
                missing_cold.len()
            );
            debug!("files: {missing_cold:?}");
        } else {
            let p = repo.progress_bytes(&format!("copying missing cold {file_type:?} files..."));
            p.set_length(missing_cold_size);
            copy(missing_cold, file_type, repo_hot, &repo.be_cold, &p)?;
            p.finish();
        }
    }

    if !missing_hot.is_empty() {
        if dry_run {
            info!(
                "would have copied {} cold {file_type:?} files to hot",
                missing_hot.len()
            );
            debug!("files: {missing_hot:?}");
        } else {
            warm_up_wait(repo, file_type, missing_hot.iter().copied())?;
            // copy missing files from cold to hot repo
            let p = repo.progress_bytes(&format!("copying missing hot {file_type:?} files..."));
            p.set_length(missing_hot_size);
            copy(missing_hot, file_type, &repo.be_cold, repo_hot, &p)?;
            p.finish();
        }
    }

    Ok(())
}

/// copy a list of files from one repository part to the other
fn copy(
    files: Vec<Id>,
    file_type: FileType,
    from: &impl ReadBackend,
    to: &impl WriteBackend,
    p: &Progress,
) -> RusticResult<()> {
    files.into_par_iter().try_for_each(|id| {
        let file = from.read_full(file_type, &id)?;
        let length = u64::try_from(file.len()).expect("file len should fit into u64");
        to.write_bytes(file_type, &id, false, file.into())?;
        p.inc(length);
        Ok(())
    })
}

/// Get all tree packs from within the repository
pub(crate) fn get_tree_packs<S: Open>(repo: &Repository<S>) -> RusticResult<BTreeSet<PackId>> {
    let p = repo.progress_counter("reading index...");
    let mut tree_packs = BTreeSet::new();
    for index in repo.dbe().stream_all::<IndexFile>(&p)? {
        let index = index?.1;
        for pack in index.all_packs() {
            let blob_type = pack.blob_type();
            if blob_type == BlobType::Tree {
                _ = tree_packs.insert(pack.id);
            }
        }
    }
    Ok(tree_packs)
}

/// Find missing files in the hot or cold part of a repository
///
/// # Returns
///
/// A tuble containing missing ids in the hot part; the corresponding total size; missing ids in the cold part; the corresponding total size.
pub(crate) fn get_missing_files<S>(
    repo: &Repository<S>,
    file_type: FileType,
    is_relevant: impl Fn(&Id) -> bool,
) -> RusticResult<(Vec<Id>, u64, Vec<Id>, u64)> {
    let Some(repo_hot) = &repo.be_hot else {
        return Err(RusticError::new(
            ErrorKind::Repository,
            "Repository is no hot/cold repository.",
        ));
    };

    let p = repo.progress_spinner(&format!("listing hot {file_type:?} files..."));
    let hot_files: BTreeMap<_, _> = repo_hot.list_with_size(file_type)?.into_iter().collect();
    p.finish();

    let p = repo.progress_spinner(&format!("listing cold {file_type:?} files..."));
    let cold_files: BTreeMap<_, _> = repo
        .be_cold
        .list_with_size(file_type)?
        .into_iter()
        .collect();
    p.finish();

    let mut mismatched: BTreeSet<Id> = BTreeSet::new();
    let common: BTreeSet<_> = hot_files
            .iter()
            .filter_map(|(id, size_hot)| match cold_files.get(id) {
                Some(size_cold) if size_cold == size_hot => Some(*id),
                Some(size_cold) => {
                    // neither copy is authoritative: repairing would overwrite
                    // one tier with the other's (possibly damaged) copy
                    warn!(
                        "sizes mismatch: type {file_type:?}, id: {id}, size hot: {size_hot}, size cold: {size_cold}. Skipping repair for this id (resolve manually)..."
                    );
                    _ = mismatched.insert(*id);
                    None
                }
                None => None,
            })
            .collect();

    let retain = |files: BTreeMap<_, _>| {
        let mut retain_size: u64 = 0;
        let only: Vec<_> = files
            .into_iter()
            .filter(|(id, _)| !common.contains(id) && !mismatched.contains(id) && is_relevant(id))
            .map(|(id, size)| {
                retain_size += u64::from(size);
                id
            })
            .collect();
        (only, retain_size)
    };

    let (cold_only, cold_only_size) = retain(cold_files);
    let (hot_only, hot_only_size) = retain(hot_files);
    Ok((cold_only, cold_only_size, hot_only, hot_only_size))
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            BytesList, ErrorKind, FileType, Id, RusticError,
            backend::{ReadBackend, RepositoryBackends, WriteBackend},
            commands::{backup::BackupOptions, config::ConfigOptions, key::KeyOptions},
            repofile::{
                IndexFile,
                snapshotfile::{PathList, SnapshotOptions},
            },
            repository::{Repository, RepositoryOptions, credentials::Credentials},
        },
        bytes::Bytes,
        enum_map::EnumMap,
        std::{
            collections::BTreeMap,
            fs,
            path::PathBuf,
            sync::{Arc, Mutex},
        },
        tempfile::tempdir,
    };

    /// Minimal in-crate test backend (mirrors the structural probe's: the
    /// lib's own test build compiles a second `rustic_core`, so no
    /// out-of-crate backend implements the traits under test here).
    #[derive(Debug)]
    struct MemBackend {
        map: Mutex<EnumMap<FileType, BTreeMap<Id, Bytes>>>,
    }

    impl Default for MemBackend {
        fn default() -> Self {
            Self {
                map: Mutex::new(EnumMap::from_fn(|_| BTreeMap::new())),
            }
        }
    }

    impl ReadBackend for MemBackend {
        fn location(&self) -> String {
            "mem".to_string()
        }

        fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
            Ok(self.map.lock().unwrap()[tpe]
                .iter()
                .map(|(id, b)| (*id, u32::try_from(b.len()).expect("size fits u32")))
                .collect())
        }

        fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
            self.map.lock().unwrap()[tpe]
                .get(id)
                .cloned()
                .ok_or_else(|| {
                    RusticError::new(
                        ErrorKind::Backend,
                        "Element tpe: {tpe}, id: {id} does not exist in backend",
                    )
                    .attach_context("tpe", tpe.to_string())
                    .attach_context("id", id.to_string())
                })
        }

        fn read_partial(
            &self,
            tpe: FileType,
            id: &Id,
            _cacheable: bool,
            offset: u32,
            length: u32,
        ) -> RusticResult<Bytes> {
            let full = self.read_full(tpe, id)?;
            Ok(full.slice(offset as usize..(offset + length) as usize))
        }

        fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
            format!("{}/{}", tpe.dirname(), id.to_hex().as_str())
        }
    }

    impl WriteBackend for MemBackend {
        fn create(&self) -> RusticResult<()> {
            Ok(())
        }

        fn write_bytes(
            &self,
            tpe: FileType,
            id: &Id,
            _cacheable: bool,
            content: BytesList,
        ) -> RusticResult<()> {
            let mut buf = Vec::new();
            for chunk in content.slice() {
                buf.extend_from_slice(chunk);
            }
            if self.map.lock().unwrap()[tpe]
                .insert(*id, Bytes::from(buf))
                .is_some()
            {
                return Err(
                    RusticError::new(ErrorKind::Backend, "ID `{id}` already exists.")
                        .attach_context("id", id.to_string()),
                );
            }
            Ok(())
        }

        fn remove(&self, tpe: FileType, id: &Id, _cacheable: bool) -> RusticResult<()> {
            if self.map.lock().unwrap()[tpe].remove(id).is_none() {
                return Err(
                    RusticError::new(ErrorKind::Backend, "ID `{id}` does not exist.")
                        .attach_context("id", id.to_string()),
                );
            }
            Ok(())
        }
    }

    /// A file present in both tiers with mismatched sizes must not be
    /// "repaired": the repair would copy one tier over the other and can
    /// overwrite the intact copy with the damaged one (silent loss).
    #[test]
    fn repair_hotcold_skips_size_mismatched_ids() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let cache = dir.path().join("cache");
        let hot = Arc::new(MemBackend::default());
        let cold = Arc::new(MemBackend::default());
        let backends = RepositoryBackends::new(cold.clone(), Some(hot.clone()));
        let options = RepositoryOptions::default().cache_dir(cache);
        let creds = Credentials::password("probe");
        let src = tempdir()?;
        fs::write(src.path().join("f.txt"), b"hotcold probe\n")?;
        let repo = Repository::new(&options, &backends)?
            .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        let paths = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;
        let _snap = repo.backup(
            &BackupOptions::default().as_path(PathBuf::from("root")),
            &paths,
            SnapshotOptions::default().to_snapshot()?,
        )?;
        let repo = repo.to_indexed()?;

        // tree packs live in both tiers; find one and damage the cold copy
        let p = repo.progress_counter("listing index...");
        let mut tree_pack: Option<PackId> = None;
        for index in repo.dbe().stream_all::<IndexFile>(&p)? {
            for pk in index?.1.all_packs() {
                if pk.blob_type() == BlobType::Tree {
                    tree_pack = Some(pk.id);
                    break;
                }
            }
        }
        let Some(tree_pack) = tree_pack else {
            anyhow::bail!("no tree pack in index");
        };
        let garbage = Bytes::from_static(b"torn");
        cold.remove(FileType::Pack, &tree_pack, false)?;
        cold.write_bytes(FileType::Pack, &tree_pack, false, garbage.clone().into())?;

        repair_hotcold_packs(&repo, false)?;

        // the intact hot copy must NOT have been copied over the damaged cold
        // copy (and vice versa): both tiers keep their pre-repair content
        assert_eq!(
            cold.read_full(FileType::Pack, &tree_pack)?,
            garbage,
            "repair overwrote the mismatched cold copy"
        );
        let hot_before = hot.read_full(FileType::Pack, &tree_pack)?;
        assert!(!hot_before.is_empty(), "hot copy vanished");
        Ok(())
    }
}
