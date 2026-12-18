use std::io::Read;

mod fixed_size;
pub mod rabin;

use fixed_size::ChunkIter as FixedSizeChunkIter;
use rabin::ChunkIter as RabinChunkIter;
use rustic_cdc::Rabin64;

use crate::{
    RusticResult,
    error::{ErrorKind, RusticError},
    repofile::{ConfigFile, configfile::Chunker},
};

/// `ChunkIter` is an iterator that chunks data.
pub(crate) enum ChunkIter<R: Read + Send> {
    Rabin(Box<RabinChunkIter<R>>),
    FixedSize(FixedSizeChunkIter<R>),
}

impl<R: Read + Send> ChunkIter<R> {
    pub(crate) fn from_config(
        config: &ConfigFile,
        reader: R,
        size_hint: usize,
    ) -> RusticResult<Self> {
        // A zero chunk size is invalid for every chunker. With FixedSize it
        // makes the iterator yield no chunks at all, so every file is stored
        // with empty content while its tree node keeps the original size (silent
        // data loss). `apply_config` already rejects this on the config-command
        // path; guard here too so a crafted/corrupted repository config (which
        // bypasses `apply_config`) cannot reach the chunker with size 0.
        let chunk_size = config.chunk_size();
        if chunk_size == 0 {
            return Err(
                RusticError::new(ErrorKind::Unsupported, "Chunk size must not be zero.")
                    .attach_context("chunk_size", chunk_size.to_string()),
            );
        }

        let iter = match config.chunker() {
            Chunker::Rabin => {
                let poly = config.poly()?;
                let rabin = Rabin64::new_with_polynom(6, &poly);
                Self::Rabin(Box::new(RabinChunkIter::new(
                    rabin,
                    config.chunk_size(),
                    config.chunk_min_size(),
                    config.chunk_max_size(),
                    reader,
                    size_hint,
                )?))
            }
            Chunker::FixedSize => Self::FixedSize(FixedSizeChunkIter::new(
                config.chunk_size(),
                reader,
                size_hint,
            )),
        };
        Ok(iter)
    }
}

impl<R: Read + Send> Iterator for ChunkIter<R> {
    type Item = RusticResult<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Rabin(rabin) => rabin.next(),
            Self::FixedSize(fixed_size) => fixed_size.next(),
        }
    }
}

/// The chunk size for a sequence of zero bytes
pub(crate) fn chunk_len_zeroes(config: &ConfigFile) -> usize {
    match config.chunker() {
        // The Rabin hash of a window of zeros is 0, so runs of zeros are cut at the minimum size.
        Chunker::Rabin => config.chunk_min_size(),
        Chunker::FixedSize => config.chunk_size(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repofile::configfile::Chunker;
    use std::io::Cursor;

    fn config(chunker: Chunker, chunk_size: Option<usize>) -> ConfigFile {
        let mut config = ConfigFile::default();
        config.chunker = Some(chunker);
        config.chunk_size = chunk_size;
        config
    }

    /// A zero chunk size is rejected for the FixedSize chunker (it would yield
    /// no chunks -> silent empty storage).
    #[test]
    fn from_config_rejects_zero_chunk_size_fixed_size() {
        let config = config(Chunker::FixedSize, Some(0));
        let res = ChunkIter::from_config(&config, Cursor::new(vec![0u8; 10]), 0);
        let msg = match res {
            Ok(_) => panic!("zero chunk size must be rejected"),
            Err(err) => err.to_string(),
        };
        assert!(msg.contains("zero"), "unexpected error: {msg}");
    }

    /// A zero chunk size is rejected for the Rabin chunker too (uniform guard;
    /// rabin would otherwise fail later in `check_rabin_params`).
    #[test]
    fn from_config_rejects_zero_chunk_size_rabin() {
        let config = config(Chunker::Rabin, Some(0));
        assert!(ChunkIter::from_config(&config, Cursor::new(vec![0u8; 10]), 0).is_err());
    }

    /// A non-zero chunk size is accepted (the guard does not over-reject).
    #[test]
    fn from_config_accepts_nonzero_chunk_size() {
        let config = config(Chunker::FixedSize, Some(1024));
        assert!(ChunkIter::from_config(&config, Cursor::new(vec![0u8; 10]), 0).is_ok());
    }
}
