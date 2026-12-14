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
    repofile::{IndexFile, IndexId, IndexPack, PackHeader, PackHeaderRef, packfile::PackId},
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
