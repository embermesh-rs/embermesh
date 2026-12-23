//! An app's folder on this computer in place of the one on the card, with the same rules for names
//! and sizes as `em_sdstore::apps`. What the app saves is a file beside it, as a whole and not
//! encrypted.

use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::string::String;
use std::vec::Vec;

use em_appkit::cfg::{AppId, Broken, CFG_MAX};
use em_appkit::kv::TABLE_MAX;
use em_appkit::package::{CODE_MAX, FileBuf};
use zeroize::Zeroizing;

use crate::app::app_api::{AssetErr, AssetRead};

/// The most entries of an app's folder.
const ENTRIES_MAX: usize = 128;
/// The largest asset, bytes.
const ASSET_MAX: u64 = 1024 * 1024;

/// One app's folder, and where its data goes.
#[derive(Clone, Debug)]
pub struct Card {
    id: AppId,
    folder: PathBuf,
    data: PathBuf,
}

impl Card {
    /// The app in `folder`, whose name is the app's id. Its data is in `data`, as `<ID>.DAT`.
    ///
    /// # Errors
    ///
    /// Words for the user when the folder has no name an app can have.
    pub fn open(folder: &Path, data: &Path) -> Result<Self, String> {
        // `apps/SNAKE/` and `.` have names too.
        let folder =
            fs::canonicalize(folder).map_err(|e| std::format!("{}: {e}", folder.display()))?;
        let name = folder.file_name().and_then(|n| n.to_str());
        let id = name.and_then(|n| AppId::new(n.as_bytes())).ok_or_else(|| {
            std::format!(
                "{}: an app's folder has 1 to 8 of A-Z, 0-9, _ and - as its name",
                folder.display()
            )
        })?;
        Ok(Self {
            id,
            data: data.join(std::format!("{}.DAT", id.as_str())),
            folder,
        })
    }

    /// The app's id.
    pub fn id(&self) -> AppId {
        self.id
    }

    /// The files in the folder with names that fit on the card, which has them in capitals.
    fn entries(&self) -> Result<Vec<(heapless::String<12>, PathBuf, u64)>, Broken> {
        let mut out = Vec::new();
        for (n, e) in fs::read_dir(&self.folder)
            .map_err(|_| Broken::NoCfg)?
            .flatten()
            .enumerate()
        {
            if n >= ENTRIES_MAX {
                return Err(Broken::TooManyFiles);
            }
            let name = e.file_name().to_string_lossy().to_ascii_uppercase();
            let meta = fs::metadata(e.path());
            if let (Ok(name), Ok(meta)) = (heapless::String::try_from(name.as_str()), meta)
                && meta.is_file()
            {
                out.push((name, e.path(), meta.len()));
            }
        }
        Ok(out)
    }

    /// `APP.CFG` and the sources.
    ///
    /// # Errors
    ///
    /// Why this is no app. [`em_appkit::package::Package::build`] finds the rest.
    pub fn files(&self) -> Result<Vec<FileBuf>, Broken> {
        let mut out = Vec::new();
        let mut sum = 0;
        for (name, path, len) in self.entries()? {
            let cfg = name == "APP.CFG";
            if !cfg && !name.ends_with(".LUA") {
                continue;
            }
            if cfg && len > CFG_MAX as u64 {
                return Err(Broken::BadCfg);
            }
            sum += len;
            if sum > CODE_MAX as u64 {
                return Err(Broken::TooBigCode);
            }
            let data = fs::read(path).map_err(|_| Broken::NoMain)?;
            out.push(FileBuf { name, data });
        }
        Ok(out)
    }

    /// Reads a part of an asset.
    ///
    /// # Errors
    ///
    /// See [`AssetErr`].
    pub fn asset(&self, r: &AssetRead) -> Result<Vec<u8>, AssetErr> {
        let all = self.entries().map_err(|_| AssetErr::Failed)?;
        let (_, path, len) = all
            .into_iter()
            .find(|e| e.0 == r.name)
            .ok_or(AssetErr::NotFound)?;
        if len > ASSET_MAX {
            return Err(AssetErr::TooBig);
        }
        let read = || {
            let mut f = fs::File::open(path)?;
            f.seek(SeekFrom::Start(r.offset.into()))?;
            let mut out = Vec::new();
            f.take(r.len.into()).read_to_end(&mut out)?;
            Ok(out)
        };
        read().map_err(|_: std::io::Error| AssetErr::Failed)
    }

    /// What the app has saved.
    ///
    /// # Errors
    ///
    /// When the file is there and cannot be read.
    pub fn load(&self) -> std::io::Result<Option<Zeroizing<Vec<u8>>>> {
        match fs::read(&self.data) {
            Ok(b) => Ok(Some(Zeroizing::new(b))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Saves the table in place of the last one; whether it worked. One that fails halfway leaves the
    /// last one.
    pub fn save(&self, table: &[u8]) -> bool {
        let new = self.data.with_extension("NEW");
        table.len() <= TABLE_MAX
            && fs::write(&new, table).is_ok()
            && fs::rename(&new, &self.data).is_ok()
    }
}
