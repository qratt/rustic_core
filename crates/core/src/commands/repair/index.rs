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
    repofile::{IndexFile, IndexPack, PackHeader, PackHeaderRef, packfile::PackId},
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
    for index in be.stream_all::<IndexFile>(&p)? {
        let (index_id, index) = index?;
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
    let mut dropped_headers: Vec<PackId> = Vec::new();
    for (id, size_hint, packsize) in pack_read_header {
        debug!("reading pack {id}...");
        match PackHeader::from_file(be, id, size_hint, packsize) {
            Err(err) => {
                warn!(
                    "error reading pack {id} (-> removing from index): {}",
                    err.display_log()
                );
                dropped_headers.push(id);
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

    if !dry_run && !dropped_headers.is_empty() {
        let mut ids: Vec<String> = dropped_headers.iter().map(ToString::to_string).collect();
        let total = ids.len();
        ids.truncate(10);
        warn!(
            "repair index dropped {total} pack(s) with unreadable headers from the index; \
             snapshots or trees referencing them are now unreachable (check/restore will fail \
             with 'blob ... is missing in index'). If the pack payloads are intact, copying to \
             a fresh repository ('rustic copy') recovers the data. Dropped: {}{}",
            ids.join(", "),
            if total > 10 {
                format!(" (showing 10 of {total})")
            } else {
                String::new()
            }
        );
    }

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
            BytesList, ErrorKind, FileType, Id, RusticError, RusticResult,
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
            sync::{Arc, Mutex, OnceLock},
        },
        tempfile::tempdir,
    };

    static CAPTURED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    struct CaptureLogger;

    impl log::Log for CaptureLogger {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            CAPTURED.lock().unwrap().push(record.args().to_string());
        }

        fn flush(&self) {}
    }

    static LOGGER: OnceLock<CaptureLogger> = OnceLock::new();

    /// Install the capturing logger (once per process) and return the
    /// records captured so far, clearing the buffer.
    fn captured() -> Vec<String> {
        let _ = log::set_logger(LOGGER.get_or_init(|| CaptureLogger));
        // the log crate's static max level defaults to Off, which filters
        // records before they reach the logger
        log::set_max_level(log::LevelFilter::Trace);
        let mut guard = CAPTURED.lock().unwrap();
        std::mem::take(&mut *guard)
    }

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
    fn repo_with_one_pack(
        dir: &std::path::Path,
    ) -> anyhow::Result<Repository<crate::repository::IndexedFullStatus>> {
        let cache = dir.join("cache");
        let src = dir.join("src");
        fs::create_dir_all(&src)?;
        fs::write(src.join("f.txt"), b"report probe\n")?;
        let backends = RepositoryBackends::new(Arc::new(MemBackend::default()), None);
        let options = RepositoryOptions::default().cache_dir(cache);
        let creds = Credentials::password("probe");
        let repo = Repository::new(&options, &backends)?
            .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
            .to_indexed_ids()?;
        let paths = PathList::from_iter(Some(src.to_path_buf())).sanitize()?;
        let _snap = repo.backup(
            &BackupOptions::default().as_path(PathBuf::from("root")),
            &paths,
            SnapshotOptions::default().to_snapshot()?,
        )?;
        let repo = repo.to_indexed()?;
        Ok(repo)
    }

    /// A pack with an unreadable header must be reported loudly by a
    /// non-dry `repair index` (and must NOT be reported in dry-run or on
    /// clean repos) - pins the `!dry_run && !dropped_headers.is_empty()`
    /// guard (mutation sweep, 3 missed mutants).
    #[test]
    fn repair_index_reports_dropped_headers() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let repo = repo_with_one_pack(dir.path())?;
        let be = repo.dbe();
        let p = repo.progress_counter("listing packs...");
        let packs = be.list_with_size(FileType::Pack)?;
        p.finish();
        let (pack_id, _size) = packs.first().copied().expect("one pack");

        // corrupt the pack payload so its header cannot be read
        // (remove first: the backend contract rejects overwriting an existing id)
        be.remove(FileType::Pack, &pack_id, false)?;
        // larger than any plausible header-size guess, so the size check in
        // PackHeader::from_file returns a clean Err instead of underflowing
        // the read window (truncated-pack debug panic is a separate finding)
        let garbage = BytesList::from(vec![0u8; 8192]);
        be.write_bytes(FileType::Pack, &pack_id, false, garbage)?;
        let _ = captured(); // drain the setup logs

        repair_index(&repo, RepairIndexOptions { read_all: false }, false)?;
        let out = captured();
        assert!(
            out.iter()
                .any(|m| m.contains("repair index dropped 1 pack(s)")),
            "the dropped-header summary warn is missing: {out:?}"
        );

        // dry-run must stay silent about drops
        repair_index(&repo, RepairIndexOptions { read_all: false }, true)?;
        let out = captured();
        assert!(
            !out.iter().any(|m| m.contains("repair index dropped")),
            "dry-run reported dropped headers: {out:?}"
        );

        // clean repos must stay silent about drops
        let dir2 = tempdir()?;
        let repo2 = repo_with_one_pack(dir2.path())?;
        let _ = captured();
        repair_index(&repo2, RepairIndexOptions { read_all: false }, false)?;
        let out = captured();
        assert!(
            !out.iter().any(|m| m.contains("repair index dropped")),
            "clean repo reported dropped headers: {out:?}"
        );
        Ok(())
    }
}
