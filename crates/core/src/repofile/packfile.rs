use std::num::NonZeroU32;

use binrw::{BinRead, BinWrite, io::Cursor};
use log::trace;

use crate::{
    backend::{FileType, decrypt::DecryptReadBackend},
    blob::{BlobLocation, BlobType},
    error::{ErrorKind, RusticError, RusticResult},
    id::Id,
    impl_repoid,
    repofile::indexfile::{IndexBlob, IndexPack},
};

/// [`PackFileErrorKind`] describes the errors that can be returned for `PackFile`s
#[derive(thiserror::Error, Debug, displaydoc::Display)]
#[non_exhaustive]
pub enum PackFileErrorKind {
    /// Failed reading binary representation of the pack header: `{0:?}`
    ReadingBinaryRepresentationFailed(binrw::Error),
    /// Failed writing binary representation of the pack header: `{0:?}`
    WritingBinaryRepresentationFailed(binrw::Error),
}

pub(crate) type PackFileResult<T> = Result<T, PackFileErrorKind>;

impl_repoid!(PackId, FileType::Pack);

pub(super) mod constants {
    // 32 equals the size of the crypto overhead
    // TODO: use from crypto mod
    /// The overhead of compression and encryption
    pub(super) const COMP_OVERHEAD: u32 = 32;
    /// The length of the length field within the pack header
    pub(super) const LENGTH_LEN: u32 = 4;
}

/// The length field within the pack header (which is the total length of the pack header)
#[derive(BinWrite, BinRead, Debug, Clone, Copy)]
#[brw(little)]
pub struct PackHeaderLength(pub u32);

impl PackHeaderLength {
    /// Create a new [`PackHeaderLength`] from a [`u32`]
    ///
    /// # Arguments
    ///
    /// * `len` - The length of the pack header
    #[must_use]
    pub(crate) const fn from_u32(len: u32) -> Self {
        Self(len)
    }

    /// Convert this pack header length into a [`u32`]
    #[must_use]
    pub(crate) const fn to_u32(self) -> u32 {
        self.0
    }

    /// Read pack header length from binary representation
    ///
    /// # Arguments
    ///
    /// * `data` - The binary representation of the pack header length
    ///
    /// # Errors
    ///
    /// * If reading the binary representation failed
    pub(crate) fn from_binary(data: &[u8]) -> PackFileResult<Self> {
        let mut reader = Cursor::new(data);
        Self::read(&mut reader).map_err(PackFileErrorKind::ReadingBinaryRepresentationFailed)
    }

    /// Generate the binary representation of the pack header length
    ///
    /// # Errors
    ///
    /// * If writing the binary representation failed
    pub(crate) fn to_binary(self) -> PackFileResult<Vec<u8>> {
        let mut writer = Cursor::new(Vec::with_capacity(4));
        self.write(&mut writer)
            .map_err(PackFileErrorKind::WritingBinaryRepresentationFailed)?;
        Ok(writer.into_inner())
    }
}

/// An entry in the pack header
#[derive(BinRead, BinWrite, Debug, Clone, Copy)]
#[brw(little)]
pub enum HeaderEntry {
    /// Entry for an uncompressed data blob
    #[brw(magic(0u8))]
    Data {
        /// Lengths within a packfile
        len: u32,
        /// Id of data blob
        id: Id,
    },

    /// Entry for an uncompressed tree blob
    #[brw(magic(1u8))]
    Tree {
        /// Lengths within a packfile
        len: u32,
        /// Id of tree blob
        id: Id,
    },

    /// Entry for a compressed data blob
    #[brw(magic(2u8))]
    CompData {
        /// Lengths within a packfile
        len: u32,
        /// Raw blob length without compression/encryption
        len_data: u32,
        /// Id of compressed data blob
        id: Id,
    },

    /// Entry for a compressed tree blob
    #[brw(magic(3u8))]
    CompTree {
        /// Lengths within a packfile
        len: u32,
        /// Raw blob length without compression/encryption
        len_data: u32,
        /// Id of compressed tree blob
        id: Id,
    },
}

impl HeaderEntry {
    /// The length of an uncompressed header entry
    const ENTRY_LEN: u32 = 37;

    /// The length of a compressed header entry
    pub(crate) const ENTRY_LEN_COMPRESSED: u32 = 41;

    /// Read a [`HeaderEntry`] from an [`IndexBlob`]
    ///
    /// # Arguments
    ///
    /// * `blob` - The [`IndexBlob`] to read from
    fn from_blob(blob: &IndexBlob) -> Self {
        let len = blob.location.length;
        let id = *blob.id;
        match (blob.location.uncompressed_length, blob.tpe) {
            (None, BlobType::Data) => Self::Data { len, id },
            (None, BlobType::Tree) => Self::Tree { len, id },
            (Some(len_data), BlobType::Data) => Self::CompData {
                len,
                len_data: len_data.get(),
                id,
            },
            (Some(len_data), BlobType::Tree) => Self::CompTree {
                len,
                len_data: len_data.get(),
                id,
            },
        }
    }

    /// The length of this header entry
    const fn length(&self) -> u32 {
        match &self {
            Self::Data { .. } | Self::Tree { .. } => Self::ENTRY_LEN,
            Self::CompData { .. } | Self::CompTree { .. } => Self::ENTRY_LEN_COMPRESSED,
        }
    }

    /// Convert this header entry into a [`BlobLocation`]
    ///
    /// # Arguments
    ///
    /// * `offset` - The offset of the blob
    fn into_location(self, offset: u32) -> BlobLocation {
        match self {
            Self::Data { len, .. } | Self::Tree { len, .. } => BlobLocation {
                offset,
                length: len,
                uncompressed_length: None,
            },
            Self::CompData { len, len_data, .. } | Self::CompTree { len, len_data, .. } => {
                BlobLocation {
                    offset,
                    length: len,
                    uncompressed_length: NonZeroU32::new(len_data),
                }
            }
        }
    }

    /// Convert this header entry into a [`IndexBlob`]
    ///
    /// # Arguments
    ///
    /// * `offset` - The offset of the blob
    fn into_blob(self, offset: u32) -> IndexBlob {
        match self {
            Self::Tree { id, .. } | Self::CompTree { id, .. } => IndexBlob {
                id: id.into(),
                tpe: BlobType::Tree,
                location: self.into_location(offset),
            },
            Self::Data { id, .. } | Self::CompData { id, .. } => IndexBlob {
                id: id.into(),
                tpe: BlobType::Data,
                location: self.into_location(offset),
            },
        }
    }
}

/// Header of the pack file
#[derive(Debug, Clone)]
pub struct PackHeader(pub Vec<IndexBlob>);

impl PackHeader {
    /// Create a new [`PackHeader`] from a [`IndexPack`]
    ///
    /// # Arguments
    ///
    /// * `pack` - The binary representation of the pack header
    ///
    /// # Errors
    ///
    /// * If reading the binary representation failed
    pub(crate) fn from_binary(pack: &[u8]) -> PackFileResult<Self> {
        let mut reader = Cursor::new(pack);
        let mut offset = 0;
        let mut blobs = Vec::new();
        loop {
            let blob = match HeaderEntry::read(&mut reader) {
                Ok(entry) => entry.into_blob(offset),
                Err(err) if err.is_eof() => break,
                Err(err) => return Err(PackFileErrorKind::ReadingBinaryRepresentationFailed(err)),
            };
            offset += blob.location.length;
            blobs.push(blob);
        }
        Ok(Self(blobs))
    }

    /// Read the pack header directly from a packfile using the backend
    ///
    /// # Arguments
    ///
    /// * `be` - The backend to use
    /// * `id` - The id of the packfile
    /// * `size_hint` - The size hint for the pack header
    /// * `pack_size` - The size of the packfile
    ///
    /// # Errors
    ///
    /// * If reading the binary representation failed
    /// * If the header length is too large
    /// * If the header length does not match the header contents
    /// * If the pack size computed from the header does not match the real pack file size
    pub(crate) fn from_file(
        be: &impl DecryptReadBackend,
        id: PackId,
        size_hint: Option<u32>,
        pack_size: u32,
    ) -> RusticResult<Self> {
        // guess the header size from size_hint and pack_size
        // If the guess is too small, we have to re-read. If the guess is too large, we have to have read too much
        // but this should normally not matter too much. So we try to overguess here...
        let size_guess = size_hint.unwrap_or(0);

        // read (guessed) header + length field
        let read_size = size_guess + constants::LENGTH_LEN;
        let offset = pack_size - read_size;
        let mut data = be.read_partial(FileType::Pack, &id, false, offset, read_size)?;

        // a backend may deliver fewer bytes than requested (short/torn read,
        // lying range response): the header-length field at the tail would be
        // missing and `split_off(size_guess)` below would panic. Report it as a
        // clean error; the repair caller treats an unreadable header as "remove
        // from index".
        if u32::try_from(data.len()).unwrap_or(u32::MAX) < read_size {
            return Err(RusticError::new(
                ErrorKind::Repository,
                format!(
                    "pack {id}: returned truncated data reading the header: expected at least {read_size} bytes, got {}",
                    data.len()
                ),
            ));
        }

        // get header length from the file
        let size_real = PackHeaderLength::from_binary(&data.split_off(size_guess as usize))
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Internal,
                    "Reading pack header length failed",
                    err,
                )
            })?
            .to_u32();
        trace!("header size: {size_real}");

        if size_real + constants::LENGTH_LEN > pack_size {
            return Err(RusticError::new(
                ErrorKind::Internal,
                "Read header length `{size_real}` + `{length}` is larger than `{pack_size}`!",
            )
            .attach_context("size_real", size_real.to_string())
            .attach_context("pack_size", pack_size.to_string())
            .attach_context("length", constants::LENGTH_LEN.to_string()));
        }

        // now read the header
        let data = if size_real <= size_guess {
            // header was already read
            data.split_off((size_guess - size_real) as usize)
        } else {
            // size_guess was too small; we have to read again
            let offset = pack_size - size_real - constants::LENGTH_LEN;
            be.read_partial(FileType::Pack, &id, false, offset, size_real)?
        };

        // the (re-)read header can also be short (same fault): `decrypt`/
        // `from_binary` would then read past the buffer. Report it cleanly.
        if u32::try_from(data.len()).unwrap_or(u32::MAX) < size_real {
            return Err(RusticError::new(
                ErrorKind::Repository,
                format!(
                    "pack {id}: returned truncated data reading the header body: expected at least {size_real} bytes, got {}",
                    data.len()
                ),
            ));
        }

        let header = Self::from_binary(&be.decrypt(&data)?).map_err(|err| {
            RusticError::with_source(ErrorKind::Internal, "Reading pack header failed.", err)
        })?;

        if header.size() != size_real {
            return Err(RusticError::new(
                ErrorKind::Internal,
                "Read header length doesn't match header contents!",
            )
            .attach_context("size_real", size_real.to_string())
            .attach_context("size_computed", header.size().to_string()));
        }

        if header.pack_size() != pack_size {
            return Err(RusticError::new(
                ErrorKind::Internal,
                "pack size `{size_computed}` computed from header doesn't match real pack file size `{size_real}`!",
            )
            .attach_context("size_real", pack_size.to_string())
            .attach_context("size_computed", header.pack_size().to_string()));
        }

        Ok(header)
    }

    /// Convert this [`PackHeader`] into a [`Vec`] of [`IndexBlob`]s
    // Clippy lint: Destructor for [`PackHeader`] cannot be evaluated at compile time
    #[allow(clippy::missing_const_for_fn)]
    #[must_use]
    pub(crate) fn into_blobs(self) -> Vec<IndexBlob> {
        self.0
    }

    /// Calculate the pack header size from the contained blobs
    fn size(&self) -> u32 {
        PackHeaderRef(&self.0).size()
    }

    /// Calculate the pack size from the contained blobs
    fn pack_size(&self) -> u32 {
        PackHeaderRef(&self.0).pack_size()
    }
}

/// As [`PackHeader`], but utilizing a reference instead
#[derive(Debug, Clone)]
pub struct PackHeaderRef<'a>(pub &'a [IndexBlob]);

impl<'a> PackHeaderRef<'a> {
    /// Create a new [`PackHeaderRef`] from a [`IndexPack`]
    ///
    /// # Arguments
    ///
    /// * `pack` - The [`IndexPack`] to create the [`PackHeaderRef`] from
    #[must_use]
    pub(crate) fn from_index_pack(pack: &'a IndexPack) -> Self {
        Self(&pack.blobs)
    }

    /// Calculate the pack header size from the contained blobs
    #[must_use]
    pub(crate) fn size(&self) -> u32 {
        self.0.iter().fold(constants::COMP_OVERHEAD, |acc, blob| {
            acc + HeaderEntry::from_blob(blob).length()
        })
    }

    /// Calculate the pack size from the contained blobs
    #[must_use]
    pub(crate) fn pack_size(&self) -> u32 {
        self.0.iter().fold(
            constants::COMP_OVERHEAD + constants::LENGTH_LEN,
            |acc, blob| acc + blob.location.length + HeaderEntry::from_blob(blob).length(),
        )
    }

    /// Generate the binary representation of the pack header
    ///
    /// # Errors
    ///
    /// * If writing the binary representation failed
    pub(crate) fn to_binary(&self) -> PackFileResult<Vec<u8>> {
        let mut writer = Cursor::new(Vec::with_capacity(self.size() as usize));
        // collect header entries
        for blob in self.0 {
            HeaderEntry::from_blob(blob)
                .write(&mut writer)
                .map_err(PackFileErrorKind::WritingBinaryRepresentationFailed)?;
        }
        Ok(writer.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;

    use super::*;
    use crate::{
        BytesList,
        backend::{ReadBackend, WriteBackend, decrypt::DecryptBackend},
        crypto::aespoly1305::Key,
    };

    /// a backend that delivers fewer bytes than requested (short/torn read,
    /// lying range response) must be reported as a clean error, not panicked on
    struct ShortReadBackend;

    impl Clone for ShortReadBackend {
        fn clone(&self) -> Self {
            Self
        }
    }

    impl ReadBackend for ShortReadBackend {
        fn location(&self) -> String {
            "short-read-test".to_string()
        }
        fn list_with_size(&self, _tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
            Ok(Vec::new())
        }
        fn read_full(&self, _tpe: FileType, _id: &Id) -> RusticResult<Bytes> {
            Ok(Bytes::new())
        }
        fn read_partial(
            &self,
            _tpe: FileType,
            _id: &Id,
            _cacheable: bool,
            _offset: u32,
            length: u32,
        ) -> RusticResult<Bytes> {
            // deliver half of what was requested
            Ok(Bytes::from(vec![0; length as usize / 2]))
        }
        fn warmup_path(&self, _tpe: FileType, _id: &Id) -> String {
            String::new()
        }
    }

    impl WriteBackend for ShortReadBackend {
        fn write_bytes(
            &self,
            _tpe: FileType,
            _id: &Id,
            _cacheable: bool,
            _content: BytesList,
        ) -> RusticResult<()> {
            unimplemented!("read-only test backend")
        }
        fn remove(&self, _tpe: FileType, _id: &Id, _cacheable: bool) -> RusticResult<()> {
            unimplemented!("read-only test backend")
        }
    }

    /// the header-length read (`split_off(size_guess)`) must report a short read
    /// instead of panicking. RED on main: `split_off out of bounds`.
    #[test]
    fn test_pack_header_short_read_is_reported_not_panicking() {
        let be = DecryptBackend::new(Arc::new(ShortReadBackend), Key::new());
        let pack_id = PackId::from(Id::random());
        // size_hint large enough that the guessed header window exceeds the
        // (halved) returned buffer
        let err = PackHeader::from_file(&be, pack_id, Some(1000), 2000).unwrap_err();
        assert!(
            err.to_string().contains("truncated data"),
            "expected a truncated-data error, got: {err}"
        );
    }

    /// a backend whose first (header-length) read is full but whose second
    /// (header-body) read is short: exercises the `size_real` guard at :324,
    /// which the halving `ShortReadBackend` never reaches (it fails the first
    /// guard first). RED on main: the short header body panics in `decrypt` /
    /// `from_binary` (reads past the buffer).
    #[test]
    fn test_pack_header_short_body_read_is_reported_not_panicking() {
        struct ShortBodyBackend;
        impl Clone for ShortBodyBackend {
            fn clone(&self) -> Self {
                Self
            }
        }
        impl ReadBackend for ShortBodyBackend {
            fn location(&self) -> String {
                "short-body-test".to_string()
            }
            fn list_with_size(&self, _tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
                Ok(Vec::new())
            }
            fn read_full(&self, _tpe: FileType, _id: &Id) -> RusticResult<Bytes> {
                Ok(Bytes::new())
            }
            fn read_partial(
                &self,
                _tpe: FileType,
                _id: &Id,
                _cacheable: bool,
                offset: u32,
                length: u32,
            ) -> RusticResult<Bytes> {
                // first read (offset = pack_size - read_size = 1996) is full;
                // the header-body re-read (offset = pack_size - size_real - 4)
                // is short. size_real is parsed from the first read's bytes, so
                // set them to a LITTLE-endian u32 (64) -> re-read offset
                // 2000-64-4 = 1932, halved to 32 < 64 -> the :324 guard fires.
                if offset == 1996 {
                    Ok(Bytes::from(vec![64, 0, 0, 0]))
                } else if offset == 1932 {
                    Ok(Bytes::from(vec![0; 32]))
                } else {
                    Ok(Bytes::from(vec![0; length as usize]))
                }
            }
            fn warmup_path(&self, _tpe: FileType, _id: &Id) -> String {
                String::new()
            }
        }
        impl WriteBackend for ShortBodyBackend {
            fn write_bytes(
                &self,
                _tpe: FileType,
                _id: &Id,
                _cacheable: bool,
                _content: BytesList,
            ) -> RusticResult<()> {
                unimplemented!("read-only test backend")
            }
            fn remove(&self, _tpe: FileType, _id: &Id, _cacheable: bool) -> RusticResult<()> {
                unimplemented!("read-only test backend")
            }
        }

        let be = DecryptBackend::new(Arc::new(ShortBodyBackend), Key::new());
        let pack_id = PackId::from(Id::random());
        // size_hint 0 -> size_guess 0, so the first read (offset = pack_size-4,
        // length 4) is full and its 4 bytes parse as size_real; make size_real
        // large (100) so the body re-read at offset < pack_size-4 is halved to
        // 50 < 100 -> the :324 guard must fire (not the decrypt <16-byte check).
        let err = PackHeader::from_file(&be, pack_id, Some(0), 2000).unwrap_err();
        assert!(
            err.to_string().contains("truncated data"),
            "expected a truncated-data error, got: {err}"
        );
    }
}
