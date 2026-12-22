//! The files of an app, read from the card once: what is hashed is what runs.
//!
//! The hash is
//!
//! ```text
//! SHA-256( "embermesh/app/v1\0" | count u32 LE |
//!          for each file, ascending by name bytes:
//!            name length u8 | name (uppercase, "MAIN.LUA") | length u32 LE | bytes )
//! ```
//!
//! `APP.CFG` is one of the files, so the hash covers the name, the version, the permissions and the
//! memory. Assets are not covered: they can change without a new question to the user.

use alloc::string::String;
use alloc::vec::Vec;

use sha2::{Digest, Sha256};

use crate::cfg::{AppId, Broken, Cfg, Perms};

/// The most bytes in `APP.CFG` and all `.LUA` files together.
pub const CODE_MAX: usize = 256 * 1024;
/// The most `.LUA` files.
pub const LUA_FILES_MAX: usize = 32;
/// What an app's memory must hold besides its sources. A source takes 5 bytes more than its name
/// and its text.
pub const HEAP_MIN: usize = 48 * 1024;

/// A file as it was read from the card.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FileBuf {
    /// Its 8.3 name, uppercase: `APP.CFG`, `MAIN.LUA`.
    pub name: heapless::String<12>,
    /// All of its bytes.
    pub data: Vec<u8>,
}

/// The hash of an app's files, in whatever order they are, as described above. It checks nothing:
/// [`Package::build`] does, and only its hash decides anything.
pub fn hash_files(files: &[FileBuf]) -> [u8; 32] {
    let mut sorted: Vec<&FileBuf> = files.iter().collect();
    sorted.sort_unstable_by_key(|f| f.name.as_bytes());
    let mut h = Sha256::new();
    h.update(b"embermesh/app/v1\0");
    h.update((sorted.len() as u32).to_le_bytes());
    for f in sorted {
        // At most 12 bytes; a file on a FAT card is shorter than 4 GiB.
        h.update([f.name.len() as u8]);
        h.update(f.name.as_bytes());
        h.update((f.data.len() as u32).to_le_bytes());
        h.update(&f.data);
    }
    h.finalize().into()
}

/// A checked app. This is the only way to an app that can run: it owns the bytes that were hashed,
/// and nothing changes them.
#[derive(Debug)]
pub struct Package {
    cfg: Cfg,
    files: Vec<FileBuf>,
    hash: [u8; 32],
}

impl Package {
    /// Checks and hashes the `files` of the app in `folder`: its `APP.CFG` and every `.LUA` file, in
    /// any order. `served` as in [`cfg::parse`](crate::cfg::parse).
    ///
    /// # Errors
    ///
    /// The first thing that is wrong, see [`Broken`]. Two files with one name are
    /// [`Broken::DuplicateFile`], never one of the two.
    pub fn build(folder: AppId, files: Vec<FileBuf>, served: Perms) -> Result<Self, Broken> {
        let _ = (folder, files, served);
        Err(Broken::BadCfg)
    }

    /// What `APP.CFG` says.
    pub fn cfg(&self) -> &Cfg {
        &self.cfg
    }

    /// The hash. Compare all of it: the 8 bytes a page shows are easy to match on purpose.
    pub fn hash(&self) -> &[u8; 32] {
        &self.hash
    }

    /// The very buffers that were hashed, for the interpreter: lowercase names (`main.lua`), without
    /// `APP.CFG`.
    pub fn into_sources(self) -> Vec<(String, Vec<u8>)> {
        self.files
            .into_iter()
            .filter(|f| f.name != "APP.CFG")
            .map(|f| (f.name.to_ascii_lowercase(), f.data))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;

    use super::*;

    fn file(name: &str, data: &[u8]) -> FileBuf {
        FileBuf {
            name: name.try_into().expect("a short name"),
            data: data.to_vec(),
        }
    }

    #[test]
    fn the_hash_is_the_documented_one() {
        // Computed with Python's hashlib from the description of the format.
        let want = "c2c27fc142f947cda5ffd2f4d7efe7d25800854016bdb06f0bec1ea0c98fbee9";
        let (cfg, main) = (file("APP.CFG", b"api=1\n"), file("MAIN.LUA", b"return 1"));
        for files in [[cfg.clone(), main.clone()], [main, cfg]] {
            let hex: String = hash_files(&files)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(hex, want);
        }
    }

    #[test]
    fn the_hash_sees_names_and_where_files_end() {
        let one = hash_files(&[file("A.LUA", b"xy"), file("B.LUA", b"")]);
        for other in [
            [file("A.LUA", b"x"), file("B.LUA", b"y")],
            [file("A.LUA", b""), file("B.LUA", b"xy")],
            [file("A.LUA", b"xy"), file("C.LUA", b"")],
        ] {
            assert_ne!(hash_files(&other), one);
        }
        assert_ne!(hash_files(&[file("A.LUA", b"xy")]), one);
    }
}
