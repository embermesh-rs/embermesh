//! The dead-pair table on flash: `/repeater/filter`, ZephCore 1.19.1's file and format (see
//! [`crate::ext::dead_pair`]). Streamed in and out record by record, so the 1,924 bytes of the
//! largest table are never held twice.

use crate::datastore::paths;
use crate::ext::dead_pair::{DeadPairFilter, HDR_SIZE, REC_SIZE};
use crate::storage::{Storage, StoreError};

/// What reading the file found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Loaded {
    /// No file (or no way to see one): the table stays empty and is written at the first save.
    NoFile,
    /// The table was read.
    Table,
    /// A file that is not a valid table: the table is empty and the file is due a rewrite.
    Unusable,
}

/// Reads exactly `buf.len()` bytes at `offset`; false if the file ends first.
async fn read_exact<S: Storage>(
    s: &mut S,
    offset: usize,
    buf: &mut [u8],
) -> Result<bool, StoreError> {
    let mut got = 0;
    while got < buf.len() {
        let off = u32::try_from(offset + got).map_err(|_| StoreError::Corrupt)?;
        let n = s.read(paths::FILTER, off, &mut buf[got..]).await?;
        if n == 0 {
            return Ok(false);
        }
        got += n;
    }
    Ok(true)
}

/// The streamed read; `Ok(false)` for a file that is not a valid table. The table is left
/// empty on every path but success.
async fn read_table<S: Storage>(
    f: &mut DeadPairFilter,
    s: &mut S,
    len: usize,
    now: u16,
) -> Result<bool, StoreError> {
    if len < HDR_SIZE {
        return Ok(false);
    }
    let mut hdr = [0u8; HDR_SIZE];
    if !read_exact(s, 0, &mut hdr).await? {
        return Ok(false);
    }
    let Some(n) = f.load_begin(&hdr, len) else {
        return Ok(false);
    };
    let mut rec = [0u8; REC_SIZE];
    for k in 0..n {
        if !read_exact(s, HDR_SIZE + k * REC_SIZE, &mut rec).await? {
            return Ok(false);
        }
        f.load_record(&rec, now);
    }
    Ok(true)
}

/// Loads the table, `now` being the filter's clock. Pairs unheard for 7 days are dropped.
pub(super) async fn load<S: Storage>(f: &mut DeadPairFilter, s: &mut S, now: u16) -> Loaded {
    f.clear();
    let Ok(len) = s.len(paths::FILTER).await else {
        return Loaded::NoFile;
    };
    match read_table(f, s, len as usize, now).await {
        Ok(true) => Loaded::Table,
        _ => {
            f.clear();
            Loaded::Unusable
        }
    }
}

/// Writes the table, replacing the file atomically.
pub(super) async fn save<S: Storage>(
    f: &DeadPairFilter,
    s: &mut S,
    now: u16,
) -> Result<(), StoreError> {
    s.write_atomic(paths::FILTER, &mut f.save_source(now)).await
}
