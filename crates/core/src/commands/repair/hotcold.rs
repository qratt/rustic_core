use std::collections::{BTreeMap, BTreeSet};

use log::{debug, info, warn};
use rayon::prelude::{IntoParallelIterator, ParallelIterator};

use crate::{
    ALL_FILE_TYPES, ErrorKind, FileType, Id, Progress, ReadBackend, Repository, RusticError,
    RusticResult, WriteBackend,
    backend::decrypt::DecryptReadBackend,
    crypto::hasher::hash,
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
/// A file counts as *missing* on one side when the other side has it but this
/// side does not, OR when the hot copy's bytes no longer hash to its id — a
/// same-size corruption on the hot tier (torn write / bit-rot) whose cold twin
/// is intact. A damaged hot file is reported as missing on the hot side so it is
/// re-copied from the durable cold tier; the healthy side is never overwritten.
///
/// All repository file types are content-addressed (the id is the hash of the
/// stored bytes), including pack files — a pack id hashes the whole stored pack
/// (its blob chunks plus the encrypted header/trailer tile the file exactly), so
/// a whole-file hash validates a pack too. Only the **hot** tier is verified
/// here; the cold tier is not read (it would require warm-up) and is the durable
/// source of truth.
///
/// # Returns
///
/// A tuple containing missing ids in the hot part; the corresponding total size; missing ids in the cold part; the corresponding total size.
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

    // Decide which common ids are healthy. ALL repository file types are
    // content-addressed: the id is the hash of the stored (encrypted) bytes.
    // For content-addressed types (Index, Key, Config, Snapshot — saved via
    // `save_file`/`hash_write_full`) and for pack files alike, a side whose
    // bytes hash to the id is healthy. (A pack id is the hash over the whole
    // stored pack — its blob chunks plus the encrypted header/trailer tile the
    // file exactly — so it equals the whole-file hash; verified empirically.) A
    // same-size corruption (torn write / bit-rot) breaks the hash and is
    // detected here; the damaged hot tier is refreshed from the durable cold
    // tier. This closes the gap where the old size+presence gate considered a
    // same-size-corrupt hot file present and healthy, so it was never re-copied.
    let p = repo.progress_spinner(&format!("verifying {file_type:?} files..."));
    let mut common = BTreeSet::new();
    let mut damaged_hot: Vec<Id> = Vec::new(); // hot damaged -> copy cold->hot
    for id in hot_files.keys() {
        if !cold_files.contains_key(id) || !is_relevant(id) {
            continue; // not in cold, or not relevant -> presence split below
        }
        if side_is_healthy(repo_hot, file_type, id)? {
            _ = common.insert(*id); // hot healthy -> source for cold
        } else {
            warn!(
                "content mismatch: type {file_type:?}, id: {id} (hot tier); refreshing hot from cold"
            );
            damaged_hot.push(*id);
        }
    }
    p.finish();

    // ids whose HOT copy is content-damaged: they exist on both tiers, so the
    // presence-based `retain` below would otherwise list them on BOTH sides and
    // copy them in both directions (corrupting the healthy cold tier). Exclude
    // them from `retain` and route them solely to the cold->hot copy.
    let damaged_hot: BTreeSet<Id> = damaged_hot.into_iter().collect();
    let is_damaged_hot = |id: &Id| damaged_hot.contains(id);

    let retain = |files: BTreeMap<_, _>| {
        let mut retain_size: u64 = 0;
        let only: Vec<_> = files
            .into_iter()
            .filter(|(id, _)| {
                !common.contains(id) && !is_damaged_hot(id) && is_relevant(id)
            })
            .map(|(id, size)| {
                retain_size += u64::from(size);
                id
            })
            .collect();
        (only, retain_size)
    };

    let (cold_only, cold_only_size) = retain(cold_files.clone());
    let (hot_only, hot_only_size) = retain(hot_files);

    // hot-tier damage is refreshed cold->hot, so those ids join the *cold_only*
    // list (return slot 1 = the caller's `missing_hot`, copied cold->hot).
    let mut cold_missing = cold_only;
    let mut cold_size = cold_only_size;
    for id in damaged_hot {
        cold_missing.push(id);
        cold_size += u64::from(cold_files.get(&id).copied().unwrap_or(0));
    }
    let hot_missing = hot_only;
    let hot_size = hot_only_size;
    Ok((cold_missing, cold_size, hot_missing, hot_size))
}

/// Whether the bytes stored on one side hash to the file's id (content-addressed
/// health check): the side whose stored bytes hash to `id` holds the healthy copy.
fn side_is_healthy(
    be: &std::sync::Arc<dyn WriteBackend>,
    file_type: FileType,
    id: &Id,
) -> RusticResult<bool> {
    let data = be.read_full(file_type, id)?;
    Ok(hash(&data) == *id)
}
