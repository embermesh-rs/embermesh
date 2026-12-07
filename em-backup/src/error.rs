//! The error type of the crate.

use alloc::string::String;
use core::fmt;

/// Which part of the format an [`Error`] comes from. Stable: callers may match on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// An unknown board, or a board that has no such file.
    Layout,
    /// The `.crc` manifest.
    Manifest,
    /// `board.txt`.
    BoardTxt,
    /// A UF2 file.
    Uf2,
    /// `INFO_UF2.TXT`.
    BootInfo,
    /// `INFO_UF2.TXT` names another board than the one selected (`E_BOOT_OTHER_BOARD`).
    OtherBoard,
    /// An image or file of the wrong size.
    Size,
    /// A ustar archive.
    Tar,
    /// A backup archive that is well-formed ustar but not a backup of the board.
    Archive,
    /// The 48-byte envelope header.
    Envelope,
    /// The maint tool image's INFO reply does not fit the board.
    Maint,
    /// A buffer could not be allocated (`E_NO_MEMORY`).
    NoMemory,
}

impl ErrorKind {
    /// The stable code of the kind, as the web flasher reports it (`E_BOOT_OTHER_BOARD`, ...).
    pub const fn code(self) -> &'static str {
        match self {
            ErrorKind::Layout => "E_LAYOUT",
            ErrorKind::Manifest => "E_MANIFEST",
            ErrorKind::BoardTxt => "E_BOARD_TXT",
            ErrorKind::Uf2 => "E_UF2",
            ErrorKind::BootInfo => "E_BOOT_INFO",
            ErrorKind::OtherBoard => "E_BOOT_OTHER_BOARD",
            ErrorKind::Size => "E_SIZE",
            ErrorKind::Tar => "E_TAR",
            ErrorKind::Archive => "E_ARCHIVE",
            ErrorKind::Envelope => "E_ENVELOPE",
            ErrorKind::Maint => "E_MAINT",
            ErrorKind::NoMemory => "E_NO_MEMORY",
        }
    }
}

/// An error of this crate: a kind and a one-line message that never holds file contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    msg: String,
}

/// Result with [`Error`].
pub type Result<T> = core::result::Result<T, Error>;

impl Error {
    /// A new error.
    pub fn new(kind: ErrorKind, msg: impl Into<String>) -> Error {
        Error {
            kind,
            msg: msg.into(),
        }
    }

    /// The part of the format the error comes from.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The message.
    pub fn message(&self) -> &str {
        &self.msg
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl core::error::Error for Error {}
