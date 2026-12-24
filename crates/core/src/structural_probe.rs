//! Structural probe: exercise check/repair/restore against semantically crafted
//! but crypto-valid repository structures the test suite never reaches.
//!
//! Coverage-guided target selection (2026-12-14): `commands/check.rs` tree-level
//! error variants (FileHasNoContent, FileBlobHasNullId, NoSubTree, NullSubTree,
//! SubTreeMissingInIndex) showed as uncovered regions in the suite-wide coverage
//! report. The variants need trees that deserialize but carry invalid semantics;
//! those are planted here through the repo's own write path (TreeModifier +
//! save_file), so every structure is crypto-valid and reaches the check logic.
//!
//! Test-only (`#[cfg(test)] mod structural_probe;` in lib.rs). Observations are
//! printed — run with `cargo test --lib structural_probe -- --nocapture`.

use {
    crate::{
        BytesList, ErrorKind, FileType, Id, RusticError,
        backend::{
            ReadBackend, RepositoryBackends, WriteBackend, decrypt::DecryptWriteBackend,
            local_destination::LocalDestination,
        },
        blob::{
            DataId,
            tree::modify::{
                ModifierAction, ModifierChange, NodeAction, TreeAction, TreeModifier, Visitor,
            },
            tree::{Tree, TreeId, TreeStreamerOptions},
        },
        commands::{
            backup::BackupOptions, check::CheckOptions, config::ConfigOptions, key::KeyOptions,
            repair::snapshots::RepairSnapshotsOptions, restore::RestoreOptions,
        },
        crypto::hasher::hash,
        error::RusticResult,
        repofile::{
            Metadata, Node, NodeType,
            snapshotfile::{PathList, SnapshotOptions},
        },
        repository::{Repository, RepositoryOptions, credentials::Credentials},
    },
    anyhow::Result,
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

/// Minimal in-crate test backend. The lib's own test build compiles a second
/// `rustic_core` (dev-dependents like `rustic_testing`/`rustic_backend` link
/// the non-test copy), so *no* out-of-crate backend implements the traits
/// under test here. This implements them directly: per-`FileType` ordered map
/// storage, always warm (no cold-storage simulation). Storage semantics mirror
/// `rustic_testing`'s `InMemoryBackend` (duplicate write / missing remove error).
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

/// Visitor planting a fully crafted root tree: the original tree is discarded,
/// every crafted node passes through unmodified (no recursion, no validation),
/// and the modifier serializes/packs/indexes it.
struct Planter {
    tree: Tree,
}

impl Visitor for Planter {
    fn pre_process_tree(&mut self, _tree: RusticResult<Tree>) -> RusticResult<TreeAction> {
        Ok(TreeAction::ProcessChangedTree(std::mem::take(
            &mut self.tree,
        )))
    }

    /// Default `pre_process` short-circuits to `Unchanged` (skip the subtree);
    /// force processing so the crafted tree is walked and saved.
    fn pre_process(&self, _path: &PathBuf, id: TreeId) -> ModifierAction {
        ModifierAction::Process(id)
    }

    fn process_node(&mut self, _path: &PathBuf, node: Node, _id: TreeId) -> NodeAction {
        NodeAction::Node(node, true)
    }
}

fn file_node(name: &str, size: u64) -> Node {
    Node::new_node(
        std::ffi::OsStr::new(name),
        NodeType::File,
        Metadata {
            size,
            ..Default::default()
        },
    )
}

fn dir_node(name: &str) -> Node {
    Node::new_node(
        std::ffi::OsStr::new(name),
        NodeType::Dir,
        Metadata::default(),
    )
}

fn data_id(hex: &str) -> DataId {
    hex.parse().expect("valid hex id")
}
fn walk(dir: &std::path::Path, prefix: &str, out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if path.is_dir() {
            out.push(format!("{name}/"));
            walk(&path, &format!("{name}/"), out)?;
        } else {
            out.push(format!("{name} ({} B)", fs::metadata(&path)?.len()));
        }
    }
    Ok(())
}

#[allow(clippy::print_stdout, clippy::too_many_lines)]
fn probe(
    variant: &str,
    crafted_nodes: Vec<Node>,
    expected_check: Option<&str>,
    expected_restore_err: Option<&str>,
) -> Result<()> {
    // --- setup: repo + baseline backup (see MemBackend doc for why not an
    // out-of-crate backend)
    let dir = tempdir()?;
    let cache = dir.path().join("cache");
    let backends = RepositoryBackends::new(Arc::new(MemBackend::default()), None);
    let options = RepositoryOptions::default().cache_dir(cache);
    let creds = Credentials::password("probe");
    let src = tempdir()?;
    fs::create_dir_all(src.path().join("sub/deep"))?;
    fs::write(src.path().join("file.txt"), b"hello probe\n")?;
    fs::write(src.path().join("sub/nested.txt"), b"nested content\n")?;
    fs::write(src.path().join("sub/deep/x.bin"), vec![7u8; 1000])?;

    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;
    let snap0 = repo.backup(
        &BackupOptions::default().as_path(PathBuf::from("root")),
        &paths,
        SnapshotOptions::default().to_snapshot()?,
    )?;
    let root_tree = snap0.tree;
    let repo = repo.to_indexed()?;

    // --- plant the crafted tree through the repo's own write path
    let mut crafted = Tree::new();
    for node in crafted_nodes {
        crafted.add(node);
    }
    let be = repo.dbe();
    let modifier = TreeModifier::new(be, repo.index(), repo.config(), false)?;
    let mut planter = Planter { tree: crafted };
    let change = modifier.modify_tree(PathBuf::new(), root_tree, &mut planter)?;
    modifier.finalize()?;
    let ModifierChange::Changed(crafted_tree) = change else {
        panic!("planting failed: {change:?}");
    };

    // --- crafted snapshot referencing it (same time as snap0; addressed by id)
    let be = repo.dbe();
    let mut snap = snap0.clone();
    snap.tree = crafted_tree;
    snap.original = Some(snap0.id);
    let crafted_snap = be.save_file(&snap)?;

    // --- fresh handle: the index must be re-read to see the planted tree
    let repo = Repository::new(&options, &backends)?
        .open(&creds)?
        .to_indexed()?;
    let snap_expr = format!("{crafted_snap}:");
    println!("\n===== variant {variant} (crafted snapshot {crafted_snap})");

    // --- check
    let results = repo.check(CheckOptions::default())?;
    let dump: Vec<String> = results
        .0
        .iter()
        .map(|(level, err)| format!("{level:?} {err:?}"))
        .collect();
    for line in &dump {
        println!("check: {line}");
    }
    match expected_check {
        Some(expected) => assert!(
            dump.iter().any(|d| d.contains(expected)),
            "check did not report {expected}; got:\n{dump:#?}"
        ),
        None => assert!(
            dump.is_empty(),
            "check unexpectedly reported errors: {dump:#?}"
        ),
    }

    // --- ls
    match repo.node_from_snapshot_path(&snap_expr, |_| true) {
        Ok(node) => {
            let names: Vec<String> = repo
                .ls(&node, &TreeStreamerOptions::default())?
                .map(|entry| match entry {
                    Ok((path, _)) => path.to_string_lossy().into_owned(),
                    Err(err) => format!("ERR {err}"),
                })
                .collect();
            println!("ls: {names:?}");
        }
        Err(err) => println!("ls(node): ERR {err}"),
    }

    // --- restore (before repair: snapshot still addressed by its crafted id).
    // A crafted tree may legitimately break restore at any stage (e.g. a
    // dangling blob reference trips an Internal "should be there" invariant);
    // record the failure mode and continue to repair.
    let restore_src = tempdir()?;
    let restore_outcome = (|| -> Result<()> {
        let node = repo.node_from_snapshot_path(&snap_expr, |_| true)?;
        let dest = LocalDestination::new(restore_src.path().to_str().expect("utf-8"), true, false)?;
        let restore_opts = RestoreOptions::default();
        let ls = repo.ls(&node, &TreeStreamerOptions::default())?;
        let plan = repo.prepare_restore(&restore_opts, ls.clone(), &dest, false)?;
        repo.restore(plan, &restore_opts, ls, &dest)?;
        let mut restored: Vec<String> = Vec::new();
        walk(restore_src.path(), "", &mut restored)?;
        println!("restore: Ok, output: {restored:?}");
        Ok(())
    })();
    if let Err(err) = restore_outcome {
        let msg = err.to_string();
        println!("restore: ERR {err}");
        if let Some(expected) = expected_restore_err {
            assert!(
                msg.contains(expected),
                "restore error did not mention {expected:?}: {msg}"
            );
        }
    } else if let Some(expected) = expected_restore_err {
        panic!("restore unexpectedly succeeded; expected an error mentioning {expected:?}");
    }

    // --- repair snapshots (delete=false: keep the crafted snapshot)
    let all_snaps = repo.get_all_snapshots()?;
    let repair_opts = RepairSnapshotsOptions::default().delete(false);
    match repo.repair_snapshots(&repair_opts, all_snaps, false) {
        Ok(()) => println!("repair: Ok"),
        Err(err) => println!("repair: ERR {err}"),
    }

    // --- post-repair state: every snapshot, its tags and its listing
    let reopened = Repository::new(&options, &backends)?
        .open(&creds)?
        .to_indexed()?;
    for s in reopened.get_all_snapshots()? {
        let expr = format!("{}:", s.id);
        let listing = match reopened.node_from_snapshot_path(&expr, |_| true) {
            Ok(node) => {
                let names: Vec<String> = reopened
                    .ls(&node, &TreeStreamerOptions::default())
                    .map_or_else(
                        |err| vec![format!("ERR {err}")],
                        |entries| {
                            entries
                                .map(|entry| match entry {
                                    Ok((path, _)) => path.to_string_lossy().into_owned(),
                                    Err(err) => format!("ERR {err}"),
                                })
                                .collect()
                        },
                    );
                format!("{names:?}")
            }
            Err(err) => format!("ERR {err}"),
        };
        println!(
            "post-repair snapshot {} tags={:?} original={:?}: {listing}",
            s.id, s.tags, s.original
        );
    }
    Ok(())
}

#[test]
fn probe_file_has_no_content() -> Result<()> {
    probe(
        "file_no_content",
        vec![file_node("nofile", 5)],
        Some("FileHasNoContent"),
        Some("doesn't have a content"),
    )
}

#[test]
fn probe_file_blob_null_id() -> Result<()> {
    let mut node = file_node("nullid", 5);
    node.content = Some(vec![DataId::default()]);
    probe(
        "file_blob_null_id",
        vec![node],
        Some("FileBlobHasNullId"),
        None,
    )
}

#[test]
fn probe_file_blob_not_in_index() -> Result<()> {
    let mut node = file_node("missing", 5);
    node.content = Some(vec![data_id(&"aa".repeat(32))]);
    probe(
        "file_blob_not_in_index",
        vec![node],
        Some("FileBlobNotInIndex"),
        None,
    )
}

#[test]
fn probe_dir_no_subtree() -> Result<()> {
    probe(
        "dir_no_subtree",
        vec![dir_node("nodir")],
        Some("NoSubTree"),
        None,
    )
}

#[test]
fn probe_dir_null_subtree() -> Result<()> {
    let mut node = dir_node("nullsub");
    node.subtree = Some(TreeId::default());
    probe("dir_null_subtree", vec![node], Some("NullSubTree"), None)
}

#[test]
fn probe_dir_subtree_missing_in_index() -> Result<()> {
    let mut node = dir_node("missingsub");
    node.subtree = Some(data_id_tree(&"bb".repeat(32)));
    probe(
        "dir_subtree_missing_in_index",
        vec![node],
        Some("SubTreeMissingInIndex"),
        None,
    )
}

#[test]
fn probe_file_size_mismatch() -> Result<()> {
    // blob id of file.txt ("hello probe\n" -> single chunk, 11 B)
    let blob = DataId::from(hash(b"hello probe\n"));
    let mut node = file_node("short", 100);
    node.content = Some(vec![blob]);
    // check does not verify file size against content length (blind spot),
    // so expect NO check error; restore must refuse the inconsistent file.
    probe(
        "file_size_mismatch",
        vec![node],
        None,
        Some("content adds up to"),
    )
}

fn data_id_tree(hex: &str) -> TreeId {
    hex.parse().expect("valid hex tree id")
}

// ---------------------------------------------------------------------------
// Chaos probe: random node shapes through check/ls/restore/repair. No panic
// is allowed in any operation (a panic on a crafted-but-crypto-valid repo is
// a finding); non-panic anomalies are printed for triage. Deterministic:
// fixed LCG seed.
// ---------------------------------------------------------------------------

/// xorshift64* — deterministic, dependency-free.
struct Lcg(u64);

impl Lcg {
    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn pick<T: Clone>(&mut self, pool: &[T]) -> T {
        let idx =
            usize::try_from(self.next_u64() % u64::try_from(pool.len()).expect("non-empty pool"))
                .expect("pool length fits usize");
        pool[idx].clone()
    }
}

const CHAOS_CASES: u64 = 48;

#[test]
#[allow(clippy::print_stdout, clippy::too_many_lines)]
fn probe_chaos_no_panic() {
    // Exploration knobs (test-only): override seed / case count via env.
    let seed = std::env::var("CHAOS_SEED")
        .ok()
        .and_then(|v| u64::from_str_radix(&v, 16).ok())
        .unwrap_or(0x0BAD_C0DE_DEAD_BEEF);
    let cases = std::env::var("CHAOS_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(CHAOS_CASES);
    let mut lcg = Lcg(seed);
    let mut panics: Vec<(u64, String)> = Vec::new();

    for case in 0..cases {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_chaos_case(&mut lcg, case)
        }));
        match result {
            Ok(Ok(summary)) => println!("chaos case {case}: {summary}"),
            Ok(Err(err)) => println!("chaos case {case}: SETUP/OP ERR {err}"),
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "<non-string payload>".to_string());
                panics.push((case, msg));
            }
        }
    }

    assert!(panics.is_empty(), "panic(s) in chaos probe: {panics:#?}");
}

fn chaos_nodes(lcg: &mut Lcg, valid_blob: DataId, valid_tree: TreeId) -> Vec<Node> {
    let names: Vec<String> = vec![
        String::new(),
        "..".into(),
        ".".into(),
        "a/b".into(),
        "../esc".into(),
        "ünïcodé".into(),
        "nul\0name".into(),
        ".hidden".into(),
        "x".repeat(255),
        "x".repeat(300),
    ];
    let count = 1 + lcg.next_u64() % 3;
    let mut nodes = Vec::new();
    for _ in 0..count {
        let name = lcg.pick(&names);
        let tpe = lcg.pick(&[
            NodeType::File,
            NodeType::Dir,
            NodeType::Symlink {
                linktarget: "t".into(),
                linktarget_raw: None,
            },
            NodeType::Fifo,
            NodeType::Socket,
        ]);
        let size = lcg.pick(&[0u64, 1, 5, 12, 100, u64::MAX]);
        let mut node = Node::new_node(
            std::ffi::OsStr::new(&name),
            tpe,
            Metadata {
                size,
                ..Default::default()
            },
        );
        match lcg.pick(&[0u8; 7]) {
            0 => {} // content: None
            1 => node.content = Some(vec![]),
            2 => node.content = Some(vec![valid_blob]),
            3 => node.content = Some(vec![DataId::default()]),
            4 => node.content = Some(vec![data_id(&"aa".repeat(32))]),
            5 => node.content = Some(vec![valid_blob, valid_blob]),
            _ => node.content = Some(vec![data_id(&"cc".repeat(32)), DataId::default()]),
        }
        match lcg.pick(&[0u8; 5]) {
            0 => {} // subtree: None
            1 => node.subtree = Some(TreeId::default()),
            2 => node.subtree = Some(data_id_tree(&"bb".repeat(32))),
            3 => node.subtree = Some(valid_tree),
            _ => node.subtree = Some(data_id_tree(&"dd".repeat(32))),
        }
        nodes.push(node);
    }
    nodes
}

fn run_chaos_case(lcg: &mut Lcg, _case: u64) -> Result<String> {
    // --- setup (same shape as probe())
    let dir = tempdir()?;
    let cache = dir.path().join("cache");
    let backends = RepositoryBackends::new(Arc::new(MemBackend::default()), None);
    let options = RepositoryOptions::default().cache_dir(cache);
    let creds = Credentials::password("chaos");
    let src = tempdir()?;
    fs::write(src.path().join("file.txt"), b"hello probe\n")?;

    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;
    let snap0 = repo.backup(
        &BackupOptions::default().as_path(PathBuf::from("root")),
        &paths,
        SnapshotOptions::default().to_snapshot()?,
    )?;
    let root_tree = snap0.tree;
    let valid_blob = DataId::from(hash(b"hello probe\n"));
    let repo = repo.to_indexed()?;

    // --- plant the random tree
    let mut crafted = Tree::new();
    for n in chaos_nodes(lcg, valid_blob, root_tree) {
        crafted.add(n);
    }
    let be = repo.dbe();
    let modifier = TreeModifier::new(be, repo.index(), repo.config(), false)?;
    let mut planter = Planter { tree: crafted };
    let change = modifier.modify_tree(PathBuf::new(), root_tree, &mut planter)?;
    modifier.finalize()?;
    let ModifierChange::Changed(crafted_tree) = change else {
        anyhow::bail!("planting failed: {change:?}");
    };

    let be = repo.dbe();
    let mut snap = snap0.clone();
    snap.tree = crafted_tree;
    snap.original = Some(snap0.id);
    let crafted_snap = be.save_file(&snap)?;

    let repo = Repository::new(&options, &backends)?
        .open(&creds)?
        .to_indexed()?;
    let snap_expr = format!("{crafted_snap}:");

    // --- operations; panics propagate to the case's catch_unwind
    let check_error_count = repo.check(CheckOptions::default())?.0.len();

    let ls_out: Result<Vec<String>, String> =
        match repo.node_from_snapshot_path(&snap_expr, |_| true) {
            Ok(node) => repo
                .ls(&node, &TreeStreamerOptions::default())
                .map(|entries| {
                    entries
                        .map(|e| {
                            e.map_or_else(
                                |e| format!("ERR {e}"),
                                |(p, _)| p.to_string_lossy().into_owned(),
                            )
                        })
                        .collect()
                })
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };

    let restore_out: Result<(), String> = (|| {
        let dest_dir = tempdir().map_err(|e| e.to_string())?;
        let node = repo
            .node_from_snapshot_path(&snap_expr, |_| true)
            .map_err(|e| e.to_string())?;
        let dest = LocalDestination::new(dest_dir.path().to_str().expect("utf-8"), true, false)
            .map_err(|e| e.to_string())?;
        let opts = RestoreOptions::default();
        let ls = repo
            .ls(&node, &TreeStreamerOptions::default())
            .map_err(|e| e.to_string())?;
        let plan = repo
            .prepare_restore(&opts, ls.clone(), &dest, false)
            .map_err(|e| e.to_string())?;
        repo.restore(plan, &opts, ls, &dest)
            .map_err(|e| e.to_string())
    })();

    let repair_out = repo
        .repair_snapshots(
            &RepairSnapshotsOptions::default().delete(false),
            repo.get_all_snapshots()?,
            false,
        )
        .map_err(|e| e.to_string());

    let short = |r: &Result<(), String>| match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("err({:.70})", e.replace('\n', " ")),
    };
    Ok(format!(
        "check_errors={} ls={} restore={} repair={}",
        check_error_count,
        ls_out.as_ref().map_or_else(
            |e| format!("err({:.50})", e.replace('\n', " ")),
            |v| format!("{} entries", v.len())
        ),
        short(&restore_out),
        short(&repair_out),
    ))
}

/// Plant a random tree (plus optional extra nodes) through the modifier and
/// return its id.
fn plant_random<S: crate::repository::IndexedFull>(
    lcg: &mut Lcg,
    repo: &Repository<S>,
    root: TreeId,
    extra_nodes: Vec<Node>,
) -> RusticResult<TreeId> {
    let valid_blob = DataId::from(hash(b"hello probe\n"));
    let mut crafted = Tree::new();
    for n in extra_nodes {
        crafted.add(n);
    }
    for n in chaos_nodes(lcg, valid_blob, root) {
        crafted.add(n);
    }
    let be = repo.dbe();
    let modifier = TreeModifier::new(be, repo.index(), repo.config(), false)?;
    let mut planter = Planter { tree: crafted };
    let change = modifier.modify_tree(PathBuf::new(), root, &mut planter)?;
    modifier.finalize()?;
    match change {
        ModifierChange::Changed(id) => Ok(id),
        other => Err(RusticError::new(
            ErrorKind::Internal,
            format!("planting failed: {other:?}"),
        )),
    }
}

fn dir_with_subtree(name: &str, sub: TreeId) -> Node {
    let mut node = Node::new_node(
        std::ffi::OsStr::new(name),
        NodeType::Dir,
        Metadata::default(),
    );
    node.subtree = Some(sub);
    node
}

/// Chaos with nested crafted subtrees: depth-3 planting (random inner tree,
/// mid tree referencing it via a dir node, outer referencing the mid)
/// exercises recursive descent and the streamer's multi-tree walk.
#[test]
#[allow(clippy::print_stdout)]
fn probe_chaos_nested_no_panic() {
    let mut lcg = Lcg(0x4E_53_7E_4D_12_34_56_78);
    let mut panics: Vec<(u64, String)> = Vec::new();

    for case in 0..12 {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_nested_case(&mut lcg, case)
        }));
        match result {
            Ok(Ok(summary)) => println!("nested case {case}: {summary}"),
            Ok(Err(err)) => println!("nested case {case}: SETUP/OP ERR {err}"),
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "<non-string payload>".to_string());
                panics.push((case, msg));
            }
        }
    }

    assert!(
        panics.is_empty(),
        "panic(s) in nested chaos probe: {panics:#?}"
    );
}

fn run_nested_case(lcg: &mut Lcg, _case: u64) -> Result<String> {
    let dir = tempdir()?;
    let cache = dir.path().join("cache");
    let backends = RepositoryBackends::new(Arc::new(MemBackend::default()), None);
    let options = RepositoryOptions::default().cache_dir(cache);
    let creds = Credentials::password("nested-chaos");
    let src = tempdir()?;
    fs::write(src.path().join("file.txt"), b"hello probe\n")?;

    let repo = Repository::new(&options, &backends)?
        .init(&creds, &KeyOptions::default(), &ConfigOptions::default())?
        .to_indexed_ids()?;
    let paths = PathList::from_iter(Some(src.path().to_path_buf())).sanitize()?;
    let snap0 = repo.backup(
        &BackupOptions::default().as_path(PathBuf::from("root")),
        &paths,
        SnapshotOptions::default().to_snapshot()?,
    )?;
    let root_tree = snap0.tree;
    let repo = repo.to_indexed()?;

    // depth-3 planting
    let inner = plant_random(lcg, &repo, root_tree, Vec::new())?;
    let mid = plant_random(lcg, &repo, root_tree, vec![dir_with_subtree("mid", inner)])?;
    let outer = plant_random(lcg, &repo, root_tree, vec![dir_with_subtree("outer", mid)])?;

    let be = repo.dbe();
    let mut snap = snap0.clone();
    snap.tree = outer;
    snap.original = Some(snap0.id);
    let crafted_snap = be.save_file(&snap)?;

    let repo = Repository::new(&options, &backends)?
        .open(&creds)?
        .to_indexed()?;
    let snap_expr = format!("{crafted_snap}:");

    let check_error_count = repo.check(CheckOptions::default())?.0.len();

    let ls_out: Result<usize, String> = match repo.node_from_snapshot_path(&snap_expr, |_| true) {
        Ok(node) => repo
            .ls(&node, &TreeStreamerOptions::default())
            .map(Iterator::count)
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };

    let restore_out: Result<(), String> = (|| {
        let dest_dir = tempdir().map_err(|e| e.to_string())?;
        let node = repo
            .node_from_snapshot_path(&snap_expr, |_| true)
            .map_err(|e| e.to_string())?;
        let dest = LocalDestination::new(dest_dir.path().to_str().expect("utf-8"), true, false)
            .map_err(|e| e.to_string())?;
        let opts = RestoreOptions::default();
        let ls = repo
            .ls(&node, &TreeStreamerOptions::default())
            .map_err(|e| e.to_string())?;
        let plan = repo
            .prepare_restore(&opts, ls.clone(), &dest, false)
            .map_err(|e| e.to_string())?;
        repo.restore(plan, &opts, ls, &dest)
            .map_err(|e| e.to_string())
    })();

    let repair_out = repo
        .repair_snapshots(
            &RepairSnapshotsOptions::default().delete(false),
            repo.get_all_snapshots()?,
            false,
        )
        .map_err(|e| e.to_string());

    let short = |r: &Result<(), String>| match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("err({:.70})", e.replace('\n', " ")),
    };
    Ok(format!(
        "check_errors={check_error_count} ls={} restore={} repair={}",
        ls_out.map_or_else(
            |e| format!("err({:.50})", e.replace('\n', " ")),
            |n| format!("{n} entries")
        ),
        short(&restore_out),
        short(&repair_out),
    ))
}
