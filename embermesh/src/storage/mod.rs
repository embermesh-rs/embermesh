//! Async storage abstraction. Used by roles and the data store, never by
//! `meshcore`.
//!
//! Paths are rooted at the volume (`/prefs.json`, `/repeater/acl`): ZephCore's paths without the
//! `/lfs` mount point. A backend that is a real file system creates missing parent directories
//! in [`Storage::write_atomic`] (the `repeater/` directory), and must never format anything on
//! its own: [`Storage::format`] runs only when a caller asks for it.

#[cfg(any(test, feature = "ram"))]
pub mod ram;

use core::fmt;

use zeroize::Zeroize;

/// Why a storage operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreError {
    /// The file does not exist.
    NotFound,
    /// The volume (or the backend's buffer) cannot hold the data.
    NoSpace,
    /// The stored data is damaged or unreadable as the expected format.
    Corrupt,
    /// The device failed or refused the operation.
    Io,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound => "file not found",
            Self::NoSpace => "no space left",
            Self::Corrupt => "stored data is corrupt",
            Self::Io => "storage I/O error",
        })
    }
}

impl core::error::Error for StoreError {}

/// Pull-style producer of the bytes of a file, so a large file is written without ever being
/// held whole in RAM.
pub trait WriteSource {
    /// Fills the front of `buf` with the next bytes and returns how many; 0 means finished.
    ///
    /// A source must return at least 1 whenever it has data left and `buf` is non-empty.
    fn next_chunk(&mut self, buf: &mut [u8]) -> usize;
}

/// A [`WriteSource`] over a byte slice.
#[derive(Debug, Clone)]
pub struct SliceSource<'a> {
    data: &'a [u8],
}

impl<'a> SliceSource<'a> {
    /// Source that yields all of `data`.
    pub const fn new(data: &'a [u8]) -> Self {
        Self { data }
    }
}

impl WriteSource for SliceSource<'_> {
    fn next_chunk(&mut self, buf: &mut [u8]) -> usize {
        let n = self.data.len().min(buf.len());
        let (head, rest) = self.data.split_at(n);
        buf[..n].copy_from_slice(head);
        self.data = rest;
        n
    }
}

/// A [`WriteSource`] that yields fixed-size records produced one at a time by a closure.
///
/// A record that does not fit the caller's buffer is carried over to the next chunk.
pub(crate) struct RecordSource<const N: usize, F: FnMut() -> Option<[u8; N]>> {
    next: F,
    cur: [u8; N],
    pos: usize,
    len: usize,
}

impl<const N: usize, F: FnMut() -> Option<[u8; N]>> RecordSource<N, F> {
    pub(crate) fn new(next: F) -> Self {
        Self {
            next,
            cur: [0; N],
            pos: 0,
            len: 0,
        }
    }
}

impl<const N: usize, F: FnMut() -> Option<[u8; N]>> WriteSource for RecordSource<N, F> {
    fn next_chunk(&mut self, buf: &mut [u8]) -> usize {
        let mut out = 0;
        while out < buf.len() {
            if self.pos == self.len {
                match (self.next)() {
                    Some(rec) => {
                        self.cur = rec;
                        self.pos = 0;
                        self.len = N;
                    }
                    None => break,
                }
            }
            let n = (self.len - self.pos).min(buf.len() - out);
            buf[out..out + n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
            self.pos += n;
            out += n;
        }
        out
    }
}

impl<const N: usize, F: FnMut() -> Option<[u8; N]>> Drop for RecordSource<N, F> {
    fn drop(&mut self) {
        // Records can carry channel secrets; do not leave the last one on the stack.
        self.cur.zeroize();
    }
}

/// One piece of a file to overwrite: `data` goes at `offset`. See [`Storage::patch_file`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Patch<'a> {
    /// Where in the file the bytes start.
    pub offset: u32,
    /// The bytes.
    pub data: &'a [u8],
}

/// How full the volume is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageUsage {
    /// Used space, KiB.
    pub used_kb: u32,
    /// Total space, KiB.
    pub total_kb: u32,
}

/// Free space of the volume holding a file, in whole blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreeBlocks {
    /// Blocks not in use.
    pub free: u32,
    /// Bytes per block.
    pub block_size: u32,
}

/// Block size of a volume that does not say ([`Storage::block_size`]).
pub const DEFAULT_BLOCK_SIZE: u32 = 4096;

/// The boot console warning for an internal volume that cannot be mounted
/// ([`Storage::unmountable`]).
pub const UNMOUNTABLE_WARNING: &str = "WARNING: storage cannot be mounted: settings, contacts and identity will not be saved; if this board ran other firmware, flash its wipe image once (this erases the storage)\r\n";

/// Prints [`UNMOUNTABLE_WARNING`] on `console` when `storage` cannot be mounted.
pub(crate) fn warn_unmountable<S: Storage>(storage: &S, console: &mut dyn crate::link::Console) {
    if storage.unmountable() {
        console.write(UNMOUNTABLE_WARNING.as_bytes());
    }
}

/// A file store with ZephCore's `/lfs` semantics.
///
/// The futures are not required to be `Send`: embedded executors run them on one core.
#[allow(async_fn_in_trait)] // No `Send` bound is wanted; see above.
pub trait Storage {
    /// Reads up to `buf.len()` bytes at `offset`; returns the count, 0 at end of file.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] if the file does not exist, [`StoreError::Io`] on device errors.
    async fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError>;

    /// File length in bytes.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] if the file does not exist, [`StoreError::Io`] on device errors.
    async fn len(&mut self, path: &str) -> Result<u32, StoreError>;

    /// Replaces the file with everything `src` yields, power-safely: write a temporary file,
    /// sync, rename. On any error the old file is kept. Missing parent directories are created.
    ///
    /// # Errors
    ///
    /// [`StoreError::NoSpace`] if the data does not fit, [`StoreError::Io`] on device errors.
    async fn write_atomic<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError>;

    /// Overwrites the file from offset 0 with everything `src` yields, then truncates it to the
    /// new length and syncs. **Not crash-safe**: no temporary copy is made, so a power cut or
    /// error part-way leaves the new prefix followed by the old tail (ZephCore's contacts3 write
    /// on the internal volume, which cannot hold two copies, and its ACL/regions files after an
    /// unlink). On an error the file may be damaged. Creates the file (and parent directories)
    /// if missing. Never unlinks first, so a power cut cannot lose a file that already existed.
    ///
    /// # Errors
    ///
    /// [`StoreError::NoSpace`] if the data does not fit, [`StoreError::Io`] on device errors.
    async fn write_in_place<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError>;

    /// In-place write of `data` at `offset` of an existing file, with no truncation
    /// (`fs_seek` + `fs_write`). **Not crash-safe.**
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] if the file does not exist, [`StoreError::NoSpace`] if the write
    /// would not fit, [`StoreError::Io`] on device errors.
    async fn write_at(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), StoreError>;

    /// Shrinks an existing file to `len` bytes and syncs it. A power cut leaves the old length
    /// or the new one, never anything else. On a copy-on-write file system this releases the
    /// blocks past the new end without copying the ones it keeps, so it needs no free space.
    ///
    /// Growing a file is not supported: a `len` above the current length is refused and the
    /// file is left as it is. To append, use [`Storage::write_at`] at the current length.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] if the file does not exist; [`StoreError::Io`] on device errors,
    /// for a `len` above the current length, and by default (not supported).
    async fn truncate(&mut self, path: &str, len: u32) -> Result<(), StoreError> {
        let _ = (path, len);
        Err(StoreError::Io)
    }

    /// Overwrites several pieces of an existing file in one pass. The file keeps its length: a
    /// piece must lie inside it (a backend may refuse one that does not, or extend the file).
    /// `patches` are in ascending offset order and do not overlap.
    ///
    /// A copy-on-write file system rewrites every block from the first changed one to the end of
    /// the file for each separate write, so one pass costs one rewrite where a
    /// [`Storage::write_at`] per piece costs one each. The default writes the pieces one by one;
    /// a backend with a cheaper way overrides it. Whether a failure part-way leaves some pieces
    /// written is up to the backend: the caller writes all of them again.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] if the file does not exist, [`StoreError::NoSpace`] if the
    /// result would not fit, [`StoreError::Io`] on device errors.
    async fn patch_file(&mut self, path: &str, patches: &[Patch<'_>]) -> Result<(), StoreError> {
        for p in patches {
            self.write_at(path, p.offset, p.data).await?;
        }
        Ok(())
    }

    /// Bytes per block of the volume holding `path` (what ZephCore reads as the file system's
    /// `f_frsize`). The contacts chunk files hold one block of records each, so a volume with
    /// another block size chunks differently; the default is the 4 KiB of every volume this
    /// firmware ships.
    fn block_size(&self, _path: &str) -> u32 {
        DEFAULT_BLOCK_SIZE
    }

    /// Whether the volume holding `path` can hold two copies of it, so an atomic replace is
    /// preferred over [`Storage::write_in_place`] (ZephCore keeps contacts in chunk files on both volumes and no longer asks).
    fn atomic_replace_preferred(&self, _path: &str) -> bool {
        false
    }

    /// Whether the internal volume holds another firmware's data that cannot be mounted, so
    /// every read misses and every write is discarded (and is never formatted on its own). The
    /// roles print [`UNMOUNTABLE_WARNING`] at boot when this is true. The default is `false`.
    fn unmountable(&self) -> bool {
        false
    }

    /// Whether the internal volume is not in use, for whatever reason: every read then reports a
    /// missing file, and every write and removal reports success and does nothing. A caller to
    /// which that matters asks here first. The default is [`Storage::unmountable`]; a backend
    /// that sets a volume aside for another reason as well overrides it.
    fn discards_writes(&self) -> bool {
        self.unmountable()
    }

    /// Calls `visit` with the name (without the directory) of every file directly in `dir`, for
    /// example `/x`, in no particular order. Directories are left out; one that does not exist
    /// has no files.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] by default (not supported), on device errors and if the volume is not
    /// in use ([`Storage::discards_writes`]); some names can have been visited then.
    async fn list_files(
        &mut self,
        dir: &str,
        visit: &mut dyn FnMut(&str),
    ) -> Result<(), StoreError> {
        let _ = (dir, visit);
        Err(StoreError::Io)
    }

    /// Used and total space of the volume.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] by default (not supported) or on device errors.
    async fn usage(&mut self) -> Result<StorageUsage, StoreError> {
        Err(StoreError::Io)
    }

    /// Free blocks of the volume holding `path`, or `None` when the backend has no block limit
    /// worth checking (the default). A copy-on-write file system needs the new file's blocks
    /// plus a spare free while the old file is still held.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] on device errors.
    async fn free_blocks(&mut self, path: &str) -> Result<Option<FreeBlocks>, StoreError> {
        let _ = path;
        Ok(None)
    }

    /// How many blocks the volume holding `path` has, or `None` when the backend has no block limit
    /// (the default).
    fn total_blocks(&self, path: &str) -> Option<u32> {
        let _ = path;
        None
    }

    /// Whether the file holds exactly `want` (false if it cannot be read), from a backend with a
    /// cheaper way than a [`Storage::read`] per piece. `None` (the default): the caller reads it.
    #[cfg(feature = "one-mount-scans")]
    async fn file_equals(&mut self, path: &str, want: &[u8]) -> Option<bool> {
        let _ = (path, want);
        None
    }

    /// How many contact chunk files there are in a row from the first, from a backend with a
    /// cheaper way than a [`Storage::len`] per chunk. `None` (the default): the caller asks for
    /// each one.
    ///
    /// # Errors
    ///
    /// A device error while probing.
    #[cfg(feature = "one-mount-scans")]
    async fn contacts_chunk_count(&mut self) -> Result<Option<u32>, StoreError> {
        Ok(None)
    }

    /// Deletes the file.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] if the file does not exist, [`StoreError::Io`] on device errors.
    async fn remove(&mut self, path: &str) -> Result<(), StoreError>;

    /// Erases the whole volume and leaves it empty and mounted. Destructive: only on explicit
    /// user action (factory reset), never as recovery from a failed read.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the volume cannot be erased or remounted.
    async fn format(&mut self) -> Result<(), StoreError>;
}

/// A mutable borrow of a store is a store, so a role can be handed `&mut storage` without
/// giving the storage away.
impl<T: Storage> Storage for &mut T {
    async fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError> {
        (**self).read(path, offset, buf).await
    }

    async fn len(&mut self, path: &str) -> Result<u32, StoreError> {
        (**self).len(path).await
    }

    async fn write_atomic<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        (**self).write_atomic(path, src).await
    }

    async fn write_in_place<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        (**self).write_in_place(path, src).await
    }

    async fn write_at(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), StoreError> {
        (**self).write_at(path, offset, data).await
    }

    async fn patch_file(&mut self, path: &str, patches: &[Patch<'_>]) -> Result<(), StoreError> {
        (**self).patch_file(path, patches).await
    }

    async fn truncate(&mut self, path: &str, len: u32) -> Result<(), StoreError> {
        (**self).truncate(path, len).await
    }

    fn atomic_replace_preferred(&self, path: &str) -> bool {
        (**self).atomic_replace_preferred(path)
    }

    fn block_size(&self, path: &str) -> u32 {
        (**self).block_size(path)
    }

    fn unmountable(&self) -> bool {
        (**self).unmountable()
    }

    fn discards_writes(&self) -> bool {
        (**self).discards_writes()
    }

    async fn list_files(
        &mut self,
        dir: &str,
        visit: &mut dyn FnMut(&str),
    ) -> Result<(), StoreError> {
        (**self).list_files(dir, visit).await
    }

    async fn usage(&mut self) -> Result<StorageUsage, StoreError> {
        (**self).usage().await
    }

    async fn free_blocks(&mut self, path: &str) -> Result<Option<FreeBlocks>, StoreError> {
        (**self).free_blocks(path).await
    }

    fn total_blocks(&self, path: &str) -> Option<u32> {
        (**self).total_blocks(path)
    }

    #[cfg(feature = "one-mount-scans")]
    async fn file_equals(&mut self, path: &str, want: &[u8]) -> Option<bool> {
        (**self).file_equals(path, want).await
    }

    #[cfg(feature = "one-mount-scans")]
    async fn contacts_chunk_count(&mut self) -> Result<Option<u32>, StoreError> {
        (**self).contacts_chunk_count().await
    }

    async fn remove(&mut self, path: &str) -> Result<(), StoreError> {
        (**self).remove(path).await
    }

    async fn format(&mut self) -> Result<(), StoreError> {
        (**self).format().await
    }
}
