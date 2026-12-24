//! `repair` index subcommand
use derive_setters::Setters;
use log::{debug, info, warn};

use std::collections::HashMap;

use crate::{
    backend::{
        FileType, ReadBackend, WriteBackend,
        decrypt::{DecryptReadBackend, DecryptWriteBackend},
    },
    error::{ErrorKind, RusticError, RusticResult},
    index::{GlobalIndex, binarysorted::IndexCollector, indexer::Indexer},
    repofile::{
        IndexFile, IndexId, IndexPack, PackHeader, PackHeaderRef, indexfile::IndexMarkType,
        packfile::PackId,
    },
    repository::{Open, Repository},
};

#[cfg_attr(feature = "clap", derive(clap::Parser))]
#[derive(Default, Debug, Clone, Copy, Setters)]
#[setters(into)]
#[non_exhaustive]
/// Options for the `repair index` command
pub struct RepairIndexOptions {
    /// Read all data packs, i.e. completely re-create the index
    #[cfg_attr(feature = "clap", clap(long))]
    pub read_all: bool,
}

/// Materializes per-list mark membership and grace timestamps for every
/// entry of `index` into `marks`/`times`, for the `--read-all` rebuild to
/// carry over. Marked entries win: the same pack can appear live in one
/// index file and marked in another (interrupted-prune state).
fn collect_marks_times(
    index: &IndexFile,
    marks: &mut HashMap<PackId, IndexMarkType>,
    times: &mut HashMap<PackId, jiff::Timestamp>,
) {
    for (pk, mark_of) in index
        .packs
        .iter()
        .map(|p| (p, IndexMarkType::None))
        .chain(
            index
                .packs_to_delete
                .iter()
                .map(|p| (p, IndexMarkType::Delete)),
        )
        .chain(
            index
                .packs_to_recover
                .iter()
                .map(|p| (p, IndexMarkType::Recover)),
        )
    {
        let mark = marks.entry(pk.id).or_insert(IndexMarkType::None);
        if mark_of != IndexMarkType::None && *mark == IndexMarkType::None {
            *mark = mark_of;
        }
        if let Some(t) = pk.time {
            if mark_of == IndexMarkType::None {
                _ = times.entry(pk.id).or_insert(t);
            } else {
                // check reads the marked list for the grace timestamp;
                // the marked time wins on disagreement
                _ = times.insert(pk.id, t);
            }
        }
    }
}

/// Runs the `repair index` command
///
/// # Type Parameters
///
/// * `P` - The progress bar type
/// * `S` - The state the repository is in
///
/// # Arguments
///
/// * `repo` - The repository to repair
/// * `dry_run` - Whether to actually modify the repository or just print what would be done
pub(crate) fn repair_index<S: Open>(
    repo: &Repository<S>,
    opts: RepairIndexOptions,
    dry_run: bool,
) -> RusticResult<()> {
    if repo.config().append_only == Some(true) {
        return Err(RusticError::new(
            ErrorKind::AppendOnly,
            "Repairing the index is not allowed in append-only repositories. Please disable append-only mode first, if you know what you are doing. Aborting.",
        ));
    }

    let be = repo.dbe();

    // The read cache can mask backend corruption from the rebuild decision:
    // a valid cached copy makes the stream below see healthy objects, so
    // repair exits "nothing to do" while check keeps failing on the backend
    // (cache-divergence comparison via raw_be). Drop the cached copies of
    // exactly the objects this command validates (lists come from the
    // backend, the cache wrapper's list is backend-truth), so the reads
    // below observe the true backend state.
    if let Some(cache) = repo.cache() {
        for (id, _) in be.list_with_size(FileType::Index)? {
            _ = cache.remove(FileType::Index, &id);
        }
        if opts.read_all {
            for (id, _) in be.list_with_size(FileType::Pack)? {
                _ = cache.remove(FileType::Pack, &id);
            }
        }
    }
    let mut checker = PackChecker::new(repo)?;

    // Pack marks (deletion grace / recovery state) are index metadata, not
    // pack data: the rebuild must not cancel them. Collected from every
    // readable index file in the loop below, before the entries are
    // rewritten; `mark` is serde-skipped and materialized per list here
    // (mirrors IndexFile::all_packs).
    let mut marks: HashMap<PackId, IndexMarkType> = HashMap::new();
    // pack timestamps live on the index entries; the rebuild re-reads
    // headers and must carry them over, else marked packs lose their grace
    // timestamp (check then reports "No time is set")
    let mut times: HashMap<PackId, jiff::Timestamp> = HashMap::new();

    let p = repo.progress_counter("reading index...");
    let index_ids: Vec<_> = be.list_with_size(FileType::Index)?;
    p.set_length(index_ids.len());
    // no usable index to drive the pack scan -> drive it by the payloads
    let mut rebuild_from_packs = index_ids.is_empty();
    for (index_id, _) in index_ids {
        // An unreadable index file must not abort the repair: rebuild it
        // from the pack contents (the source of truth for index entries).
        // Propagating the error leaves the repo unrecoverable via repair
        // (loud dead end), and with a warm cache it previously exited
        // silently with "nothing to do" while the backend stayed corrupt.
        p.inc(1);
        match be.get_file::<IndexFile>(&IndexId::from(index_id)) {
            Ok(index) => {
                collect_marks_times(&index, &mut marks, &mut times);
                let (new_index, changed) = checker.check_pack(index, opts.read_all);
                match (changed, dry_run) {
                    (true, true) => info!("would have modified index file {index_id}"),
                    (true, false) => {
                        if !new_index.is_empty() {
                            _ = be.save_file(&new_index)?;
                        }
                        be.remove(FileType::Index, &index_id, true)?;
                    }
                    (false, _) => {} // nothing to do
                }
            }
            Err(err) => {
                warn!(
                    "index file {index_id} unreadable, rebuilding from packs: {}",
                    err.display_log()
                );
                rebuild_from_packs = true;
                // check_pack cannot judge an unreadable file (an empty index
                // counts as "unchanged"), so remove it outright; the pack
                // scan below recreates the index from the payloads.
                if dry_run {
                    info!("would have modified index file {index_id}");
                } else {
                    be.remove(FileType::Index, &index_id, true)?;
                }
            }
        }
    }
    p.finish();

    let pack_read_header = if rebuild_from_packs {
        // The index (partially) unreadable: enumerate the backend's packs so
        // the rebuild is driven by the payloads, not by the broken index.
        be.list_with_size(FileType::Pack)?
            .into_iter()
            .map(|(id, size)| (PackId::from(id), None, size))
            .collect()
    } else {
        checker.into_pack_to_read()
    };
    repo.warm_up_wait(pack_read_header.iter().map(|(id, _, _)| *id))?;

    let indexer = Indexer::new(be.clone()).into_shared();
    let p = repo.progress_counter("reading pack headers");

    p.set_length(pack_read_header.len());
    for (id, size_hint, packsize) in pack_read_header {
        debug!("reading pack {id}...");
        match PackHeader::from_file(be, id, size_hint, packsize) {
            Err(err) => {
                warn!(
                    "error reading pack {id} (-> removing from index): {}",
                    err.display_log()
                );
            }
            Ok(header) => {
                let pack = IndexPack {
                    blobs: header.into_blobs(),
                    id,
                    // carry the prune marks/grace timestamp over the rebuild:
                    // losing them would cancel the deletion grace
                    // (keep_marked) and leave the pack without a timestamp
                    mark: marks.get(&id).copied().unwrap_or_default(),
                    time: times.get(&id).copied(),
                    ..Default::default()
                };
                if !dry_run {
                    // write pack file to index - without the delete mark
                    indexer.write().unwrap().add(pack)?;
                }
            }
        }
        p.inc(1);
    }
    indexer.write().unwrap().finalize()?;
    p.finish();

    Ok(())
}

struct PackChecker {
    packs: HashMap<PackId, u32>,
    packs_to_read: Vec<(PackId, Option<u32>, u32)>,
}

impl PackChecker {
    fn new<S: Open>(repo: &Repository<S>) -> RusticResult<Self> {
        let be = repo.dbe();
        let p = repo.progress_spinner("listing packs...");
        let packs: HashMap<_, _> = be
            .list_with_size(FileType::Pack)?
            .into_iter()
            .map(|(id, size)| (PackId::from(id), size))
            .collect();
        p.finish();

        Ok(Self {
            packs,
            packs_to_read: Vec::new(),
        })
    }

    fn check_pack(&mut self, indexfile: IndexFile, read_all: bool) -> (IndexFile, bool) {
        let mut new_index = IndexFile::default();
        let mut changed = false;
        for p in indexfile.all_packs() {
            let index_size = p.pack_size();
            let id = p.id;
            match self.packs.remove(&id) {
                None => {
                    // this pack either does not exist or was already indexed in another index file => remove from index!
                    debug!("removing non-existing pack {id} from index");
                    changed = true;
                }
                Some(size) => {
                    if index_size != size {
                        info!(
                            "pack {id}: size computed by index: {index_size}, actual size: {size}, will re-read header"
                        );
                    }

                    if index_size != size || read_all {
                        // pack exists, but sizes do not match or we want to read all pack files
                        self.packs_to_read.push((
                            id,
                            Some(PackHeaderRef::from_index_pack(&p).size()),
                            size,
                        ));
                        changed = true;
                    } else {
                        new_index.add(p);
                    }
                }
            }
        }
        (new_index, changed)
    }

    fn into_pack_to_read(mut self) -> Vec<(PackId, Option<u32>, u32)> {
        // add packs which are listed but not contained in the index
        self.packs_to_read
            .extend(self.packs.into_iter().map(|(id, size)| (id, None, size)));
        self.packs_to_read
    }
}

pub(crate) fn index_checked_from_collector<S: Open>(
    repo: &Repository<S>,
    mut collector: IndexCollector,
) -> RusticResult<GlobalIndex> {
    let mut checker = PackChecker::new(repo)?;
    let be = repo.dbe();

    let p = repo.progress_counter("reading index...");
    for index in be.stream_all::<IndexFile>(&p)? {
        collector.extend(checker.check_pack(index?.1, false).0.packs);
    }
    p.finish();

    let pack_read_header = checker.into_pack_to_read();
    repo.warm_up_wait(pack_read_header.iter().map(|(id, _, _)| *id))?;

    let p = repo.progress_counter("reading pack headers");

    p.set_length(pack_read_header.len());

    let index_packs: Vec<_> = pack_read_header
        .into_iter()
        .map(|(id, size_hint, packsize)| {
            debug!("reading pack {id}...");
            let pack = IndexPack {
                id,
                blobs: PackHeader::from_file(be, id, size_hint, packsize)?.into_blobs(),
                ..Default::default()
            };
            p.inc(1);
            Ok(pack)
        })
        .collect::<RusticResult<_>>()?;
    p.finish();

    collector.extend(index_packs);
    Ok(GlobalIndex::new_from_index(collector.into_index()))
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            BytesList, ErrorKind, FileType, Id, RusticError,
            backend::{ReadBackend, RepositoryBackends, WriteBackend},
            commands::{backup::BackupOptions, config::ConfigOptions, key::KeyOptions},
            repofile::snapshotfile::{PathList, SnapshotOptions},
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

    /// Minimal in-crate test backend (the lib's own test build compiles a
    /// second `rustic_core`, so no out-of-crate backend implements the
    /// traits under test here).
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

    /// One-pack repo on an in-memory backend.
    fn probe_repo() -> anyhow::Result<Repository<crate::repository::IndexedFullStatus>> {
        let backends = RepositoryBackends::new(Arc::new(MemBackend::default()), None);
        let options = RepositoryOptions::default();
        let creds = Credentials::password("probe");
        let src = tempdir()?;
        fs::write(src.path().join("f.txt"), b"rebuild probe\n")?;
        let repo = Repository::new(&options, &backends)?
            .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        let paths = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;
        let _snap = repo.backup(
            &BackupOptions::default().as_path(PathBuf::from("root")),
            &paths,
            SnapshotOptions::default().to_snapshot()?,
        )?;
        Ok(repo.to_indexed()?)
    }

    /// `repair index --read-all` rebuilds every pack from its header; the
    /// rebuild must re-apply the prune marks (`packs_to_delete` /
    /// `packs_to_recover`), else the `keep_marked` grace period is cancelled.
    #[test]
    fn repair_index_read_all_keeps_marks() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let cache = dir.path().join("cache");
        let backends = RepositoryBackends::new(Arc::new(MemBackend::default()), None);
        let options = RepositoryOptions::default().cache_dir(cache);
        let creds = Credentials::password("probe");
        let src = tempdir()?;
        fs::write(src.path().join("f.txt"), b"mark probe\n")?;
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
        let be = repo.dbe();

        let p = repo.progress_counter("listing index...");
        let mut chosen: Option<IndexPack> = None;
        for index in be.stream_all::<IndexFile>(&p)? {
            if let Some(pk) = index?.1.packs.first() {
                chosen = Some(pk.clone());
                break;
            }
        }
        let Some(mut pack) = chosen else {
            anyhow::bail!("no pack in index");
        };
        let pack_id = pack.id;

        // an index file marking that pack Delete (interrupted-prune state)
        pack.mark = IndexMarkType::Delete;
        let pack_time = jiff::Timestamp::now();
        pack.time = Some(pack_time);
        let mut marked = IndexFile::default();
        marked.packs_to_delete.push(pack);
        _ = be.save_file(&marked)?;

        repair_index(&repo, RepairIndexOptions { read_all: true }, false)?;

        let p = repo.progress_counter("reading index...");
        let mut survived = false;
        for index in be.stream_all::<IndexFile>(&p)? {
            for pk in &index?.1.packs_to_delete {
                if pk.id == pack_id {
                    survived = true;
                    assert_eq!(
                        pk.time,
                        Some(pack_time),
                        "repair index --read-all dropped the pack timestamp"
                    );
                }
            }
        }
        assert!(survived, "repair index --read-all dropped the Delete mark");
        Ok(())
    }

    /// A pack marked in two ways at once (interrupted prune wrote a delete
    /// mark and a recover mark for the same id): the first mark must win -
    /// the `&&` guard in the mark loop must not be flipped to `||`, which
    /// would let the later recover entry overwrite the delete mark. The
    /// grace timestamp in this conflict is unspecified (last marked entry's
    /// time wins) and deliberately not pinned here.
    #[test]
    fn repair_index_read_all_keeps_first_mark_on_conflict() -> anyhow::Result<()> {
        let repo = probe_repo()?;
        let be = repo.dbe();

        let p = repo.progress_counter("listing index...");
        let mut chosen: Option<IndexPack> = None;
        for index in be.stream_all::<IndexFile>(&p)? {
            if let Some(pk) = index?.1.packs.first() {
                chosen = Some(pk.clone());
                break;
            }
        }
        let Some(mut pack) = chosen else {
            anyhow::bail!("no pack in index");
        };
        let pack_id = pack.id;

        pack.mark = IndexMarkType::Delete;
        pack.time = Some(jiff::Timestamp::now());
        let pack_recover = IndexPack {
            id: pack_id,
            mark: IndexMarkType::Recover,
            time: Some(jiff::Timestamp::now() + jiff::Span::new().seconds(5)),
            ..Default::default()
        };
        // both entries in ONE index file: the mark loop chains
        // packs_to_delete before packs_to_recover, so the conflict order is
        // deterministic (two files would race on stream order)
        let mut marked = IndexFile::default();
        marked.packs_to_delete.push(pack);
        marked.packs_to_recover.push(pack_recover);
        _ = be.save_file(&marked)?;

        repair_index(&repo, RepairIndexOptions { read_all: true }, false)?;

        let p = repo.progress_counter("reading index...");
        let mut kept_delete = false;
        let mut recovered = false;
        for index in be.stream_all::<IndexFile>(&p)? {
            let idx = index?;
            for pk in &idx.1.packs_to_delete {
                if pk.id == pack_id {
                    kept_delete = true;
                }
            }
            for pk in &idx.1.packs_to_recover {
                if pk.id == pack_id {
                    recovered = true;
                }
            }
        }
        assert!(
            kept_delete,
            "the Delete mark was overwritten by the Recover mark"
        );
        assert!(!recovered, "the Recover mark leaked into packs_to_recover");
        Ok(())
    }

    /// An unreadable index file must not abort `repair index`: the file is
    /// removed and the index rebuilt from the pack payloads (the cache-
    /// bypass lineage of the unified rebuild loop).
    #[test]
    fn repair_index_rebuilds_unreadable_index_from_packs() -> anyhow::Result<()> {
        let repo = probe_repo()?;
        let be = repo.dbe();

        let p = repo.progress_counter("listing index...");
        let mut chosen: Option<IndexPack> = None;
        for index in be.stream_all::<IndexFile>(&p)? {
            if let Some(pk) = index?.1.packs.first() {
                chosen = Some(pk.clone());
                break;
            }
        }
        let Some(pack) = chosen else {
            anyhow::bail!("no pack in index");
        };
        let pack_id = pack.id;
        let index_ids = be.list_with_size(FileType::Index)?;
        let Some((index_id, _)) = index_ids.first().copied() else {
            anyhow::bail!("no index file");
        };
        be.remove(FileType::Index, &index_id, false)?;
        be.write_bytes(
            FileType::Index,
            &index_id,
            false,
            BytesList::from(vec![0u8; 4096]),
        )?;

        repair_index(&repo, RepairIndexOptions { read_all: false }, false)?;

        let ids = be.list_with_size(FileType::Index)?;
        assert!(
            !ids.iter().any(|(id, _)| *id == index_id),
            "the unreadable index file survived repair"
        );
        let p = repo.progress_counter("reading index...");
        let mut rebuilt = false;
        for index in be.stream_all::<IndexFile>(&p)? {
            if index?.1.packs.iter().any(|pk| pk.id == pack_id) {
                rebuilt = true;
            }
        }
        assert!(rebuilt, "the index was not rebuilt from the pack payloads");
        Ok(())
    }

    /// A warm read cache must not mask backend index corruption from
    /// repair: the eviction drops the cached copies of exactly the objects
    /// the command validates, so the corrupt backend bytes are observed and
    /// the index is rebuilt from the pack payloads — instead of the
    /// cache-first read serving the healthy copy and repair exiting
    /// "nothing to do" while `check` keeps failing on the raw backend.
    /// The discriminator is the raw backend content: untouched corruption
    /// means repair never saw it.
    #[test]
    fn repair_index_warm_cache_does_not_mask_backend_corruption() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let cache = dir.path().join("cache");
        let backend = Arc::new(MemBackend::default());
        let backends = RepositoryBackends::new(backend.clone(), None);
        let options = RepositoryOptions::default().cache_dir(cache);
        let creds = Credentials::password("probe");
        let src = tempdir()?;
        fs::write(src.path().join("f.txt"), b"cache mask ***")?;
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
        let be = repo.dbe();

        // pick an index file and a pack it references
        let index_ids = be.list_with_size(FileType::Index)?;
        let Some((index_id, _)) = index_ids.first().copied() else {
            anyhow::bail!("no index file");
        };
        let p = repo.progress_counter("reading index...");
        let mut pack_id = None;
        for index in be.stream_all::<IndexFile>(&p)? {
            if let Some(pk) = index?.1.packs.first() {
                pack_id = Some(pk.id);
                break;
            }
        }
        let Some(pack_id) = pack_id else {
            anyhow::bail!("no pack in index");
        };

        // precondition: the write-through cache holds a healthy copy of
        // the index file (otherwise the test would not exercise masking)
        let cache_handle = repo.cache().expect("cache configured");
        assert!(
            cache_handle
                .read_full(FileType::Index, &index_id)?
                .is_some(),
            "the cached index copy is missing after backup"
        );

        // corrupt the BACKEND copy directly, bypassing the cache: flip a
        // byte mid-file so AEAD authentication fails
        let corrupted = {
            let mut bytes = backend.map.lock().unwrap()[FileType::Index]
                .get(&index_id)
                .expect("index file in backend")
                .to_vec();
            let mid = bytes.len() / 2;
            bytes[mid] ^= 0x40;
            let _ = backend.map.lock().unwrap()[FileType::Index]
                .insert(index_id, Bytes::from(bytes.clone()));
            bytes
        };

        // the cache-first read still serves the healthy copy: the masking
        // is live (a corrupt backend would fail authentication here)
        let _ = be.get_file::<IndexFile>(&IndexId::from(index_id))?;

        repair_index(&repo, RepairIndexOptions { read_all: false }, false)?;

        // repair observed the true backend state: the corrupt bytes are
        // gone (removed and replaced by the rebuild from pack payloads)
        let after = backend.map.lock().unwrap()[FileType::Index]
            .get(&index_id)
            .cloned();
        assert_ne!(
            after.map(|b| b.to_vec()),
            Some(corrupted),
            "repair index did not observe the backend corruption (the warm cache masked it)"
        );

        // and the repository stays consistent: the index is readable and
        // still references the pack
        let p = repo.progress_counter("reading index...");
        let mut found = false;
        for index in be.stream_all::<IndexFile>(&p)? {
            if index?.1.packs.iter().any(|pk| pk.id == pack_id) {
                found = true;
            }
        }
        assert!(found, "the pack is missing from the index after repair");
        Ok(())
    }

    /// Dry-run must not mutate the backend, even with an unreadable index
    /// present (the removal and the rebuild are the mutating half).
    #[test]
    fn repair_index_dry_run_does_not_mutate() -> anyhow::Result<()> {
        let repo = probe_repo()?;
        let be = repo.dbe();
        let index_ids = be.list_with_size(FileType::Index)?;
        let Some((index_id, _)) = index_ids.first().copied() else {
            anyhow::bail!("no index file");
        };
        be.remove(FileType::Index, &index_id, false)?;
        be.write_bytes(
            FileType::Index,
            &index_id,
            false,
            BytesList::from(vec![0u8; 4096]),
        )?;
        let before = be.list_with_size(FileType::Index)?;
        repair_index(&repo, RepairIndexOptions { read_all: false }, true)?;
        let after = be.list_with_size(FileType::Index)?;
        assert_eq!(
            before.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            after.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            "dry-run repair index mutated the backend"
        );
        Ok(())
    }
}
