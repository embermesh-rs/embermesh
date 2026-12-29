//! The T-Deck's microSD storage format (`no_std` + `alloc`).
//!
//! Card layout (FAT16/FAT32, 8.3 names, through embedded-sdmmc):
//!
//! ```text
//! EMBER/README.TXT        plaintext note
//! EMBER/<DIRID>/          one folder per identity; DIRID = 8 uppercase hex of the folder id
//!     HEADER, HEADER.BAK  132-byte plaintext header with the wrapped DEK (identical copies)
//!     MANIFA.BIN, MANIFB.BIN  sealed manifests, written alternately
//!     <8 hex>.EMB         journal segments and snapshots
//!     <ID>.AP0, <ID>.AP1  what the Lua app <ID> has saved (module [`app_data`])
//! BACKUPS/BACKUPnn.AGE    backups (age files the caller encrypts)
//! APPS/<ID>/              Lua apps, plain files the user puts there (module [`apps`])
//! ```
//!
//! Every `.EMB` file is 512-byte blocks: block 0 is a plaintext header
//! (`"EMSF" | ver 1 | kind | file_id u32 | generation u32 | zeros`) that is never trusted, the
//! rest are sealed blocks `nonce[24] | ciphertext[472] | tag[16]` (XChaCha20-Poly1305 under a
//! per-file key, a fresh random nonce each, the AD binding kind, file id, generation, block
//! index and a final flag). An all-zero nonce is an empty slot. Journal segments (kind 1) hold
//! one 472-byte [`LogRecord`] per slot and use their segment number as the generation;
//! snapshots (kind 2 contacts, kind 3 channels) hold `len u32 | data` in chunks, the last chunk
//! flagged final, and are never rewritten: a new generation is a new file.
//!
//! Inside the committed region of a listed segment, an empty or failing slot is
//! [`SdError::Corrupt`]; only the tail past the last manifest commit may end silently. A backup
//! export does not stop there: it skips what fails and writes a `damaged` line instead.
//!
//! Reads that can be long go in steps the caller yields between: the journal newest first
//! ([`SdStore::newest_begin`], 8 records a step), a snapshot ([`SdStore::snapshot_begin`]), the
//! free-space count ([`SdStore::usage_step`]) and the message recount.
//!
//! When both manifests fail and the node has a rollback counter for the card, the rebuilt
//! manifest is held, like a rollback, until [`SdStore::accept_rollback`].
//!
//! The store never logs and keeps every key in wiped buffers.
//!
//! [`SdCard`] (module [`sdspi`]) is the card itself over SPI: the block device the store runs on.

#![no_std]

extern crate alloc;

pub mod app_data;
pub mod apps;
pub mod browse;
mod crypto;
mod export;
mod fat;
mod header;
mod keys;
mod manifest;
mod meter;
mod passphrase;
mod record;
pub mod sdspi;
mod small_sort;
mod store;
mod walk;

pub use export::{CHANNEL_ENTRY_LEN, CONTACT_RECORD_LEN, Export, ExportMeta};
pub use fat::RoomSearch;
pub use meter::Clock;
pub use passphrase::{
    MAX_LEN as PASSPHRASE_MAX_LEN, Passphrase, WORDS as PASSPHRASE_WORDS, passphrase,
};
pub use record::{
    Conv, Delivery, LogRecord, RECORD_LEN, RecordKind, SENDER_MAX, TEXT_MAX, TooLong,
};
pub use sdspi::{CardError, CardKind, LinkError, SdCard, SdIo, SdLink, Speed};
pub use store::{
    BackupFile, FixedTime, MAX_SNAPSHOT, NewestCursor, OpenError, OpenReport, Retention,
    SEGMENT_SLOTS, SdError, SdStore, SnapCursor, SnapKind, StoreConfig, Usage,
};
