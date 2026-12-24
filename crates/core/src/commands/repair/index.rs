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
        IndexFile, IndexPack, PackHeader, PackHeaderRef, indexfile::IndexMarkType, packfile::PackId,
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
    let mut checker = PackChecker::new(repo)?;

    // Pack marks (deletion grace / recovery state) are index metadata, not
    // pack data: rebuilding the index must not cancel them.
    let mut marks: HashMap<PackId, IndexMarkType> = HashMap::new();
    // pack timestamps live on the index entries; the rebuild re-reads headers
    // and must carry them over, else marked packs lose their grace timestamp
    // (check then reports "No time is set")
    let mut times: HashMap<PackId, jiff::Timestamp> = HashMap::new();
    let p = repo.progress_counter("reading index...");
    for index in be.stream_all::<IndexFile>(&p)? {
        let (index_id, index) = index?;
        // marks live on the marked lists, never on `packs` (all_packs()
        // assigns them per list): collecting from `packs` alone captured
        // nothing but None
        // `mark` is serde-skipped: it exists only as list membership and is
        // materialized per list here (mirrors IndexFile::all_packs)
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
            // prefer the marked entry: the same pack can appear live in one
            // index file and marked in another (interrupted-prune state)
            let mark = marks.entry(pk.id).or_insert(IndexMarkType::None);
            if mark_of != IndexMarkType::None && *mark == IndexMarkType::None {
                *mark = mark_of;
            }
            if let Some(t) = pk.time {
                if mark_of == IndexMarkType::None {
                    _ = times.entry(pk.id).or_insert(t);
                } else {
                    // check reads the marked list for the grace timestamp;
                    // if the two entries disagree, the marked time wins
                    _ = times.insert(pk.id, t);
                }
            }
        }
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
    p.finish();

    let pack_read_header = checker.into_pack_to_read();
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
                    mark: marks.get(&id).copied().unwrap_or_default(),
                    time: times.get(&id).copied(),
                    ..Default::default()
                };
                if !dry_run {
                    // keep the pack's mark: losing it would cancel the
                    // prune deletion grace period (keep_marked)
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

        // pick a live pack from the repo's index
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

        // the Delete mark must survive the rebuild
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
            let idx = index?.1;
            for pk in &idx.packs_to_delete {
                if pk.id == pack_id {
                    kept_delete = true;
                }
            }
            for pk in &idx.packs_to_recover {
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
}
