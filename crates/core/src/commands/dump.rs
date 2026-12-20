use std::{io::Write, thread::scope};

use pariter::IteratorExt;

use crate::{
    backend::node::{Node, NodeType},
    blob::{BlobId, BlobType, DataId},
    error::{ErrorKind, RusticError, RusticResult},
    index::ReadIndex,
    repository::{IndexedFull, Repository},
};

/// Dumps the contents of a file.
///
/// # Type Parameters
///
/// * `S` - The type of the indexed tree.
///
/// # Arguments
///
/// * `repo` - The repository to read from.
/// * `node` - The node to dump.
/// * `w` - The writer to write to.
///
/// # Errors
///
/// * If the node is not a file.
/// * If a blob cannot be fetched from the backend.
/// * If writing to `w` fails.
/// * If the file node has no content but the snapshot stores a non-zero size.
pub(crate) fn dump<S: IndexedFull>(
    repo: &Repository<S>,
    node: &Node,
    w: &mut impl Write,
) -> RusticResult<()> {
    if node.node_type != NodeType::File {
        return Err(RusticError::new(
            ErrorKind::Unsupported,
            "Dump is not supported for non-file node types `{node_type}`. You could try to use `cat` instead.",
        )
        .attach_context("node_type", node.node_type.to_string()));
    }

    let Some(content) = node.content.as_ref() else {
        // a file node without content dumps nothing: only legitimate when the
        // stored size is 0 (empty file), else the empty output would pass as
        // a full dump at rc=0
        ensure_content_matches_size(node)?;
        return Ok(());
    };

    // Single-blob files have nothing to overlap, so skip the worker setup.
    if content.len() < 2 {
        return dump_sequential(repo, content, w);
    }

    let index_entries: Vec<_> = content
        .iter()
        .map(|id| {
            repo.index().get_data(id).ok_or_else(|| {
                RusticError::new(ErrorKind::Internal, "Data Blob `{id}`  not found in index")
                    .attach_context("id", id.to_string())
            })
        })
        .collect::<RusticResult<_>>()?;

    let be = repo.dbe();
    scope(|s| -> RusticResult<()> {
        index_entries
            .iter()
            .parallel_map_scoped(s, |ie| ie.read_data(be))
            .try_for_each(|res| write_blob(w, &res?))
    })
}

fn dump_sequential<S: IndexedFull>(
    repo: &Repository<S>,
    content: &[DataId],
    w: &mut impl Write,
) -> RusticResult<()> {
    for id in content {
        let data = repo.get_blob_cached(&BlobId::from(**id), BlobType::Data)?;
        write_blob(w, &data)?;
    }
    Ok(())
}

fn write_blob(w: &mut impl Write, data: &[u8]) -> RusticResult<()> {
    w.write_all(data).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to write data to writer.",
            err,
        )
    })
}

/// A file node without content must not pass as a full (empty) dump unless
/// the snapshot really stores an empty file.
fn ensure_content_matches_size(node: &Node) -> RusticResult<()> {
    if node.meta.size != 0 {
        return Err(RusticError::new(
            ErrorKind::Internal,
            "File node has no content but the snapshot stores {size} bytes (incomplete content)",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use {super::*, crate::repofile::Metadata, std::ffi::OsStr};

    #[test]
    fn dump_missing_content_must_not_pass_as_empty() -> RusticResult<()> {
        let mut node = Node::new_node(OsStr::new("f"), NodeType::File, Metadata::default());
        node.meta.size = 10;
        node.content = None;
        assert!(
            ensure_content_matches_size(&node).is_err(),
            "missing content with stored size must not dump empty at rc=0"
        );
        node.meta.size = 0;
        ensure_content_matches_size(&node)?;
        Ok(())
    }
}
