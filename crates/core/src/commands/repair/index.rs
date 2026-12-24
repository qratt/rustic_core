//! `repair` index subcommand
use derive_setters::Setters;
use log::{debug, info, warn};

use std::collections::{HashMap, HashSet};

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

    let p = repo.progress_counter("reading index...");
    let mut ids: Vec<IndexId> = Vec::new();
    let mut buffers: Vec<(IndexFile, bool)> = Vec::new();
    for index in be.stream_all::<IndexFile>(&p)? {
        let (index_id, index) = index?;
        let (new_index, changed) = checker.check_pack(index, opts.read_all);
        ids.push(index_id);
        buffers.push((new_index, changed));
    }
    checker.resolve_promotions(&mut buffers);
    p.finish();
    for ((new_index, changed), index_id) in buffers.into_iter().zip(ids) {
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
    /// pack id -> mark of the entry kept for it (first index file wins)
    seen: HashMap<PackId, IndexMarkType>,
    /// ids whose live entry arrived after a marked one (see `resolve_promotions`)
    promoted: HashSet<PackId>,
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
            seen: HashMap::new(),
            promoted: HashSet::new(),
        })
    }

    fn check_pack(&mut self, indexfile: IndexFile, read_all: bool) -> (IndexFile, bool) {
        let mut new_index = IndexFile::default();
        let mut changed = false;
        for p in indexfile.all_packs() {
            let index_size = p.pack_size();
            let id = p.id;
            match self.packs.remove(&id) {
                None => match self.seen.get(&id) {
                    // not in the backend, or a duplicate live/marked entry of
                    // a pack already kept from another index file: drop.
                    // Exception: a live entry after a marked one is kept and
                    // promotes the id (the live entry wins, #697) - dropping
                    // it would remove every blob of the pack from the index.
                    Some(IndexMarkType::None) | None => {
                        debug!("removing non-existing pack {id} from index");
                        changed = true;
                    }
                    Some(_) if p.mark == IndexMarkType::None => {
                        debug!("promoting live entry of pack {id} over marked one");
                        _ = self.promoted.insert(id);
                        new_index.add(p);
                        changed = true;
                    }
                    Some(_) => {
                        debug!("removing duplicate marked pack {id} from index");
                        changed = true;
                    }
                },
                Some(size) => {
                    _ = self.seen.insert(id, p.mark);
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

    /// Drop marked entries of packs whose live entry won the dedup: the
    /// interrupted-prune state lists the same pack live in one index file and
    /// marked in another; the live entry is authoritative (#697).
    fn resolve_promotions(&self, buffers: &mut [(IndexFile, bool)]) {
        if self.promoted.is_empty() {
            return;
        }
        for (new_index, _) in buffers.iter_mut() {
            new_index
                .packs_to_delete
                .retain(|p| !self.promoted.contains(&p.id));
            new_index
                .packs_to_recover
                .retain(|p| !self.promoted.contains(&p.id));
        }
    }
}

pub(crate) fn index_checked_from_collector<S: Open>(
    repo: &Repository<S>,
    mut collector: IndexCollector,
) -> RusticResult<GlobalIndex> {
    let mut checker = PackChecker::new(repo)?;
    let be = repo.dbe();

    let p = repo.progress_counter("reading index...");
    let mut buffers: Vec<(IndexFile, bool)> = Vec::new();
    for index in be.stream_all::<IndexFile>(&p)? {
        buffers.push(checker.check_pack(index?.1, false));
    }
    checker.resolve_promotions(&mut buffers);
    for (new_index, _changed) in &buffers {
        collector.extend(new_index.packs.iter().cloned());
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

    /// The index-file dedup must keep the live entry when the same pack
    /// arrives marked-first and live-second (interrupted-prune state, #697):
    /// dropping the live entry removes every blob of the pack from the index.
    #[test]
    fn check_pack_prefers_live_over_marked_duplicate() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let cache = dir.path().join("cache");
        let backends = RepositoryBackends::new(Arc::new(MemBackend::default()), None);
        let options = RepositoryOptions::default().cache_dir(cache);
        let creds = Credentials::password("probe");
        let src = tempdir()?;
        fs::write(src.path().join("f.txt"), b"dedup probe\n")?;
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
        let Some(pack) = chosen else {
            anyhow::bail!("no pack in index");
        };
        let pack_id = pack.id;

        let mut checker = PackChecker::new(&repo)?;
        // marked entry first, live entry second (the stream-order-dependent
        // order that loses the pack on main)
        let mut marked = IndexFile::default();
        marked.packs_to_delete.push(pack.clone());
        let mut live = IndexFile::default();
        live.packs.push(pack);
        let (a, _) = checker.check_pack(marked, false);
        let (b, _) = checker.check_pack(live, false);
        let mut buffers = vec![(a, false), (b, false)];
        checker.resolve_promotions(&mut buffers);

        assert!(
            buffers[1].0.packs.iter().any(|p| p.id == pack_id),
            "live entry dropped despite live-preference fix"
        );
        assert!(
            buffers[0].0.packs_to_delete.iter().all(|p| p.id != pack_id),
            "marked duplicate survived resolve_promotions"
        );
        Ok(())
    }

    /// `resolve_promotions` must drop the marked entries of every promoted
    /// id - in both marked lists. Driven directly (no check_pack) so both
    /// retain sites are pinned independently of the dedup path.
    #[test]
    fn resolve_promotions_drops_both_marked_lists() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let cache = dir.path().join("cache");
        let backends = RepositoryBackends::new(Arc::new(MemBackend::default()), None);
        let options = RepositoryOptions::default().cache_dir(cache);
        let creds = Credentials::password("probe");
        let repo = Repository::new(&options, &backends)?
            .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
            .to_indexed()?;

        let mut checker = PackChecker::new(&repo)?;
        let mut pack = IndexPack::default();
        pack.id = PackId::from(crate::Id::random());
        let pack_id = pack.id;
        checker.promoted.insert(pack_id);

        let mut delete_entry = pack.clone();
        delete_entry.mark = IndexMarkType::Delete;
        let mut recover_entry = pack;
        recover_entry.mark = IndexMarkType::Recover;
        let mut index = IndexFile::default();
        index.packs_to_delete.push(delete_entry);
        index.packs_to_recover.push(recover_entry);
        let mut buffers = vec![(index, false)];
        checker.resolve_promotions(&mut buffers);

        assert!(
            buffers[0].0.packs_to_delete.is_empty(),
            "the Delete mark of a promoted pack survived resolve_promotions"
        );
        assert!(
            buffers[0].0.packs_to_recover.is_empty(),
            "the Recover mark of a promoted pack survived resolve_promotions"
        );
        Ok(())
    }

    /// Two marked entries for the same pack and no live entry must not
    /// promote: the `&&` guard in the dedup match keeps the duplicate marked
    /// entry dropped; flipped to `||` it would promote and re-add the pack
    /// as a live entry, cancelling the mark.
    #[test]
    fn check_pack_does_not_promote_duplicate_marked() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let cache = dir.path().join("cache");
        let backends = RepositoryBackends::new(Arc::new(MemBackend::default()), None);
        let options = RepositoryOptions::default().cache_dir(cache);
        let creds = Credentials::password("probe");
        let src = tempdir()?;
        fs::write(src.path().join("f.txt"), b"dedup probe\n")?;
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
        let Some(pack) = chosen else {
            anyhow::bail!("no pack in index");
        };
        let pack_id = pack.id;

        let mut checker = PackChecker::new(&repo)?;
        let mut marked1 = IndexFile::default();
        let mut e1 = pack.clone();
        e1.mark = IndexMarkType::Delete;
        marked1.packs_to_delete.push(e1);
        let mut marked2 = IndexFile::default();
        let mut e2 = pack;
        e2.mark = IndexMarkType::Delete;
        marked2.packs_to_delete.push(e2);
        let (a, _) = checker.check_pack(marked1, false);
        let (b, _) = checker.check_pack(marked2, false);
        let mut buffers = vec![(a, false), (b, false)];
        checker.resolve_promotions(&mut buffers);

        for (idx, (index, _)) in buffers.iter().enumerate() {
            assert!(
                !index.packs.iter().any(|p| p.id == pack_id),
                "duplicate marked entry promoted in buffer {idx}"
            );
        }
        Ok(())
    }
}
