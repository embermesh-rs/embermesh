//! Data store over [`Storage`] (ZephCore `ZephyrDataStore.cpp`,
//! `RepeaterDataStore.cpp`, `IdentityFile.cpp`, `PrefsFile.cpp`).
//!
//! [`CompanionStore`] holds identity, prefs, contacts and channels; [`ServerStore`] (repeater,
//! room server) holds identity, prefs, the client ACL and the region map under `repeater/`.
//! Everything is (de)serialised through fixed buffers, so there is no heap. Nothing here ever
//! formats the volume on its own: a missing file yields defaults, a damaged one yields defaults
//! plus a fault the role reports, and [`CompanionStore::factory_reset`] formats only when asked.
//!
//! Files are little-endian and written field by field, exactly as ZephCore does, so a volume
//! moves between the two firmwares. `adv_blobs` (a cache) and the legacy binary prefs writers
//! are not ported; the legacy prefs files are read when `prefs.json` is unusable and are never
//! modified or deleted, so a downgrade still finds them.

use core::marker::PhantomData;

use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use meshcore::acl::{
    ACL_MARKS_FILE_MAX, ACL_RECORD_SIZE, ACL_SHARED_FILE_MAX, ACL_TS_FILE_MAX, ClientAcl,
    ClientInfo, MAX_CLIENTS,
};

use meshcore::config::{ConfigError, SliceWriter};
use meshcore::consts::{PRV_KEY_SIZE, PUB_KEY_SIZE};
use meshcore::identity::LocalIdentity;
use meshcore::region::{MAX_REGION_ENTRIES, REGION_RECORD_SIZE, REGIONS_HEADER_SIZE, RegionMap};

use crate::prefs::json::{
    PREFS_JSON_MAX, PlainJson, ServerJsonOpts, companion_from_json, companion_to_json,
    server_from_json, server_to_json,
};
use crate::prefs::legacy::{self, LegacyError};
use crate::prefs::{BuildDefaults, NodePrefs};
use crate::storage::{RecordSource, SliceSource, Storage, StoreError};

/// File paths, rooted at the volume (ZephCore's paths without the `/lfs` mount point).
pub mod paths {
    /// Companion identity (`pub ‖ prv`).
    pub const COMPANION_IDENTITY: &str = "/_main.id";
    /// Where a damaged companion identity is parked.
    pub const COMPANION_IDENTITY_BAD: &str = "/_main.id.bad";
    /// Companion prefs.
    pub const COMPANION_PREFS_JSON: &str = "/prefs.json";
    /// Legacy binary companion prefs, read once and kept for downgrades.
    pub const COMPANION_PREFS_LEGACY: &str = "/new_prefs";
    /// The companion find-me allow list.
    pub const COMPANION_FIND_ACL: &str = "/find_acl";
    /// The companion crypto policy table (experimental `crypto-v2` feature; an EmberMesh file).
    pub const COMPANION_CRYPTO_POL: &str = "/crypto_pol";
    /// Contacts, 152-byte records: the head of the contacts layout, in ZephCore's format
    /// (see [`super::CONTACTS_HEAD_SLOTS`]). The overflow files are
    /// [`super::contacts_chunk_path`].
    pub const CONTACTS: &str = "/contacts3";
    /// Marker of a contacts migration in progress: one byte, the chunk index the records moved
    /// out of an oversized [`CONTACTS`] are placed above (an EmberMesh file).
    pub const CONTACTS_MIG: &str = "/contacts3.mig";
    /// Channels, 68-byte records.
    pub const CHANNELS: &str = "/channels2";
    /// Server identity.
    pub const SERVER_IDENTITY: &str = "/repeater/_main.id";
    /// Where a damaged server identity is parked.
    pub const SERVER_IDENTITY_BAD: &str = "/repeater/_main.id.bad";
    /// Server prefs.
    pub const SERVER_PREFS_JSON: &str = "/repeater/prefs.json";
    /// Legacy binary server prefs.
    pub const SERVER_PREFS_LEGACY: &str = "/repeater/prefs";
    /// Client ACL, 136-byte records.
    pub const ACL: &str = "/repeater/acl";
    /// Last timestamp of each ACL client, a sidecar of [`ACL`] (`EMT1`, see
    /// [`ClientAcl::save_timestamps`]); the ACL file keeps ZephCore's format.
    pub const ACL_TS: &str = "/repeater/acl_ts";
    /// The other replay marks of each ACL client (request, blank re-login, reply) and the role's
    /// own replay state, a second sidecar (`EMM2`; the first format `EMM1` is still read; see
    /// [`ClientAcl::save_marks`]). Apart from [`ACL_TS`] so an older image still reads that one.
    pub const ACL_MARKS: &str = "/repeater/acl_mk";
    /// The replay marks of the read-only shared logins (RAM-only entries) and of evicted
    /// non-guest entries, a third sidecar (`EMS1`, see [`ClientAcl::save_shared_marks`]), so a
    /// recorded read-only login cannot come back after a reboot. Absent while there is nothing
    /// to keep.
    pub const ACL_SHARED: &str = "/repeater/acl_sh";
    /// Region map.
    pub const REGIONS: &str = "/repeater/regions2";
    /// The repeater's dead-pair table (ZephCore 1.19.1 `/lfs/repeater/filter`, version 2).
    pub const FILTER: &str = "/repeater/filter";
    /// Marker: this volume booted without any prefs and no radio preset was set since. Next to
    /// the prefs, empty, absent on a ZephCore volume ([`crate::tx_guard`]).
    pub const COMPANION_RADIO_UNSET: &str = "/radio_unset";
    /// The same marker for the server roles.
    pub const SERVER_RADIO_UNSET: &str = "/repeater/radio_unset";
    /// KISS modem identity: its own key, never the server identity, so a reflashed repeater or room server does not hand its key to the USB host.
    pub const KISS_IDENTITY: &str = "/kiss/_main.id";
    /// Where a damaged KISS identity is parked.
    pub const KISS_IDENTITY_BAD: &str = "/kiss/_main.id.bad";
}

/// The shutdown-reason marker (ZephCore's `/lfs/shutdn`, one byte), relative to the volume root.
pub const SHUTDOWN_REASON: &str = "/shutdn";
/// No reason was recorded.
pub const SHUTDOWN_NONE: u8 = 0x00;
/// The battery ran low (`L`, upstream's code).
pub const SHUTDOWN_LOW_VOLTAGE: u8 = 0x4C;
/// The user asked for it (`U`, upstream's code).
pub const SHUTDOWN_USER: u8 = 0x55;
/// What firmware older than the upstream codes wrote for a low battery.
const SHUTDOWN_LEGACY_LOW_BATTERY: u8 = 1;

/// Records why the node is about to power off, for the next boot: the one byte `code`, replaced
/// atomically.
///
/// # Errors
///
/// The storage error; the old marker is kept. Callers treat it as best effort (a node at a
/// critically low battery still powers off).
pub async fn save_shutdown_reason<S: Storage>(s: &mut S, code: u8) -> Result<(), StoreError> {
    let data = [code];
    s.write_atomic(SHUTDOWN_REASON, &mut SliceSource::new(&data))
        .await
}

/// Why the previous run powered off, and forgets it: reads and removes the marker. A legacy `1`
/// maps to [`SHUTDOWN_LOW_VOLTAGE`]; no marker, or an empty one, maps to [`SHUTDOWN_NONE`]. Any
/// other byte is returned as it is (see [`shutdown_reason_str`]). Call once, after the volume is
/// mounted.
///
/// # Errors
///
/// The storage error if the marker cannot be probed or read. An unreadable marker is still
/// removed (best effort), so it is not reported twice.
pub async fn take_shutdown_reason<S: Storage>(s: &mut S) -> Result<u8, StoreError> {
    if !exists(s, SHUTDOWN_REASON).await? {
        return Ok(SHUTDOWN_NONE);
    }
    let mut b = [0u8; 1];
    let got = read_file(s, SHUTDOWN_REASON, &mut b).await;
    // Read or stray, it must not be reported twice.
    let _ = s.remove(SHUTDOWN_REASON).await;
    let n = got?;
    Ok(match (n, b[0]) {
        (0, _) => SHUTDOWN_NONE,
        (_, SHUTDOWN_LEGACY_LOW_BATTERY) => SHUTDOWN_LOW_VOLTAGE,
        (_, code) => code,
    })
}

/// The bond-erase-pending marker (one byte), relative to the volume root. EmberMesh only:
/// ZephCore flattens `/lfs` before the bond partition with no marker and relies on the blank
/// volume (no `_zc_init`) to erase the bonds again at the next boot.
pub const BOND_ERASE_PENDING: &str = "/bonderase";

/// Records that the BLE bonds must be erased: written before the erase starts, so a power cut or
/// a failed erase leaves it for the next boot ([`bond_erase_pending`]). Replaced atomically.
///
/// # Errors
///
/// The storage error; the caller erases anyway (best effort) and keeps its volatile marker.
pub async fn set_bond_erase_pending<S: Storage>(s: &mut S) -> Result<(), StoreError> {
    s.write_atomic(BOND_ERASE_PENDING, &mut SliceSource::new(&[1]))
        .await
}

/// Whether a bond erase was started and not confirmed.
///
/// # Errors
///
/// The storage error if the marker cannot be probed (the boot treats that as pending).
pub async fn bond_erase_pending<S: Storage>(s: &mut S) -> Result<bool, StoreError> {
    exists(s, BOND_ERASE_PENDING).await
}

/// Forgets the marker once the bonds are erased. No marker is fine.
///
/// # Errors
///
/// The storage error; the marker stays, and the next boot erases the (empty) region again.
pub async fn clear_bond_erase_pending<S: Storage>(s: &mut S) -> Result<(), StoreError> {
    match s.remove(BOND_ERASE_PENDING).await {
        Ok(()) | Err(StoreError::NotFound) => Ok(()),
        Err(e) => Err(e),
    }
}

/// A shutdown reason as text, upstream's strings (`getShutdownReasonString`).
pub const fn shutdown_reason_str(code: u8) -> &'static str {
    match code {
        SHUTDOWN_NONE => "None",
        SHUTDOWN_LOW_VOLTAGE => "Low Voltage",
        SHUTDOWN_USER => "User Request",
        _ => "Unknown",
    }
}

/// Size of one `contacts3` record.
pub const CONTACT_RECORD_SIZE: usize = 152;

/// Bytes of each CTZ skip-list file block littlefs spends on pointers instead of data: a block
/// of index `i` holds `ctz(i) + 1` four-byte pointers, six at most for the sizes used here
/// (littlefs `DESIGN.md`, "CTZ skip-lists"; `lfs_file_size`/`lfs_ctz_index` in `lfs.c`).
pub const LFS_CTZ_POINTER_ALLOWANCE: usize = 24;
/// Blocks that must stay free beside the new file while the old one is held: littlefs
/// copy-on-write commits the directory entry (metadata pair compaction) after the data, and
/// the allocator needs one spare block for it.
pub const LFS_SPARE_BLOCKS: u32 = 1;

/// Contacts held in `/contacts3` itself: table slots `[0, CONTACTS_HEAD_SLOTS)`. The file keeps
/// ZephCore's format, so ZephCore reads these slots after a downgrade.
pub const CONTACTS_HEAD_SLOTS: usize = 107;
/// Contacts held in each overflow file `/contacts3.j` (`j` from 1): table slots
/// `[CONTACTS_HEAD_SLOTS + CONTACTS_CHUNK_SLOTS * (j - 1), CONTACTS_HEAD_SLOTS + CONTACTS_CHUNK_SLOTS * j)`,
/// one 4 KiB block each.
pub const CONTACTS_CHUNK_SLOTS: usize = 26;
/// Most overflow files. Room for twice the files the largest table needs (450 contacts on
/// the nRF54L15 take 14), so a ZephCore `/contacts3` written after a downgrade still finds
/// free file numbers beside the overflow files ZephCore left alone.
pub const MAX_CONTACT_CHUNKS: usize = 48;
/// Files of the contacts layout: the head and every overflow file.
pub const CONTACT_FILES: usize = MAX_CONTACT_CHUNKS + 1;
/// Table slots the split layout can hold.
pub const MAX_CONTACT_SLOTS: usize =
    CONTACTS_HEAD_SLOTS + MAX_CONTACT_CHUNKS * CONTACTS_CHUNK_SLOTS;

// An overflow file fits one 4 KiB block (no CTZ pointers in a file's first block); a file
// index fits a byte and a set of files a `u64`.
const _: () = assert!(CONTACTS_CHUNK_SLOTS * CONTACT_RECORD_SIZE <= 4096);
const _: () = assert!(CONTACT_FILES <= 64);
const _: () = assert!(CONTACTS_HEAD_SLOTS <= u16::MAX as usize);

/// Whether this build has the split contacts layout (feature `contacts-split`, and every unit
/// test of this crate). Without it the split and migration code is compiled out and contacts
/// stay in one `/contacts3`, as before the split layout existed: a callback of
/// [`CompanionStore::load_contacts`] never sees a key twice, and
/// [`ContactsLayout`] stays empty.
pub const CONTACTS_SPLIT: bool = cfg!(any(test, feature = "contacts-split"));

#[cfg(any(test, feature = "contacts-split"))]
/// Records the migration copies per read (a stack buffer).
const MIGRATE_BATCH: usize = 4;

/// Path of contacts file `j`: `/contacts3` for 0, `/contacts3.j` above.
#[must_use]
pub fn contacts_chunk_path(j: u8) -> heapless::String<16> {
    let mut s = heapless::String::new();
    // "/contacts3" is 10 bytes, "." and at most three digits make 14: it always fits.
    let _ = s.push_str(paths::CONTACTS);
    if j > 0 {
        let _ = core::fmt::Write::write_fmt(&mut s, format_args!(".{j}"));
    }
    s
}

#[cfg(any(test, feature = "contacts-split"))]
/// Records contacts file `f` holds at most in the split layout.
const fn contact_file_capacity(f: usize) -> usize {
    if f == 0 {
        CONTACTS_HEAD_SLOTS
    } else {
        CONTACTS_CHUNK_SLOTS
    }
}

#[cfg(any(test, feature = "contacts-split"))]
/// Bit of file `f` in a set of contacts files.
const fn file_bit(f: usize) -> u64 {
    1 << f
}

/// Table slots `[lo, hi)` of contacts file `f` (0 is the head).
const fn contact_file_slots(f: usize) -> (usize, usize) {
    if f == 0 {
        (0, CONTACTS_HEAD_SLOTS)
    } else {
        let lo = CONTACTS_HEAD_SLOTS + CONTACTS_CHUNK_SLOTS * (f - 1);
        (lo, lo + CONTACTS_CHUNK_SLOTS)
    }
}

/// Blocks a littlefs file of `bytes` bytes takes on a volume of `block_size`-byte blocks: block
/// `i` of the CTZ skip-list spends `4 * (ctz(i) + 1)` bytes on pointers, block 0 none (littlefs
/// `DESIGN.md`, "CTZ skip-lists"). An empty file takes none. A file small enough to be inlined
/// in its directory entry is counted as one block: no contacts file is that small with this
/// firmware's 64-byte cache, and counting more is the safe side for a space check.
fn lfs_file_blocks(bytes: usize, block_size: u32) -> u32 {
    let bs = block_size as usize;
    let (mut cap, mut n) = (0usize, 0u32);
    while cap < bytes {
        let ptrs = if n == 0 {
            0
        } else {
            4 * (n.trailing_zeros() as usize + 1)
        };
        let payload = bs.saturating_sub(ptrs);
        if payload == 0 {
            return u32::MAX;
        }
        cap = cap.saturating_add(payload);
        n += 1;
    }
    n
}

/// Blocks of a contacts file holding `records` records.
fn contact_file_blocks(records: usize, block_size: u32) -> u32 {
    lfs_file_blocks(records.saturating_mul(CONTACT_RECORD_SIZE), block_size)
}

/// Records file `f` holds when `real` contacts fill the table slots from 0 without gaps.
fn packed_records(real: usize, f: usize) -> usize {
    let (lo, hi) = contact_file_slots(f);
    real.clamp(lo, hi) - lo
}

/// What the contacts files on the volume hold, as the last load or save left them, so a save
/// writes only the files that change and a space check knows what is already allocated.
///
/// File `f` is the head (`f == 0`) or overflow file `f`. `crc[f]` is the CRC-32 of the records
/// the file holds and `records[f]` their number; `crc[f] == None` means not known, and the
/// next save writes (or removes) the file whatever it holds. A known overflow file with no
/// records does not exist. [`Default`] knows nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContactsLayout {
    /// CRC-32 (IEEE) of each file's records, or `None` if not known.
    pub crc: [Option<u32>; CONTACT_FILES],
    /// Whole records in each file (0 if not known).
    pub records: [u16; CONTACT_FILES],
    /// A file holds more records than its slots (an oversized `/contacts3` from ZephCore, or a
    /// damaged overflow file) and moving the rest to free overflow files has not finished; the
    /// next save finishes it first.
    pub migration_pending: bool,
    /// An oversized file cannot be split: there are not enough free overflow file numbers for
    /// its extra records. Its extras still load (last), and [`Self::keep_from`] protects them.
    pub migration_blocked: bool,
    /// Saves leave this file and every file above it alone (neither written nor removed),
    /// because they hold records the table did not take: the load stopped at the table's
    /// capacity, or an oversized file could not be split. A save then sets [`Self::unsaved`]
    /// when it has changes it could not write. `None`: no limit.
    pub keep_from: Option<u8>,
    /// The last save wrote everything else but left changes unwritten because they fall in
    /// the kept files ([`Self::keep_from`]).
    pub unsaved: bool,
}

impl Default for ContactsLayout {
    fn default() -> Self {
        Self::new()
    }
}

impl ContactsLayout {
    /// A layout that knows nothing (the [`Default`]).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            crc: [None; CONTACT_FILES],
            records: [0; CONTACT_FILES],
            migration_pending: false,
            migration_blocked: false,
            keep_from: None,
            unsaved: false,
        }
    }

    /// While files are kept ([`Self::keep_from`]): the table slots below the first kept file,
    /// the most contacts a save can write. A caller refuses new contacts beyond it.
    #[must_use]
    pub fn saveable_slots(&self) -> Option<usize> {
        self.keep_from.map(|k| contact_file_slots(usize::from(k)).0)
    }

    /// Whether a save of the same contacts would pack the files tighter than they are (a
    /// migration to finish, or an overflow file numbered above the last one the records
    /// need): a role saves once after boot then, so files left by a power cut, a migration or
    /// a downgrade do not accumulate. Never without the split layout (feature
    /// `contacts-split`): contacts are in one file there.
    #[must_use]
    pub fn needs_compaction(&self) -> bool {
        if !CONTACTS_SPLIT {
            return false;
        }
        let total: usize = self.records.iter().map(|&n| usize::from(n)).sum();
        let needed = total
            .saturating_sub(CONTACTS_HEAD_SLOTS)
            .div_ceil(CONTACTS_CHUNK_SLOTS);
        self.migration_pending
            || self
                .records
                .iter()
                .enumerate()
                .any(|(f, &n)| f > needed && n > 0)
    }

    /// Lowers [`Self::keep_from`] to `f`.
    #[cfg(any(test, feature = "contacts-split"))]
    fn keep(&mut self, f: usize) {
        // `f < CONTACT_FILES <= 64` fits a byte.
        let f = f as u8;
        self.keep_from = Some(self.keep_from.map_or(f, |k| k.min(f)));
    }

    /// Blocks the contacts files take now, as far as the layout knows (a file it does not
    /// know counts as empty, the safe side for [`max_saveable_contacts`]).
    #[must_use]
    pub fn held_blocks(&self, block_size: u32) -> u32 {
        self.records.iter().fold(0u32, |sum, &n| {
            sum.saturating_add(contact_file_blocks(usize::from(n), block_size))
        })
    }
}

/// Blocks a save of `real` contacts (packed from slot 0) needs at its peak, starting from an
/// empty volume: every file, plus a second copy of the largest one while it is replaced
/// (littlefs copy-on-write keeps the old file until the new one is synced), plus
/// [`LFS_SPARE_BLOCKS`].
#[must_use]
pub fn contacts_peak_blocks(real: usize, block_size: u32) -> u32 {
    let (mut sum, mut big) = (0u32, 0u32);
    for f in 0..CONTACT_FILES {
        let b = contact_file_blocks(packed_records(real, f), block_size);
        sum = sum.saturating_add(b);
        big = big.max(b);
    }
    sum.saturating_add(big).saturating_add(LFS_SPARE_BLOCKS)
}

/// The most contacts the contacts files can be saved with on a volume with `free` free blocks
/// of `block_size` bytes, where `layout` describes the files on it now.
///
/// Files are replaced one at a time, so the peak is every file at the larger of its old and
/// new size, plus a second copy of the largest new file and [`LFS_SPARE_BLOCKS`]; what the
/// files hold now is already allocated and does not count against `free`. Never more than
/// [`MAX_CONTACT_SLOTS`].
///
/// The count is of table slots packed from 0: a transient contact (never saved) takes a slot
/// too and pushes the saved ones behind it into later files, so a caller subtracts the
/// transient slots it holds from the result.
///
/// Without the split layout (feature `contacts-split`) every contact is in `/contacts3`: see
/// [`max_saveable_contacts_one_file`].
#[must_use]
pub fn max_saveable_contacts(free: u32, block_size: u32, layout: &ContactsLayout) -> usize {
    if !CONTACTS_SPLIT {
        return max_saveable_contacts_one_file(free, block_size);
    }
    let fits = |n: usize| {
        let (mut grow, mut big) = (0u32, 0u32);
        for (f, &records) in layout.records.iter().enumerate() {
            let new = contact_file_blocks(packed_records(n, f), block_size);
            let held = contact_file_blocks(usize::from(records), block_size);
            grow = grow.saturating_add(new.saturating_sub(held));
            big = big.max(new);
        }
        grow.saturating_add(big).saturating_add(LFS_SPARE_BLOCKS) <= free
    };
    // `fits` is monotonic in `n`: binary search for the last `n` that fits.
    if !fits(0) {
        return 0;
    }
    let (mut lo, mut hi) = (0usize, MAX_CONTACT_SLOTS);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// The most contacts one `/contacts3` file can hold and still be rewritten on a volume with
/// `free` blocks of `block_size` bytes: the new file's blocks plus [`LFS_SPARE_BLOCKS`] must be
/// free while the old file is held (littlefs copy-on-write), so `blocks(n * 152) + 1 <= free`.
/// A block holds `block_size - LFS_CTZ_POINTER_ALLOWANCE` bytes of file data.
#[must_use]
pub fn max_saveable_contacts_one_file(free: u32, block_size: u32) -> usize {
    let payload = (block_size as usize).saturating_sub(LFS_CTZ_POINTER_ALLOWANCE);
    (free.saturating_sub(LFS_SPARE_BLOCKS) as usize).saturating_mul(payload) / CONTACT_RECORD_SIZE
}

#[cfg(any(test, feature = "contacts-split"))]
/// CRC-32 (IEEE 802.3, reflected, as zlib), four bits at a time from a 16-entry table.
#[derive(Clone, Copy)]
struct Crc32(u32);

#[cfg(any(test, feature = "contacts-split"))]
/// The CRC-32 of no bytes.
const EMPTY_CRC: u32 = 0;

#[cfg(any(test, feature = "contacts-split"))]
impl Crc32 {
    const TABLE: [u32; 16] = {
        let mut t = [0u32; 16];
        let mut i = 0;
        while i < 16 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 4 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0xEDB8_8320
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    };

    const fn new() -> Self {
        Self(!0)
    }

    fn update(&mut self, data: &[u8]) {
        let mut c = self.0;
        for &b in data {
            c ^= u32::from(b);
            c = (c >> 4) ^ Self::TABLE[(c & 15) as usize];
            c = (c >> 4) ^ Self::TABLE[(c & 15) as usize];
        }
        self.0 = c;
    }

    const fn finish(self) -> u32 {
        !self.0
    }
}

/// Size of one `channels2` record.
pub const CHANNEL_RECORD_SIZE: usize = 68;
/// Size of the largest `acl` file.
pub const ACL_FILE_MAX: usize = MAX_CLIENTS * ACL_RECORD_SIZE;
// The ACL buffer also carries the three sidecars (`load_acl_with`, `save_acl_with`).
const _: () = assert!(
    ACL_FILE_MAX >= ACL_TS_FILE_MAX
        && ACL_FILE_MAX >= ACL_MARKS_FILE_MAX
        && ACL_FILE_MAX >= ACL_SHARED_FILE_MAX
);
/// Size of the largest `regions2` file that is read.
pub const REGIONS_FILE_MAX: usize = REGIONS_HEADER_SIZE + MAX_REGION_ENTRIES * REGION_RECORD_SIZE;

/// Largest identity file that is read (private key, public key and 32 bytes of slack).
const IDENTITY_READ_MAX: usize = PRV_KEY_SIZE + PUB_KEY_SIZE + 32;
/// Largest legacy binary prefs file that is read.
const LEGACY_READ_MAX: usize = 352;
/// `ADV_TYPE_NONE`: a transient contact that is never persisted.
const ADV_TYPE_NONE: u8 = 0;

// ---------------------------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------------------------

/// One persisted contact (`ZephyrDataStore.cpp:403-444`).
///
/// Layout: pub key 32, name 32, type 1, flags 1, unused 1, `sync_since` 4, `out_path_len` 1,
/// `last_advert_timestamp` 4, `out_path` 64, `lastmod` 4, `gps_lat` 4, `gps_lon` 4.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactRecord {
    /// Ed25519 public key.
    pub pub_key: [u8; 32],
    /// NUL-padded name.
    pub name: [u8; 32],
    /// `ADV_TYPE_*`; 0 (`ADV_TYPE_NONE`) records are skipped on save.
    pub kind: u8,
    /// Contact flags.
    pub flags: u8,
    /// Sync watermark.
    pub sync_since: u32,
    /// Path length byte, 0xFF = unknown.
    pub out_path_len: u8,
    /// Last advert timestamp, by the contact's clock.
    pub last_advert_timestamp: u32,
    /// Path bytes.
    pub out_path: [u8; 64],
    /// Last modification, by our clock.
    pub lastmod: u32,
    /// Latitude, 6 decimal places.
    pub gps_lat: i32,
    /// Longitude, 6 decimal places.
    pub gps_lon: i32,
}

impl ContactRecord {
    /// Serialises to the 152-byte wire form.
    pub fn to_bytes(&self) -> [u8; CONTACT_RECORD_SIZE] {
        let mut r = [0u8; CONTACT_RECORD_SIZE];
        let mut w = Writer::new(&mut r);
        w.put(&self.pub_key);
        w.put(&self.name);
        w.put(&[self.kind, self.flags, 0]);
        w.put(&self.sync_since.to_le_bytes());
        w.put(&[self.out_path_len]);
        w.put(&self.last_advert_timestamp.to_le_bytes());
        w.put(&self.out_path);
        w.put(&self.lastmod.to_le_bytes());
        w.put(&self.gps_lat.to_le_bytes());
        w.put(&self.gps_lon.to_le_bytes());
        r
    }

    /// Parses the 152-byte wire form. Every bit pattern is a valid record.
    pub fn from_bytes(b: &[u8; CONTACT_RECORD_SIZE]) -> Self {
        let mut r = Reader::new(b);
        let pub_key = r.array();
        let name = r.array();
        let [kind, flags, _unused] = r.array();
        let sync_since = u32::from_le_bytes(r.array());
        let [out_path_len] = r.array();
        let last_advert_timestamp = u32::from_le_bytes(r.array());
        let out_path = r.array();
        let lastmod = u32::from_le_bytes(r.array());
        let gps_lat = i32::from_le_bytes(r.array());
        let gps_lon = i32::from_le_bytes(r.array());
        Self {
            pub_key,
            name,
            kind,
            flags,
            sync_since,
            out_path_len,
            last_advert_timestamp,
            out_path,
            lastmod,
            gps_lat,
            gps_lon,
        }
    }
}

/// One persisted channel (`ZephyrDataStore.cpp:596-600`): 4 unused bytes, name 32, secret 32.
#[derive(Clone, PartialEq, Eq)]
pub struct ChannelRecord {
    /// NUL-padded name.
    pub name: [u8; 32],
    /// Channel secret (a 16-byte PSK is zero-padded).
    pub secret: [u8; 32],
}

impl core::fmt::Debug for ChannelRecord {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ChannelRecord")
            .field("name", &self.name)
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl Zeroize for ChannelRecord {
    fn zeroize(&mut self) {
        self.name.zeroize();
        self.secret.zeroize();
    }
}

impl Drop for ChannelRecord {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for ChannelRecord {}

impl ChannelRecord {
    /// Serialises to the 68-byte wire form (wiped on drop: it holds the secret).
    pub fn to_bytes(&self) -> Zeroizing<[u8; CHANNEL_RECORD_SIZE]> {
        let mut r = Zeroizing::new([0u8; CHANNEL_RECORD_SIZE]);
        r[4..36].copy_from_slice(&self.name);
        r[36..68].copy_from_slice(&self.secret);
        r
    }

    /// Parses the 68-byte wire form; the 4 leading bytes are ignored.
    pub fn from_bytes(b: &[u8; CHANNEL_RECORD_SIZE]) -> Self {
        let mut r = Reader::new(b);
        let _unused: [u8; 4] = r.array();
        Self {
            name: r.array(),
            secret: r.array(),
        }
    }
}

/// Sequential writer into a fixed buffer; the buffers here are sized to their layout.
struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> Writer<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn put(&mut self, src: &[u8]) {
        if let Some(dst) = self.buf.get_mut(self.pos..self.pos + src.len()) {
            dst.copy_from_slice(src);
        }
        self.pos += src.len();
    }
}

/// Sequential reader over a fixed-size record; reads past the end yield zeros.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn array<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        if let Some(src) = self.buf.get(self.pos..self.pos + N) {
            out.copy_from_slice(src);
        }
        self.pos += N;
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Outcomes
// ---------------------------------------------------------------------------------------------

/// Where [`CompanionStore::load_prefs`] / [`ServerStore::load_prefs`] got the prefs from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefsSource {
    /// A usable `prefs.json`.
    Json,
    /// No `prefs.json`; the legacy binary file was migrated.
    MigratedLegacy,
    /// A `prefs.json` that did not parse; the legacy binary file was used instead.
    RecoveredLegacy,
    /// Nothing usable: the caller's defaults stand.
    Defaults,
}

impl PrefsSource {
    /// Plain text for the boot log line (`Debug` output is compiled out of release firmware).
    pub const fn label(self) -> &'static str {
        match self {
            Self::Json => "prefs.json",
            Self::MigratedLegacy => "migrated from the legacy file",
            Self::RecoveredLegacy => "recovered from the legacy file",
            Self::Defaults => "defaults",
        }
    }
}

/// What was wrong with a prefs file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefsFault {
    /// `prefs.json` exists but is empty.
    Empty,
    /// `prefs.json` is larger than any file this firmware writes.
    TooLarge,
    /// `prefs.json` does not parse.
    Parse(ConfigError),
    /// The legacy companion file is shorter than 90 bytes.
    LegacyTooShort,
    /// The legacy companion file's radio preset is implausible (a foreign layout).
    LegacyRadio,
    /// The legacy file exists but could not be read.
    LegacyUnreadable,
}

/// Result of loading prefs. Prefs are always usable afterwards; `fault` is for the role to
/// report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefsLoad {
    /// Where the values came from.
    pub source: PrefsSource,
    /// A problem found with an existing file, if any. `prefs.json` is replaced by the defaults
    /// (or the migrated values), as ZephCore does.
    pub fault: Option<PrefsFault>,
    /// False if writing `prefs.json` back failed (the values are still in RAM).
    pub persisted: bool,
}

/// Result of loading an identity file.
#[derive(Debug)]
pub enum IdentityLoad {
    /// A coherent identity.
    Loaded(LocalIdentity),
    /// The stored public key did not match its private key; the identity advertises the public
    /// key the private key owns. The file is left alone, so the role should warn every boot.
    Recovered(LocalIdentity),
    /// No identity file: the role generates one and calls `save_identity`.
    Missing,
    /// The file holds no coherent key pair. Its bytes were copied to `<path>.bad` when `parked`;
    /// the role generates a new identity and saves it over the old file.
    Incoherent {
        /// True if the bytes were preserved at the `.bad` path.
        parked: bool,
    },
}

/// Result of loading a record file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ListLoad {
    /// Records delivered to the callback.
    pub count: u32,
    /// True if the file ended inside a record (the partial tail is ignored).
    pub truncated: bool,
}

// ---------------------------------------------------------------------------------------------
// Shared file helpers
// ---------------------------------------------------------------------------------------------

async fn exists<S: Storage>(s: &mut S, path: &str) -> Result<bool, StoreError> {
    match s.len(path).await {
        Ok(_) => Ok(true),
        Err(StoreError::NotFound) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Reads from the start of the file until `buf` is full or the file ends; returns the count
/// (`fs_read` with a capacity).
async fn read_file<S: Storage>(s: &mut S, path: &str, buf: &mut [u8]) -> Result<usize, StoreError> {
    let mut got = 0;
    while got < buf.len() {
        let off = u32::try_from(got).map_err(|_| StoreError::NoSpace)?;
        let n = s.read(path, off, &mut buf[got..]).await?;
        if n == 0 {
            break;
        }
        got += n;
    }
    Ok(got)
}

/// Reads exactly `buf.len()` bytes at `offset`, or fewer at end of file.
async fn read_at<S: Storage>(
    s: &mut S,
    path: &str,
    offset: u32,
    buf: &mut [u8],
) -> Result<usize, StoreError> {
    let mut got = 0;
    while got < buf.len() {
        let off = offset
            .checked_add(u32::try_from(got).map_err(|_| StoreError::NoSpace)?)
            .ok_or(StoreError::NoSpace)?;
        let n = s.read(path, off, &mut buf[got..]).await?;
        if n == 0 {
            break;
        }
        got += n;
    }
    Ok(got)
}

#[cfg(any(test, feature = "contacts-split"))]
/// Removes `path`; a file that is not there is not an error.
async fn remove_if_present<S: Storage>(s: &mut S, path: &str) -> Result<(), StoreError> {
    match s.remove(path).await {
        Ok(()) | Err(StoreError::NotFound) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(any(test, feature = "contacts-split"))]
/// Byte offset of record `k` of a contacts file.
fn file_offset(k: usize) -> Result<u32, StoreError> {
    k.checked_mul(CONTACT_RECORD_SIZE)
        .and_then(|o| u32::try_from(o).ok())
        .ok_or(StoreError::Corrupt)
}

#[cfg(any(test, feature = "contacts-split"))]
/// A migration in progress, as [`paths::CONTACTS_MIG`] records it (11 bytes, inline in the
/// directory entry): the file being split, its record count when the move began, and the
/// overflow files its extra records go to, one piece of [`CONTACTS_CHUNK_SLOTS`] each in
/// ascending order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MigMarker {
    file: u8,
    n0: u16,
    targets: u64,
}

#[cfg(any(test, feature = "contacts-split"))]
/// Bytes of a [`MigMarker`] on flash: file, record count (LE), target set (LE).
const MARKER_LEN: usize = 11;

#[cfg(any(test, feature = "contacts-split"))]
/// The overflow files a split of file `f` may write: numbers above `f`.
const fn targets_allowed(f: usize) -> u64 {
    let all = (1u64 << CONTACT_FILES) - 2; // overflow files 1..=MAX_CONTACT_CHUNKS
    all & !((2u64 << f) - 1)
}

#[cfg(any(test, feature = "contacts-split"))]
impl MigMarker {
    fn to_bytes(self) -> [u8; MARKER_LEN] {
        let mut b = [0u8; MARKER_LEN];
        b[0] = self.file;
        b[1..3].copy_from_slice(&self.n0.to_le_bytes());
        b[3..].copy_from_slice(&self.targets.to_le_bytes());
        b
    }

    fn from_bytes(b: &[u8; MARKER_LEN]) -> Option<Self> {
        let m = Self {
            file: b[0],
            n0: u16::from_le_bytes([b[1], b[2]]),
            targets: u64::from_le_bytes(b[3..].try_into().ok()?),
        };
        (usize::from(m.file) < CONTACT_FILES).then_some(m)
    }

    /// Number of pieces: one per target.
    fn pieces(self) -> usize {
        self.targets.count_ones() as usize
    }

    /// Records `[start, end)` of the source file that piece `j` (from 1) holds.
    fn piece(self, j: usize) -> (usize, usize) {
        let start = contact_file_capacity(usize::from(self.file)) + CONTACTS_CHUNK_SLOTS * (j - 1);
        (
            start,
            (start + CONTACTS_CHUNK_SLOTS).min(usize::from(self.n0)),
        )
    }

    /// The target of each piece, piece 1 first.
    fn target_files(self) -> impl Iterator<Item = usize> {
        (1..CONTACT_FILES).filter(move |&g| self.targets & file_bit(g) != 0)
    }

    /// The shape checks of [`marker_fits`]: the counts and targets are consistent and the
    /// source holds its count at the start or at a piece boundary below it.
    fn shape_fits(self, files: &ContactFiles) -> bool {
        let f = usize::from(self.file);
        let cap = contact_file_capacity(f);
        let n0 = usize::from(self.n0);
        if n0 <= cap
            || self.targets & !targets_allowed(f) != 0
            || self.pieces() != (n0 - cap).div_ceil(CONTACTS_CHUNK_SLOTS)
        {
            return false;
        }
        let c = files.count(f);
        c == n0 || (c >= cap && c < n0 && (c - cap).is_multiple_of(CONTACTS_CHUNK_SLOTS))
    }
}

#[cfg(any(test, feature = "contacts-split"))]
/// What [`paths::CONTACTS_MIG`] holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Marker {
    /// No file.
    Absent,
    /// A file; `None` if it is not a marker this firmware wrote.
    Present(Option<MigMarker>),
}

#[cfg(any(test, feature = "contacts-split"))]
async fn read_contacts_marker<S: Storage>(s: &mut S) -> Result<Marker, StoreError> {
    let mut b = [0u8; MARKER_LEN + 1];
    match read_file(s, paths::CONTACTS_MIG, &mut b).await {
        Ok(MARKER_LEN) => Ok(Marker::Present(
            b[..MARKER_LEN]
                .try_into()
                .ok()
                .and_then(MigMarker::from_bytes),
        )),
        Ok(_) => Ok(Marker::Present(None)),
        Err(StoreError::NotFound) => Ok(Marker::Absent),
        Err(e) => Err(e),
    }
}

#[cfg(any(test, feature = "contacts-split"))]
/// The length of every contacts file (`None`: no such file).
struct ContactFiles {
    len: [Option<u32>; CONTACT_FILES],
}

#[cfg(any(test, feature = "contacts-split"))]
impl ContactFiles {
    async fn scan<S: Storage>(s: &mut S) -> Result<Self, StoreError> {
        let mut len = [None; CONTACT_FILES];
        for (f, l) in len.iter_mut().enumerate() {
            // `f < CONTACT_FILES <= 64` fits a byte.
            *l = match s.len(&contacts_chunk_path(f as u8)).await {
                Ok(n) => Some(n),
                Err(StoreError::NotFound) => None,
                Err(e) => return Err(e),
            };
        }
        Ok(Self { len })
    }

    /// Whole records of file `f`.
    fn count(&self, f: usize) -> usize {
        self.len[f].map_or(0, |n| n as usize / CONTACT_RECORD_SIZE)
    }

    /// Whether file `f` ends inside a record.
    fn partial(&self, f: usize) -> bool {
        self.len[f].is_some_and(|n| !(n as usize).is_multiple_of(CONTACT_RECORD_SIZE))
    }
}

#[cfg(any(test, feature = "contacts-split"))]
/// How the records of oversized files (more records than their slots) are, or will be, split
/// into free overflow files, in the order a migration does it: the one in progress first,
/// then the others by file number, each taking the lowest free numbers above it.
struct SplitPlan {
    /// Splits, the one in progress first.
    jobs: [Option<MigMarker>; CONTACT_FILES],
    /// For each overflow file that receives a piece: the job index and the piece (from 1).
    piece_at: [Option<(u8, u8)>; CONTACT_FILES],
    /// Oversized files with no room for their extra records.
    blocked: u64,
}

#[cfg(any(test, feature = "contacts-split"))]
impl SplitPlan {
    fn new(files: &ContactFiles, active: Option<MigMarker>) -> Self {
        let mut p = Self {
            jobs: [None; CONTACT_FILES],
            piece_at: [None; CONTACT_FILES],
            blocked: 0,
        };
        let mut used = file_bit(0);
        for (f, l) in files.len.iter().enumerate() {
            if l.is_some() {
                used |= file_bit(f);
            }
        }
        let mut n = 0;
        if let Some(m) = active {
            used |= m.targets;
            p.add(n, m);
            n += 1;
        }
        for f in 0..CONTACT_FILES {
            let (cap, c) = (contact_file_capacity(f), files.count(f));
            if c <= cap || active.is_some_and(|m| usize::from(m.file) == f) {
                continue;
            }
            let pieces = (c - cap).div_ceil(CONTACTS_CHUNK_SLOTS);
            let free = targets_allowed(f) & !used;
            let Ok(n0) = u16::try_from(c) else {
                p.blocked |= file_bit(f);
                continue;
            };
            if (free.count_ones() as usize) < pieces {
                p.blocked |= file_bit(f);
                continue;
            }
            let mut targets = 0u64;
            for g in (1..CONTACT_FILES)
                .filter(|&g| free & file_bit(g) != 0)
                .take(pieces)
            {
                targets |= file_bit(g);
            }
            used |= targets;
            p.add(
                n,
                MigMarker {
                    file: f as u8, // f < CONTACT_FILES fits a byte
                    n0,
                    targets,
                },
            );
            n += 1;
        }
        p
    }

    fn add(&mut self, n: usize, m: MigMarker) {
        self.jobs[n] = Some(m);
        for (j, t) in m.target_files().enumerate() {
            // `n`, `j + 1 <= CONTACT_FILES <= 64` fit a byte.
            self.piece_at[t] = Some((n as u8, (j + 1) as u8));
        }
    }
}

#[cfg(any(test, feature = "contacts-split"))]
/// Whether marker `m` describes the volume as an interrupted split left it, so resuming it
/// overwrites nothing but its own copies. A split moves the last piece first and truncates
/// the source below each piece once it is copied, so at any stop: every piece past the
/// source's end is in its target; the highest piece still in the source may have a target
/// holding the start of a copy (a byte prefix of that piece); every lower piece's target does
/// not exist yet. A marker that does not fit (left behind when ZephCore rewrote `/contacts3`
/// after a downgrade, even to the same length) is ignored and the split planned afresh into
/// free file numbers: trusting it could overwrite an overflow file holding the only copy of a
/// contact.
async fn marker_fits<S: Storage>(
    s: &mut S,
    m: MigMarker,
    files: &ContactFiles,
) -> Result<bool, StoreError> {
    if !m.shape_fits(files) {
        return Ok(false);
    }
    let src = usize::from(m.file);
    let c = files.count(src);
    // The highest piece still in the source, and its target.
    let mut half: Option<(usize, usize)> = None;
    for (i, t) in m.target_files().enumerate() {
        let j = i + 1;
        let moved = m.piece(j).0 >= c;
        if moved {
            if files.len[t].is_none() {
                return Ok(false);
            }
        } else {
            if let Some((_, lower)) = half
                && files.len[lower].is_some()
            {
                return Ok(false); // a lower piece's target exists
            }
            half = Some((j, t));
        }
    }
    let Some((j, t)) = half else {
        return Ok(true);
    };
    let Some(len) = files.len[t] else {
        return Ok(true);
    };
    // The target must hold the start of the piece, byte for byte.
    let (start, end) = m.piece(j);
    let len = len as usize;
    if len > (end - start) * CONTACT_RECORD_SIZE {
        return Ok(false);
    }
    let (src_path, t_path) = (contacts_chunk_path(m.file), contacts_chunk_path(t as u8));
    let (mut a, mut b) = ([0u8; CONTACT_RECORD_SIZE], [0u8; CONTACT_RECORD_SIZE]);
    let mut off = 0;
    while off < len {
        let n = (len - off).min(CONTACT_RECORD_SIZE);
        let o = u32::try_from(off).map_err(|_| StoreError::Corrupt)?;
        let so = file_offset(start)?
            .checked_add(o)
            .ok_or(StoreError::Corrupt)?;
        if read_at(s, &t_path, o, &mut a[..n]).await? != n
            || read_at(s, &src_path, so, &mut b[..n]).await? != n
            || a[..n] != b[..n]
        {
            return Ok(false);
        }
        off += n;
    }
    Ok(true)
}

#[cfg(any(test, feature = "contacts-split"))]
/// The marker of a split to resume, if one is there and fits the volume.
async fn active_split<S: Storage>(
    s: &mut S,
    files: &ContactFiles,
) -> Result<(Marker, Option<MigMarker>), StoreError> {
    let marker = read_contacts_marker(s).await?;
    let active = match marker {
        Marker::Present(Some(m)) if marker_fits(s, m, files).await? => Some(m),
        _ => None,
    };
    Ok((marker, active))
}

#[cfg(any(test, feature = "contacts-split"))]
/// Where [`stream_contacts`] delivers records.
struct Sink<'a, F: FnMut(ContactRecord) -> bool> {
    on_contact: &'a mut F,
    out: ListLoad,
    /// Lowest file holding a record the table did not take.
    undelivered: Option<usize>,
}

#[cfg(any(test, feature = "contacts-split"))]
/// Per-file CRC state while loading: the CRC so far and the next record expected, so a file
/// read in several ranges gets a CRC only if they were contiguous and in order.
#[derive(Clone, Copy)]
struct FileCrc {
    crc: Crc32,
    next: usize,
    ok: bool,
}

#[cfg(any(test, feature = "contacts-split"))]
/// Reads whole records `from..to` of contacts file `f` into its CRC and, with `deliver`, into
/// `sink`. Stops early at the end of the file. A record the sink does not take is counted
/// against file `home`: where it will be when a save writes (its source, or the target of a
/// pending split, which a save completes before it writes anything).
#[allow(clippy::too_many_arguments)] // One call shape, four call sites: a struct adds nothing.
async fn stream_contacts<S: Storage, F: FnMut(ContactRecord) -> bool>(
    s: &mut S,
    f: usize,
    from: usize,
    to: usize,
    crcs: &mut [FileCrc; CONTACT_FILES],
    deliver: bool,
    home: usize,
    sink: &mut Sink<'_, F>,
) -> Result<(), StoreError> {
    // `f < CONTACT_FILES <= 64` fits a byte.
    let path = contacts_chunk_path(f as u8);
    let st = &mut crcs[f];
    if st.next != from {
        st.ok = false;
    }
    let mut rec = [0u8; CONTACT_RECORD_SIZE];
    for k in from..to {
        let got = read_at(s, &path, file_offset(k)?, &mut rec).await?;
        if got != CONTACT_RECORD_SIZE {
            break; // the file ends (a partial record is reported by the caller)
        }
        st.crc.update(&rec);
        st.next = k + 1;
        if !deliver {
            continue;
        }
        if (sink.on_contact)(ContactRecord::from_bytes(&rec)) {
            sink.out.count += 1;
        } else {
            sink.undelivered = Some(sink.undelivered.map_or(home, |u| u.min(home)));
        }
    }
    Ok(())
}

#[cfg(any(test, feature = "contacts-split"))]
/// CRC-32 and number of the records to save in slots `lo..hi` of `next`, and whether `next`
/// ended there.
fn scan_contacts(
    next: &mut impl FnMut(u32) -> Option<ContactRecord>,
    lo: u32,
    hi: u32,
) -> (u32, u16, bool) {
    let mut crc = Crc32::new();
    let mut count = 0u16;
    for i in lo..hi {
        let Some(c) = next(i) else {
            return (crc.finish(), count, true);
        };
        if c.kind != ADV_TYPE_NONE {
            crc.update(&c.to_bytes());
            count += 1;
        }
    }
    (crc.finish(), count, false)
}

async fn load_identity<S: Storage>(
    s: &mut S,
    path: &str,
    bad_path: &str,
) -> Result<IdentityLoad, StoreError> {
    let mut buf = Zeroizing::new([0u8; IDENTITY_READ_MAX]);
    let n = match read_file(s, path, &mut buf[..]).await {
        Ok(n) => n,
        Err(StoreError::NotFound) => return Ok(IdentityLoad::Missing),
        Err(e) => return Err(e),
    };
    let data = &buf[..n];
    let found = if n >= PRV_KEY_SIZE {
        match LocalIdentity::from_storage(data) {
            Ok(id) => Some(IdentityLoad::Loaded(id)),
            Err(_) => recover_identity(data).map(IdentityLoad::Recovered),
        }
    } else {
        None
    };
    let out = match found {
        Some(f) => f,
        None => {
            // The caller will generate a fresh identity and save it over `path`; the old
            // private key may still be recoverable by hand.
            let parked = s
                .write_atomic(bad_path, &mut SliceSource::new(data))
                .await
                .is_ok();
            IdentityLoad::Incoherent { parked }
        }
    };
    Ok(out)
}

/// `recoverFromStorage`: adopt one half of a 96-byte blob if exactly one half is a valid private
/// key; refuse to guess when both are.
fn recover_identity(data: &[u8]) -> Option<LocalIdentity> {
    if data.len() != PUB_KEY_SIZE + PRV_KEY_SIZE {
        return None;
    }
    let mut found: Option<&[u8]> = None;
    for cand in [&data[PUB_KEY_SIZE..], &data[..PRV_KEY_SIZE]] {
        let prv: &[u8; PRV_KEY_SIZE] = cand.try_into().ok()?;
        if LocalIdentity::validate_private_key(prv) {
            if found.is_some() {
                return None;
            }
            found = Some(cand);
        }
    }
    LocalIdentity::from_storage(found?).ok()
}

async fn save_identity<S: Storage>(
    s: &mut S,
    path: &str,
    id: &LocalIdentity,
) -> Result<(), StoreError> {
    let bytes = id.to_storage();
    s.write_atomic(path, &mut SliceSource::new(&bytes[..]))
        .await
}

/// Which prefs schema a store uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Companion,
    Server,
}

enum JsonState {
    Absent,
    Fault(PrefsFault),
    Loaded,
}

async fn load_prefs_json<S: Storage>(
    s: &mut S,
    path: &str,
    kind: Kind,
    p: &mut NodePrefs,
    build: &BuildDefaults,
) -> Result<JsonState, StoreError> {
    let size = match s.len(path).await {
        Ok(n) => n,
        Err(StoreError::NotFound) => return Ok(JsonState::Absent),
        Err(e) => return Err(e),
    };
    if size == 0 {
        return Ok(JsonState::Fault(PrefsFault::Empty));
    }
    let mut buf = [0u8; PREFS_JSON_MAX];
    if usize::try_from(size).map_or(true, |n| n > buf.len()) {
        return Ok(JsonState::Fault(PrefsFault::TooLarge));
    }
    let n = read_file(s, path, &mut buf).await?;
    let data = &buf[..n];
    let res = match kind {
        Kind::Companion => companion_from_json(p, data, build),
        Kind::Server => server_from_json(p, data, build),
    };
    Ok(match res {
        Ok(()) => JsonState::Loaded,
        Err(e) => JsonState::Fault(PrefsFault::Parse(e)),
    })
}

async fn load_prefs_legacy<S: Storage>(
    s: &mut S,
    path: &str,
    kind: Kind,
    p: &mut NodePrefs,
    build: &BuildDefaults,
) -> Result<(), PrefsFault> {
    let mut buf = [0u8; LEGACY_READ_MAX];
    let n = read_file(s, path, &mut buf)
        .await
        .map_err(|_| PrefsFault::LegacyUnreadable)?;
    let data = &buf[..n];
    match kind {
        Kind::Companion => {
            legacy::companion_decode(p, data, build).map_err(|e| match e {
                LegacyError::TooShort => PrefsFault::LegacyTooShort,
                LegacyError::RadioOutOfRange => PrefsFault::LegacyRadio,
            })?;
            legacy::companion_upgrade(p, build);
        }
        Kind::Server => legacy::server_decode(p, data, build),
    }
    Ok(())
}

/// True if the file holds exactly `want` (so a save that would not change it can be skipped).
async fn file_equals<S: Storage>(s: &mut S, path: &str, want: &[u8]) -> bool {
    if s.len(path).await.ok().and_then(|n| usize::try_from(n).ok()) != Some(want.len()) {
        return false;
    }
    let mut chunk = [0u8; 64];
    let mut off = 0;
    while off < want.len() {
        let end = (off + chunk.len()).min(want.len());
        let part = &mut chunk[..end - off];
        let Ok(o) = u32::try_from(off) else {
            return false;
        };
        match read_at(s, path, o, part).await {
            Ok(n) if n == part.len() && *part == want[off..end] => off = end,
            _ => return false,
        }
    }
    true
}

/// Writes `prefs.json`; a server file takes the options `J` picks.
async fn save_prefs<S: Storage, J: ServerJsonOpts>(
    s: &mut S,
    path: &str,
    kind: Kind,
    p: &NodePrefs,
) -> Result<bool, StoreError> {
    let mut buf = [0u8; PREFS_JSON_MAX];
    let mut w = SliceWriter::new(&mut buf);
    match kind {
        Kind::Companion => companion_to_json(p, &mut w),
        Kind::Server => server_to_json(p, &mut w, J::OPTS),
    }
    .map_err(|_| StoreError::NoSpace)?;
    let bytes = w.as_bytes();
    // Most callers save whatever a command touched, including a value set to what it already
    // was; keep those off the flash.
    if file_equals(s, path, bytes).await {
        return Ok(false);
    }
    s.write_atomic(path, &mut SliceSource::new(bytes)).await?;
    Ok(true)
}

/// Whether the radio preset counts as configured after a prefs load, keeping the `radio_unset`
/// marker in step (see [`crate::tx_guard`]): prefs found (any source but `Defaults`) are
/// configured unless the marker says the volume never had a preset set; a boot on defaults is
/// not, and (best effort) writes the marker so the next boot knows. A read error is
/// "unconfigured": the safe side.
async fn resolve_radio_configured<S: Storage>(s: &mut S, marker: &str, load: &PrefsLoad) -> bool {
    if load.source == PrefsSource::Defaults {
        if !matches!(exists(s, marker).await, Ok(true)) {
            let _ = s.write_atomic(marker, &mut SliceSource::new(&[])).await;
        }
        return false;
    }
    matches!(exists(s, marker).await, Ok(false))
}

/// Removes the marker. A missing file is fine.
async fn clear_radio_unset<S: Storage>(s: &mut S, marker: &str) -> Result<(), StoreError> {
    match s.remove(marker).await {
        Ok(()) | Err(StoreError::NotFound) => Ok(()),
        Err(e) => Err(e),
    }
}

async fn load_prefs<S: Storage, J: ServerJsonOpts>(
    s: &mut S,
    json_path: &str,
    legacy_path: &str,
    kind: Kind,
    p: &mut NodePrefs,
    build: &BuildDefaults,
) -> Result<PrefsLoad, StoreError> {
    let json = load_prefs_json(s, json_path, kind, p, build).await?;
    let (had_json, mut fault) = match json {
        JsonState::Loaded => {
            return Ok(PrefsLoad {
                source: PrefsSource::Json,
                fault: None,
                persisted: true,
            });
        }
        JsonState::Absent => (false, None),
        JsonState::Fault(f) => (true, Some(f)),
    };
    // No usable prefs.json: the legacy binary file, read once and migrated. It is kept.
    let mut source = PrefsSource::Defaults;
    if exists(s, legacy_path).await? {
        match load_prefs_legacy(s, legacy_path, kind, p, build).await {
            Ok(()) => {
                source = if had_json {
                    PrefsSource::RecoveredLegacy
                } else {
                    PrefsSource::MigratedLegacy
                };
            }
            Err(f) => fault = fault.or(Some(f)),
        }
    }
    // Persist, so flash holds a prefs file from boot 1 and later code can trust it.
    let persisted = save_prefs::<S, J>(s, json_path, kind, p).await.is_ok();
    Ok(PrefsLoad {
        source,
        fault,
        persisted,
    })
}

// ---------------------------------------------------------------------------------------------
// Companion store
// ---------------------------------------------------------------------------------------------

/// Persistence for the companion role: identity, prefs, contacts, channels.
#[derive(Debug)]
pub struct CompanionStore<S: Storage> {
    storage: S,
    build: BuildDefaults,
}

impl<S: Storage> CompanionStore<S> {
    /// Wraps `storage`; `build` carries the Kconfig-dependent defaults.
    pub fn new(storage: S, build: BuildDefaults) -> Self {
        Self { storage, build }
    }

    /// The underlying storage.
    pub fn storage(&mut self) -> &mut S {
        &mut self.storage
    }

    /// Gives the storage back.
    pub fn into_storage(self) -> S {
        self.storage
    }

    /// Loads `/_main.id` (`loadMainIdentity`).
    ///
    /// # Errors
    ///
    /// A device error from the storage. A missing or damaged file is an [`IdentityLoad`] value.
    pub async fn load_identity(&mut self) -> Result<IdentityLoad, StoreError> {
        load_identity(
            &mut self.storage,
            paths::COMPANION_IDENTITY,
            paths::COMPANION_IDENTITY_BAD,
        )
        .await
    }

    /// Saves the identity as `pub ‖ prv`, 96 bytes (`saveMainIdentity`).
    ///
    /// # Errors
    ///
    /// The storage error; the old file is kept.
    pub async fn save_identity(&mut self, id: &LocalIdentity) -> Result<(), StoreError> {
        save_identity(&mut self.storage, paths::COMPANION_IDENTITY, id).await
    }

    /// Loads prefs over `prefs`, which the caller has filled with [`NodePrefs::companion`]
    /// (`loadPrefs`). Falls back to the legacy `new_prefs`, then to the defaults, and then writes
    /// `prefs.json` so it exists from boot 1.
    ///
    /// # Errors
    ///
    /// A device error while reading `prefs.json`. A damaged file is reported in
    /// [`PrefsLoad::fault`], not as an error.
    pub async fn load_prefs(&mut self, prefs: &mut NodePrefs) -> Result<PrefsLoad, StoreError> {
        load_prefs::<_, PlainJson>(
            &mut self.storage,
            paths::COMPANION_PREFS_JSON,
            paths::COMPANION_PREFS_LEGACY,
            Kind::Companion,
            prefs,
            &self.build,
        )
        .await
    }

    /// Whether a radio preset was set: see [`crate::tx_guard`]. Call after
    /// [`load_prefs`](Self::load_prefs) with its result; a boot that found no prefs writes the
    /// `radio_unset` marker here.
    pub async fn radio_configured(&mut self, load: &PrefsLoad) -> bool {
        resolve_radio_configured(&mut self.storage, paths::COMPANION_RADIO_UNSET, load).await
    }

    /// Removes the `radio_unset` marker once a preset has been saved with the prefs.
    ///
    /// # Errors
    ///
    /// The storage error; the marker then stays (the node reads as unconfigured at the next
    /// boot, the safe side).
    pub async fn clear_radio_unset(&mut self) -> Result<(), StoreError> {
        clear_radio_unset(&mut self.storage, paths::COMPANION_RADIO_UNSET).await
    }

    /// Writes `prefs.json`; a file that already holds exactly this is left alone. Returns
    /// whether the flash was written.
    ///
    /// # Errors
    ///
    /// The storage error; the old file is kept.
    pub async fn save_prefs(&mut self, prefs: &NodePrefs) -> Result<bool, StoreError> {
        save_prefs::<_, PlainJson>(
            &mut self.storage,
            paths::COMPANION_PREFS_JSON,
            Kind::Companion,
            prefs,
        )
        .await
    }

    /// Splits every oversized contacts file (more records than its slots: a `/contacts3`
    /// ZephCore wrote, or a damaged overflow file) by moving its extra records into free
    /// overflow files, so that every file holds at most its slots. Run at boot before
    /// [`load_contacts`](Self::load_contacts); a save runs it again first while it has not
    /// finished ([`ContactsLayout::migration_pending`], set here on an error and cleared on
    /// success). Nothing to do is a cheap no-op.
    ///
    /// Power-safe at every step, so no record is lost whatever operation a power cut stops.
    /// One file at a time: a marker ([`paths::CONTACTS_MIG`]) records the file, its record
    /// count and the target overflow files (the lowest free numbers above it; a file that
    /// exists is never a target). Then, last piece first, each piece of
    /// [`CONTACTS_CHUNK_SLOTS`] records is copied into its target and the source is truncated
    /// below it; truncating needs no free space. Last, the marker is removed. A rerun resumes
    /// from the marker if it still fits the files (see below), else plans afresh. Before and
    /// after, and at every step between, [`load_contacts`](Self::load_contacts) delivers the
    /// records in the same order, the one the split leaves.
    ///
    /// Downgrade and re-upgrade: ZephCore reads only `/contacts3`, so after a downgrade the
    /// overflow files are invisible to it but stay on the volume, and ZephCore rewrites the
    /// head with every contact it holds (growing it past [`CONTACTS_HEAD_SLOTS`] again). It
    /// may also leave a marker of a split a power cut interrupted; a marker whose count does
    /// not fit the files is ignored, so the old targets (which may hold the only copy of a
    /// contact) are never overwritten. Back on EmberMesh the head's extra records go to free
    /// overflow files, and the load merges both. Where a contact is in a stale overflow file
    /// numbered below the head's new pieces and also in the head, the stale copy loads first
    /// and wins: an edit made under ZephCore to such a contact (a new path, name or position)
    /// is lost, and a contact deleted under ZephCore comes back. No contact is lost.
    ///
    /// A file whose extra records do not fit the free overflow file numbers is left whole
    /// ([`ContactsLayout::migration_blocked`]): its extras load last, and saves leave it and
    /// every file above it alone ([`ContactsLayout::keep_from`]). With twice the overflow
    /// files the largest table needs and a compacting save after each boot that found work
    /// ([`ContactsLayout::needs_compaction`]), this takes several downgrade and re-upgrade
    /// rounds without a single contacts save in between.
    ///
    /// On a volume that holds two copies ([`Storage::atomic_replace_preferred`]) the head
    /// keeps every record and nothing moves; a stale marker is removed. Without the split
    /// layout ([`CONTACTS_SPLIT`] false) nothing is done.
    ///
    /// # Errors
    ///
    /// The storage error; what was done so far is kept and resumed later.
    pub async fn migrate_contacts(
        &mut self,
        layout: &mut ContactsLayout,
    ) -> Result<(), StoreError> {
        let r = self.migrate_contacts_inner(layout).await;
        layout.migration_pending = r.is_err();
        r
    }

    /// Without the split layout no file is ever split.
    #[cfg(not(any(test, feature = "contacts-split")))]
    async fn migrate_contacts_inner(
        &mut self,
        _layout: &mut ContactsLayout,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    #[cfg(any(test, feature = "contacts-split"))]
    async fn migrate_contacts_inner(
        &mut self,
        layout: &mut ContactsLayout,
    ) -> Result<(), StoreError> {
        let s = &mut self.storage;
        if s.atomic_replace_preferred(paths::CONTACTS) {
            return remove_if_present(s, paths::CONTACTS_MIG).await;
        }
        // Each round finishes one split.
        for _ in 0..=CONTACT_FILES {
            let files = ContactFiles::scan(s).await?;
            let (marker, active) = active_split(s, &files).await?;
            let plan = SplitPlan::new(&files, active);
            layout.migration_blocked = plan.blocked != 0;
            for f in (0..CONTACT_FILES).filter(|&f| plan.blocked & file_bit(f) != 0) {
                layout.keep(f);
            }
            let Some(job) = plan.jobs[0] else {
                if marker != Marker::Absent {
                    remove_if_present(s, paths::CONTACTS_MIG).await?;
                }
                return Ok(());
            };
            if active.is_none() {
                s.write_atomic(paths::CONTACTS_MIG, &mut SliceSource::new(&job.to_bytes()))
                    .await?;
            }
            let src = usize::from(job.file);
            let src_path = contacts_chunk_path(job.file);
            let mut targets = [0usize; CONTACT_FILES];
            let pieces = job.pieces();
            for (slot, t) in targets.iter_mut().zip(job.target_files()) {
                *slot = t;
            }
            let mut cur = files.count(src);
            let mut buf = [0u8; MIGRATE_BATCH * CONTACT_RECORD_SIZE];
            for j in (1..=pieces).rev() {
                let (start, end) = job.piece(j);
                if cur <= start {
                    continue; // moved before a power cut
                }
                let t = targets[j - 1];
                let path = contacts_chunk_path(t as u8); // t < CONTACT_FILES fits a byte
                let mut k = start;
                while k < end {
                    let n = (end - k).min(MIGRATE_BATCH);
                    let bytes = &mut buf[..n * CONTACT_RECORD_SIZE];
                    if read_at(s, &src_path, file_offset(k)?, bytes).await? != bytes.len() {
                        return Err(StoreError::Corrupt); // the file shrank under us
                    }
                    if k == start {
                        s.write_in_place(&path, &mut SliceSource::new(bytes))
                            .await?;
                    } else {
                        s.write_at(&path, file_offset(k - start)?, bytes).await?;
                    }
                    k += n;
                }
                s.truncate(&src_path, file_offset(start)?).await?;
                cur = start;
                layout.crc[t] = None;
                layout.records[t] = (end - start) as u16; // at most CONTACTS_CHUNK_SLOTS
            }
            remove_if_present(s, paths::CONTACTS_MIG).await?;
            layout.crc[src] = None;
            layout.records[src] = u16::try_from(cur).unwrap_or(u16::MAX);
        }
        Err(StoreError::Corrupt)
    }

    /// Offers every stored contact to `on_contact`, in order, and fills `layout` with what the
    /// files hold. `on_contact` returns true when the table holds the contact afterwards (it
    /// took it, or already held its key) and false when it did not take it (the table is
    /// full); the contact is then left on flash.
    ///
    /// Reads `/contacts3`, then every overflow file `/contacts3.1` to `/contacts3.48` that
    /// exists (a missing one in between is skipped), each up to its slots. While a split is
    /// unfinished (see [`migrate_contacts`](Self::migrate_contacts)), the extra records of an
    /// oversized file come where the split puts them; those of a file that cannot be split
    /// come last. A partial trailing record of any file is ignored and reported. A missing
    /// head is an empty list.
    ///
    /// After a power cut during a save, a record can be in two files; the first copy delivered
    /// is the newer one. The caller must skip a key it already holds and return true, or the
    /// record is held twice. The files holding records it did not take are protected from
    /// saves ([`ContactsLayout::keep_from`]): the lowest such file, counting a record of an
    /// unfinished split at its target (a save finishes the split before it writes).
    ///
    /// # Errors
    ///
    /// A device error while reading; `layout` is then only partly filled.
    #[cfg(any(test, feature = "contacts-split"))]
    pub async fn load_contacts(
        &mut self,
        layout: &mut ContactsLayout,
        mut on_contact: impl FnMut(ContactRecord) -> bool,
    ) -> Result<ListLoad, StoreError> {
        *layout = ContactsLayout::default();
        let mut sink = Sink {
            on_contact: &mut on_contact,
            out: ListLoad::default(),
            undelivered: None,
        };
        let s = &mut self.storage;
        let files = ContactFiles::scan(s).await?;
        let plan = if s.atomic_replace_preferred(paths::CONTACTS) {
            None
        } else {
            let (_, active) = active_split(s, &files).await?;
            Some(SplitPlan::new(&files, active))
        };
        let mut crcs = [FileCrc {
            crc: Crc32::new(),
            next: 0,
            ok: true,
        }; CONTACT_FILES];
        for g in 0..CONTACT_FILES {
            let piece = plan.as_ref().and_then(|p| {
                let (n, j) = p.piece_at[g]?;
                Some((p.jobs[usize::from(n)]?, usize::from(j)))
            });
            if let Some((job, j)) = piece {
                // Piece `j` of a split: still in its source, or already moved here (a copy
                // being made beside a source that still holds it only feeds the CRC).
                let src = usize::from(job.file);
                let (start, end) = job.piece(j);
                let in_src = files.count(src) > start;
                if in_src {
                    stream_contacts(s, src, start, end, &mut crcs, true, g, &mut sink).await?;
                }
                if files.len[g].is_some() {
                    let c = files.count(g);
                    stream_contacts(s, g, 0, c, &mut crcs, !in_src, g, &mut sink).await?;
                }
            } else if files.len[g].is_some() {
                let c = files.count(g);
                let end = if plan.is_some() {
                    c.min(contact_file_capacity(g))
                } else {
                    c
                };
                stream_contacts(s, g, 0, end, &mut crcs, true, g, &mut sink).await?;
            }
        }
        if let Some(p) = &plan {
            for f in (0..CONTACT_FILES).filter(|&f| p.blocked & file_bit(f) != 0) {
                let (cap, c) = (contact_file_capacity(f), files.count(f));
                stream_contacts(s, f, cap, c, &mut crcs, true, f, &mut sink).await?;
                layout.keep(f);
            }
            layout.migration_pending = p.jobs[0].is_some();
            layout.migration_blocked = p.blocked != 0;
        }
        for (f, st) in crcs.iter().enumerate() {
            if files.len[f].is_none() {
                if f > 0 {
                    layout.crc[f] = Some(EMPTY_CRC); // known absent
                }
                continue;
            }
            let c = files.count(f);
            let partial = files.partial(f);
            sink.out.truncated |= partial;
            layout.crc[f] = (st.ok && st.next == c && !partial).then(|| st.crc.finish());
            layout.records[f] = u16::try_from(c).unwrap_or(u16::MAX);
        }
        if let Some(u) = sink.undelivered {
            layout.keep(u);
        }
        Ok(sink.out)
    }

    /// Saves the contacts `next(0)`, `next(1)`, ... (table slots, until it returns `None`)
    /// (`saveContacts`). Records of type `ADV_TYPE_NONE` are skipped. Returns the number of
    /// records saved. `layout` is what the files hold (from
    /// [`load_contacts`](Self::load_contacts) and earlier saves) and is updated.
    ///
    /// Slot `i` goes to the file covering it (see [`CONTACTS_HEAD_SLOTS`] and
    /// [`CONTACTS_CHUNK_SLOTS`]), so a file can hold fewer records than slots. A pending
    /// migration runs first. Then the files are written in ascending order, each replaced
    /// whole ([`Storage::write_in_place`]), and only where its records differ from `layout`;
    /// an overflow file left with no records is removed. The table only ever moves a record to
    /// a lower slot, so a power cut part-way can leave a record in two files (the first wins
    /// on load) but never in none: only changes not yet written are lost (a removed contact
    /// may come back), never a contact saved before.
    ///
    /// Files from [`ContactsLayout::keep_from`] on are left alone: they hold records the table
    /// does not (see [`load_contacts`](Self::load_contacts)); changes to the slots they cover
    /// are not saved, and the save sets [`ContactsLayout::unsaved`] after writing the rest.
    ///
    /// Where the volume can hold two copies ([`Storage::atomic_replace_preferred`], ZephCore's
    /// `/ext`), every record goes to `/contacts3`, replaced atomically, and the overflow files
    /// are removed afterwards.
    ///
    /// # Errors
    ///
    /// The first storage error; the save stops there and the files already written stay.
    /// [`StoreError::NoSpace`] without writing anything if a record lies beyond
    /// [`MAX_CONTACT_SLOTS`] on a volume without atomic replace.
    #[cfg(any(test, feature = "contacts-split"))]
    pub async fn save_contacts(
        &mut self,
        layout: &mut ContactsLayout,
        mut next: impl FnMut(u32) -> Option<ContactRecord>,
    ) -> Result<u32, StoreError> {
        layout.unsaved = false;
        if self.storage.atomic_replace_preferred(paths::CONTACTS) {
            return self.save_contacts_atomic(layout, next).await;
        }
        // Slots the split layout cannot hold.
        let mut i = MAX_CONTACT_SLOTS as u32;
        while let Some(c) = next(i) {
            if c.kind != ADV_TYPE_NONE {
                return Err(StoreError::NoSpace);
            }
            i = i.checked_add(1).ok_or(StoreError::NoSpace)?;
        }
        let oversized = layout
            .records
            .iter()
            .enumerate()
            .any(|(f, &n)| usize::from(n) > contact_file_capacity(f));
        if layout.migration_pending || layout.crc[0].is_none() || oversized {
            self.migrate_contacts(layout).await?;
        }
        let keep = layout.keep_from.map_or(CONTACT_FILES, usize::from);
        let s = &mut self.storage;
        let mut total = 0u32;
        let mut ended = false;
        let mut unsaved = false;
        for f in 0..CONTACT_FILES {
            let (lo, hi) = contact_file_slots(f);
            let (lo, hi) = (lo as u32, hi as u32); // at most MAX_CONTACT_SLOTS
            let (crc, count) = if ended {
                (EMPTY_CRC, 0)
            } else {
                let (crc, count, end) = scan_contacts(&mut next, lo, hi);
                ended = end;
                (crc, count)
            };
            total += u32::from(count);
            let known = layout.crc[f] == Some(crc) && layout.records[f] == count;
            if known {
                continue;
            }
            if f >= keep {
                unsaved = true;
                continue;
            }
            let path = contacts_chunk_path(f as u8); // f < CONTACT_FILES fits a byte
            let r = if f > 0 && count == 0 {
                remove_if_present(s, &path).await
            } else {
                let mut idx = lo;
                let mut src = RecordSource::new(|| {
                    while idx < hi {
                        let c = next(idx)?;
                        idx += 1;
                        if c.kind != ADV_TYPE_NONE {
                            return Some(c.to_bytes());
                        }
                    }
                    None
                });
                s.write_in_place(&path, &mut src).await
            };
            if let Err(e) = r {
                layout.crc[f] = None;
                return Err(e);
            }
            layout.crc[f] = Some(crc);
            layout.records[f] = count;
        }
        layout.unsaved = unsaved;
        Ok(total)
    }

    /// [`save_contacts`](Self::save_contacts) on a volume that holds two copies.
    #[cfg(any(test, feature = "contacts-split"))]
    async fn save_contacts_atomic(
        &mut self,
        layout: &mut ContactsLayout,
        mut next: impl FnMut(u32) -> Option<ContactRecord>,
    ) -> Result<u32, StoreError> {
        let mut crc = Crc32::new();
        let mut count = 0u32;
        let mut i = 0u32;
        while let Some(c) = next(i) {
            if c.kind != ADV_TYPE_NONE {
                crc.update(&c.to_bytes());
                count += 1;
            }
            i = i.checked_add(1).ok_or(StoreError::NoSpace)?;
        }
        let crc = crc.finish();
        let records = u16::try_from(count).unwrap_or(u16::MAX);
        let keep = layout.keep_from.map_or(CONTACT_FILES, usize::from);
        let s = &mut self.storage;
        if layout.crc[0] != Some(crc) || layout.records[0] != records {
            if keep == 0 {
                // The head holds records the table does not: it is left alone.
                layout.unsaved = true;
                return Ok(count);
            }
            let mut idx = 0u32;
            let mut src = RecordSource::new(|| {
                loop {
                    let c = next(idx)?;
                    idx += 1;
                    if c.kind != ADV_TYPE_NONE {
                        return Some(c.to_bytes());
                    }
                }
            });
            if let Err(e) = s.write_atomic(paths::CONTACTS, &mut src).await {
                layout.crc[0] = None;
                return Err(e);
            }
            layout.crc[0] = Some(crc);
            layout.records[0] = records;
        }
        // Every record the table has is in the head now: the overflow files below the kept
        // ones are copies.
        for f in 1..keep {
            if layout.crc[f] == Some(EMPTY_CRC) && layout.records[f] == 0 {
                continue;
            }
            let path = contacts_chunk_path(f as u8); // f < CONTACT_FILES fits a byte
            if let Err(e) = remove_if_present(s, &path).await {
                layout.crc[f] = None;
                return Err(e);
            }
            layout.crc[f] = Some(EMPTY_CRC);
            layout.records[f] = 0;
        }
        layout.migration_pending = false;
        Ok(count)
    }

    /// Offers the contacts in `/contacts3` to `on_contact`, in order, until it returns false
    /// or the file ends: a build without the split layout ([`CONTACTS_SPLIT`] false), where
    /// contacts are in that one file. `layout` is reset and stays empty. A partial trailing
    /// record is ignored and reported; a missing file is an empty list.
    ///
    /// # Errors
    ///
    /// A device error while reading.
    #[cfg(not(any(test, feature = "contacts-split")))]
    pub async fn load_contacts(
        &mut self,
        layout: &mut ContactsLayout,
        on_contact: impl FnMut(ContactRecord) -> bool,
    ) -> Result<ListLoad, StoreError> {
        *layout = ContactsLayout::default();
        self.load_contacts_head(on_contact).await
    }

    /// Saves the contacts `next(0)`, `next(1)`, ... (table slots, until it returns `None`)
    /// into `/contacts3` alone (`saveContacts`): a build without the split layout
    /// ([`CONTACTS_SPLIT`] false). Records of type `ADV_TYPE_NONE` are skipped. Returns the
    /// number of records saved. `layout` is not used.
    ///
    /// # Errors
    ///
    /// The storage error.
    #[cfg(not(any(test, feature = "contacts-split")))]
    pub async fn save_contacts(
        &mut self,
        layout: &mut ContactsLayout,
        next: impl FnMut(u32) -> Option<ContactRecord>,
    ) -> Result<u32, StoreError> {
        layout.unsaved = false;
        self.save_contacts_head(next).await
    }

    /// [`load_contacts`](Self::load_contacts) in a build without the split layout: streams
    /// `/contacts3` alone until `on_contact` refuses a contact or the file ends; `layout`
    /// stays empty. Overflow files are not read: only the split layout writes them, and no
    /// tool moves a volume between boards (a backup is restored onto its own board).
    #[cfg(any(test, not(feature = "contacts-split")))]
    async fn load_contacts_head(
        &mut self,
        mut on_contact: impl FnMut(ContactRecord) -> bool,
    ) -> Result<ListLoad, StoreError> {
        let mut out = ListLoad::default();
        let mut rec = [0u8; CONTACT_RECORD_SIZE];
        let mut off = 0u32;
        loop {
            let n = match read_at(&mut self.storage, paths::CONTACTS, off, &mut rec).await {
                Ok(n) => n,
                Err(StoreError::NotFound) => return Ok(out),
                Err(e) => return Err(e),
            };
            if n == 0 {
                return Ok(out);
            }
            if n != CONTACT_RECORD_SIZE {
                out.truncated = true;
                return Ok(out);
            }
            if !on_contact(ContactRecord::from_bytes(&rec)) {
                return Ok(out);
            }
            out.count += 1;
            off = off
                .checked_add(CONTACT_RECORD_SIZE as u32)
                .ok_or(StoreError::Corrupt)?;
        }
    }

    /// [`save_contacts`](Self::save_contacts) in a build without the split layout: rewrites
    /// `/contacts3` with every contact, replaced atomically where the volume holds two copies
    /// and in place elsewhere (as ZephCore).
    #[cfg(any(test, not(feature = "contacts-split")))]
    async fn save_contacts_head(
        &mut self,
        mut next: impl FnMut(u32) -> Option<ContactRecord>,
    ) -> Result<u32, StoreError> {
        let mut idx = 0u32;
        let mut written = 0u32;
        let mut src = RecordSource::new(|| {
            loop {
                let c = next(idx)?;
                idx += 1;
                if c.kind != ADV_TYPE_NONE {
                    written += 1;
                    return Some(c.to_bytes());
                }
            }
        });
        if self.storage.atomic_replace_preferred(paths::CONTACTS) {
            self.storage.write_atomic(paths::CONTACTS, &mut src).await?;
        } else {
            self.storage
                .write_in_place(paths::CONTACTS, &mut src)
                .await?;
        }
        drop(src);
        Ok(written)
    }

    /// Streams `channels2` to `on_channel(index, record)` until it returns false or the file
    /// ends (`loadChannels`). At most 256 channels.
    ///
    /// # Errors
    ///
    /// A device error while reading.
    pub async fn load_channels(
        &mut self,
        mut on_channel: impl FnMut(u8, ChannelRecord) -> bool,
    ) -> Result<ListLoad, StoreError> {
        let mut out = ListLoad::default();
        let mut rec = Zeroizing::new([0u8; CHANNEL_RECORD_SIZE]);
        let mut off = 0u32;
        for idx in 0..=u8::MAX {
            let n = match read_at(&mut self.storage, paths::CHANNELS, off, &mut rec[..]).await {
                Ok(n) => n,
                Err(StoreError::NotFound) => break,
                Err(e) => return Err(e),
            };
            if n == 0 {
                break;
            }
            if n != CHANNEL_RECORD_SIZE {
                out.truncated = true;
                break;
            }
            let keep_going = on_channel(idx, ChannelRecord::from_bytes(&rec));
            out.count += 1;
            off += CHANNEL_RECORD_SIZE as u32;
            if !keep_going {
                break;
            }
        }
        Ok(out)
    }

    /// Rewrites `channels2` from `next(0)`, `next(1)`, ... until it returns `None`
    /// (`saveChannels`). At most 256 channels. Returns the number written.
    ///
    /// # Errors
    ///
    /// The storage error; the old file is kept.
    pub async fn save_channels(
        &mut self,
        mut next: impl FnMut(u8) -> Option<ChannelRecord>,
    ) -> Result<u32, StoreError> {
        let mut idx = 0u16;
        {
            let mut src = RecordSource::new(|| {
                let i = u8::try_from(idx).ok()?;
                let c = next(i)?;
                idx += 1;
                // `c` and the `Zeroizing` copy are wiped when they drop here.
                Some(*c.to_bytes())
            });
            self.storage.write_atomic(paths::CHANNELS, &mut src).await?;
        }
        Ok(u32::from(idx))
    }

    /// Reads `/find_acl` (the find-me allow list) into `buf`; returns the byte count. A missing
    /// file reads as 0 bytes. A file longer than `buf` fills it, so the caller sees a length it
    /// does not accept.
    ///
    /// # Errors
    ///
    /// The storage error.
    pub async fn load_find_acl(&mut self, buf: &mut [u8]) -> Result<usize, StoreError> {
        match read_file(&mut self.storage, paths::COMPANION_FIND_ACL, buf).await {
            Err(StoreError::NotFound) => Ok(0),
            r => r,
        }
    }

    /// Replaces `/find_acl` atomically with `data`.
    ///
    /// # Errors
    ///
    /// The storage error; the old file is kept.
    pub async fn save_find_acl(&mut self, data: &[u8]) -> Result<(), StoreError> {
        self.storage
            .write_atomic(paths::COMPANION_FIND_ACL, &mut SliceSource::new(data))
            .await
    }

    /// Reads `/crypto_pol` (the crypto policy table) into `buf`; returns the byte count. A
    /// missing file reads as 0 bytes. A file longer than `buf` fills it, so the caller sees a
    /// length it does not accept.
    ///
    /// # Errors
    ///
    /// The storage error.
    #[cfg(feature = "crypto-v2")]
    pub async fn load_crypto_pol(&mut self, buf: &mut [u8]) -> Result<usize, StoreError> {
        match read_file(&mut self.storage, paths::COMPANION_CRYPTO_POL, buf).await {
            Err(StoreError::NotFound) => Ok(0),
            r => r,
        }
    }

    /// Replaces `/crypto_pol` atomically with `data`.
    ///
    /// # Errors
    ///
    /// The storage error; the old file is kept.
    #[cfg(feature = "crypto-v2")]
    pub async fn save_crypto_pol(&mut self, data: &[u8]) -> Result<(), StoreError> {
        self.storage
            .write_atomic(paths::COMPANION_CRYPTO_POL, &mut SliceSource::new(data))
            .await
    }

    /// Factory reset: erases the whole volume. Destructive; call it only on explicit user
    /// action, and reboot afterwards.
    ///
    /// # Errors
    ///
    /// The storage error.
    pub async fn factory_reset(&mut self) -> Result<(), StoreError> {
        self.storage.format().await
    }
}

// ---------------------------------------------------------------------------------------------
// KISS store
// ---------------------------------------------------------------------------------------------

/// Persistence for the KISS modem: its own identity under `kiss/`, nothing else (its prefs are
/// RAM-only).
#[derive(Debug)]
pub struct KissStore<S: Storage> {
    storage: S,
}

impl<S: Storage> KissStore<S> {
    /// Wraps `storage`.
    pub fn new(storage: S) -> Self {
        Self { storage }
    }

    /// Loads `/kiss/_main.id`.
    ///
    /// # Errors
    ///
    /// A device error. A missing or damaged file is an [`IdentityLoad`] value.
    pub async fn load_identity(&mut self) -> Result<IdentityLoad, StoreError> {
        load_identity(
            &mut self.storage,
            paths::KISS_IDENTITY,
            paths::KISS_IDENTITY_BAD,
        )
        .await
    }

    /// Saves the identity as `pub ‖ prv`, 96 bytes.
    ///
    /// # Errors
    ///
    /// The storage error; the old file is kept.
    pub async fn save_identity(&mut self, id: &LocalIdentity) -> Result<(), StoreError> {
        save_identity(&mut self.storage, paths::KISS_IDENTITY, id).await
    }
}

// ---------------------------------------------------------------------------------------------
// Server store
// ---------------------------------------------------------------------------------------------

/// Persistence for the repeater and room-server roles, under `repeater/`. `J` picks how
/// `prefs.json` is written ([`PlainJson`]: as ZephCore writes it).
pub struct ServerStore<S: Storage, J = PlainJson> {
    storage: S,
    build: BuildDefaults,
    json: PhantomData<J>,
}

impl<S: Storage + core::fmt::Debug, J> core::fmt::Debug for ServerStore<S, J> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ServerStore")
            .field("storage", &self.storage)
            .field("build", &self.build)
            .finish()
    }
}

impl<S: Storage> ServerStore<S> {
    /// Wraps `storage`; `build` carries the Kconfig-dependent defaults. `prefs.json` is written
    /// as ZephCore writes it; see [`with_json`](Self::with_json).
    pub fn new(storage: S, build: BuildDefaults) -> Self {
        Self {
            storage,
            build,
            json: PhantomData,
        }
    }
}

impl<S: Storage, J: ServerJsonOpts> ServerStore<S, J> {
    /// The same store writing `prefs.json` with the options `K` picks (a bridge build adds the
    /// `bridge` object).
    pub fn with_json<K: ServerJsonOpts>(self) -> ServerStore<S, K> {
        ServerStore {
            storage: self.storage,
            build: self.build,
            json: PhantomData,
        }
    }

    /// The underlying storage.
    pub fn storage(&mut self) -> &mut S {
        &mut self.storage
    }

    /// Gives the storage back.
    pub fn into_storage(self) -> S {
        self.storage
    }

    /// True if the volume already holds a server role's data (`hasRoleData`): `repeater/prefs.json`,
    /// `repeater/prefs` or `repeater/_main.id`. False means the volume is empty or belongs to
    /// another role or firmware. This only reports; nothing is ever formatted automatically.
    ///
    /// # Errors
    ///
    /// A device error.
    pub async fn has_role_data(&mut self) -> Result<bool, StoreError> {
        for path in [
            paths::SERVER_PREFS_JSON,
            paths::SERVER_PREFS_LEGACY,
            paths::SERVER_IDENTITY,
        ] {
            if exists(&mut self.storage, path).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Loads `/repeater/_main.id`.
    ///
    /// # Errors
    ///
    /// A device error. A missing or damaged file is an [`IdentityLoad`] value.
    pub async fn load_identity(&mut self) -> Result<IdentityLoad, StoreError> {
        load_identity(
            &mut self.storage,
            paths::SERVER_IDENTITY,
            paths::SERVER_IDENTITY_BAD,
        )
        .await
    }

    /// Saves the identity as `pub ‖ prv`, 96 bytes.
    ///
    /// # Errors
    ///
    /// The storage error; the old file is kept.
    pub async fn save_identity(&mut self, id: &LocalIdentity) -> Result<(), StoreError> {
        save_identity(&mut self.storage, paths::SERVER_IDENTITY, id).await
    }

    /// Loads prefs over `prefs`, which the caller has filled with [`NodePrefs::repeater`] or
    /// [`NodePrefs::room`] (`RepeaterDataStore::loadPrefs`). Falls back to the legacy
    /// `repeater/prefs`, then to the defaults, and then writes `prefs.json`.
    ///
    /// # Errors
    ///
    /// A device error while reading `prefs.json`. A damaged file is reported in
    /// [`PrefsLoad::fault`].
    pub async fn load_prefs(&mut self, prefs: &mut NodePrefs) -> Result<PrefsLoad, StoreError> {
        load_prefs::<_, J>(
            &mut self.storage,
            paths::SERVER_PREFS_JSON,
            paths::SERVER_PREFS_LEGACY,
            Kind::Server,
            prefs,
            &self.build,
        )
        .await
    }

    /// Whether a radio preset was set: see [`crate::tx_guard`]. Call after
    /// [`load_prefs`](Self::load_prefs) with its result; a boot that found no prefs writes the
    /// `radio_unset` marker here.
    pub async fn radio_configured(&mut self, load: &PrefsLoad) -> bool {
        resolve_radio_configured(&mut self.storage, paths::SERVER_RADIO_UNSET, load).await
    }

    /// Removes the `radio_unset` marker once a preset has been saved with the prefs.
    ///
    /// # Errors
    ///
    /// The storage error; the marker then stays (the node reads as unconfigured at the next
    /// boot, the safe side).
    pub async fn clear_radio_unset(&mut self) -> Result<(), StoreError> {
        clear_radio_unset(&mut self.storage, paths::SERVER_RADIO_UNSET).await
    }

    /// Writes `prefs.json`; a file that already holds exactly this is left alone. Returns
    /// whether the flash was written.
    ///
    /// # Errors
    ///
    /// The storage error; the old file is kept.
    pub async fn save_prefs(&mut self, prefs: &NodePrefs) -> Result<bool, StoreError> {
        save_prefs::<_, J>(
            &mut self.storage,
            paths::SERVER_PREFS_JSON,
            Kind::Server,
            prefs,
        )
        .await
    }

    /// Loads the client ACL, recomputing shared secrets with `self_id`. A missing file leaves
    /// the table empty. Returns the number of clients loaded.
    ///
    /// # Errors
    ///
    /// A device error while reading.
    pub async fn load_acl(
        &mut self,
        acl: &mut ClientAcl,
        self_id: &LocalIdentity,
    ) -> Result<usize, StoreError> {
        self.load_acl_with(acl, self_id, &mut []).await.map(|r| r.0)
    }

    /// [`load_acl`](Self::load_acl), then the marks sidecar: the clients' other marks, and the
    /// role trailer copied into `trailer`. Returns the clients loaded and the trailer length
    /// (`None`: no usable marks file, or a trailer longer than `trailer`).
    ///
    /// # Errors
    ///
    /// A device error while reading the ACL.
    pub async fn load_acl_with(
        &mut self,
        acl: &mut ClientAcl,
        self_id: &LocalIdentity,
        trailer: &mut [u8],
    ) -> Result<(usize, Option<usize>), StoreError> {
        let mut buf = Zeroizing::new([0u8; ACL_FILE_MAX]);
        let n = match read_file(&mut self.storage, paths::ACL, &mut buf[..]).await {
            Ok(n) => n,
            Err(StoreError::NotFound) => 0,
            Err(e) => return Err(e),
        };
        let loaded = acl.load(&buf[..n], self_id);
        // One buffer for the three files, one after another: it lives in the boot future, so
        // the role's static RAM holds only the largest (the ACL), not the sum.
        buf.fill(0);
        if loaded > 0 {
            // The sidecar only raises replay windows: missing, unreadable, damaged or stale
            // content is ignored and the clients start at 0 (the clock floor still applies).
            let ts = &mut buf[..ACL_TS_FILE_MAX];
            if let Ok(n) = read_file(&mut self.storage, paths::ACL_TS, ts).await {
                acl.load_timestamps(&buf[..n]);
            }
        }
        // The role trailer is kept even with no clients (it is the node's, not a client's).
        let mut got = None;
        let mk = &mut buf[..ACL_MARKS_FILE_MAX];
        if let Ok(n) = read_file(&mut self.storage, paths::ACL_MARKS, mk).await
            && let Some(t) = acl.load_marks(&buf[..n])
            && let Some(dst) = trailer.get_mut(..t.len())
        {
            dst.copy_from_slice(t);
            got = Some(t.len());
        }
        // The shared logins' marks, kept as if those entries had been evicted at the reboot.
        buf.fill(0);
        let sh = &mut buf[..ACL_SHARED_FILE_MAX];
        if let Ok(n) = read_file(&mut self.storage, paths::ACL_SHARED, sh).await {
            acl.load_shared_marks(&buf[..n]);
        }
        Ok((loaded, got))
    }

    /// Rewrites the ACL file with the entries that have permissions and pass `filter`, then the
    /// timestamp sidecar for the same entries. A file that already holds exactly the new content
    /// is left alone, so a timestamp-only flush does not rewrite the ACL.
    ///
    /// As in ZephCore (`ZephyrFS::open("w")` unlinks first) the old file is removed and the new
    /// one written in place: a power cut between the two loses the ACL, and one part-way leaves
    /// a truncated file whose complete records still load.
    ///
    /// # Errors
    ///
    /// The storage error; the old file is then gone or partly written.
    pub async fn save_acl(
        &mut self,
        acl: &ClientAcl,
        filter: impl FnMut(&ClientInfo) -> bool,
    ) -> Result<(), StoreError> {
        self.save_acl_with(acl, filter, &[]).await
    }

    /// [`save_acl`](Self::save_acl), then the marks sidecar with the role's `trailer` (its own
    /// replay state, at most [`meshcore::acl::ACL_MARKS_TRAILER_MAX`] bytes).
    ///
    /// # Errors
    ///
    /// The storage error, or [`StoreError::NoSpace`] for a trailer too long.
    pub async fn save_acl_with(
        &mut self,
        acl: &ClientAcl,
        filter: impl FnMut(&ClientInfo) -> bool,
        trailer: &[u8],
    ) -> Result<(), StoreError> {
        let mut filter = filter;
        let mut buf = Zeroizing::new([0u8; ACL_FILE_MAX]);
        // The ACL, then the three sidecars, through one buffer, one after another (see
        // `load_acl_with`); one loop, so the code that writes a file is there once.
        for path in [
            paths::ACL,
            paths::ACL_TS,
            paths::ACL_MARKS,
            paths::ACL_SHARED,
        ] {
            buf.fill(0);
            let len = match path {
                paths::ACL => acl.save(&mut buf[..], &mut filter),
                paths::ACL_TS => acl.save_timestamps(&mut buf[..ACL_TS_FILE_MAX], &mut filter),
                paths::ACL_MARKS => {
                    acl.save_marks(&mut buf[..ACL_MARKS_FILE_MAX], trailer, &mut filter)
                }
                _ => acl.save_shared_marks(&mut buf[..ACL_SHARED_FILE_MAX]),
            }
            .map_err(|_| StoreError::NoSpace)?;
            if path == paths::ACL_SHARED && len == 0 {
                // The shared logins' marks: a file only while there are some.
                match self.storage.remove(path).await {
                    Ok(()) | Err(StoreError::NotFound) => {}
                    Err(e) => return Err(e),
                }
            } else if !file_equals(&mut self.storage, path, &buf[..len]).await {
                self.replace_unlinked(path, &buf[..len]).await?;
            }
        }
        Ok(())
    }

    /// Deletes the ACL file (`ClientACL::clear` on flash). A missing file is fine.
    ///
    /// # Errors
    ///
    /// A device error.
    pub async fn remove_acl(&mut self) -> Result<(), StoreError> {
        for path in [
            paths::ACL_SHARED,
            paths::ACL_MARKS,
            paths::ACL_TS,
            paths::ACL,
        ] {
            match self.storage.remove(path).await {
                Ok(()) | Err(StoreError::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Loads `regions2` into `map`. Returns `Ok(false)` with `map` untouched when the file does
    /// not exist, as ZephCore does.
    ///
    /// # Errors
    ///
    /// [`StoreError::Corrupt`] if the file is cut short (the map keeps the complete records read
    /// before the cut), or a device error.
    pub async fn load_regions(&mut self, map: &mut RegionMap) -> Result<bool, StoreError> {
        let mut buf = [0u8; REGIONS_FILE_MAX];
        let n = match read_file(&mut self.storage, paths::REGIONS, &mut buf).await {
            Ok(n) => n,
            Err(StoreError::NotFound) => return Ok(false),
            Err(e) => return Err(e),
        };
        map.load(&buf[..n]).map_err(|_| StoreError::Corrupt)?;
        Ok(true)
    }

    /// Rewrites `regions2` from `map`, unlink-then-write as ZephCore does (see
    /// [`ServerStore::save_acl`] for the crash behaviour).
    ///
    /// # Errors
    ///
    /// The storage error; the old file is then gone or partly written.
    pub async fn save_regions(&mut self, map: &RegionMap) -> Result<(), StoreError> {
        let mut buf = [0u8; REGIONS_FILE_MAX];
        let n = map.save(&mut buf).map_err(|_| StoreError::NoSpace)?;
        self.replace_unlinked(paths::REGIONS, &buf[..n]).await
    }

    /// `fs_unlink` then create-and-write, ZephCore's `ZephyrFS::open(path, "w")`.
    async fn replace_unlinked(&mut self, path: &str, data: &[u8]) -> Result<(), StoreError> {
        match self.storage.remove(path).await {
            Ok(()) | Err(StoreError::NotFound) => {}
            Err(e) => return Err(e),
        }
        self.storage
            .write_in_place(path, &mut SliceSource::new(data))
            .await
    }

    /// Factory reset: erases the whole volume. Destructive; call it only on explicit user
    /// action, and reboot afterwards.
    ///
    /// # Errors
    ///
    /// The storage error.
    pub async fn factory_reset(&mut self) -> Result<(), StoreError> {
        self.storage.format().await
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;
    use crate::prefs::golden::{self, build, companion_text, hex, sample, server_text};
    use crate::storage::ram::{RamStorage, block_on};

    type Ram = RamStorage<12, 6144>;

    fn companion() -> CompanionStore<Ram> {
        CompanionStore::new(Ram::new(), build())
    }

    fn server() -> ServerStore<Ram> {
        ServerStore::new(Ram::new(), build())
    }

    fn id(seed: u8) -> LocalIdentity {
        LocalIdentity::from_seed(&[seed; 32])
    }

    fn contact(n: u8) -> ContactRecord {
        let mut name = [0u8; 32];
        name[..4].copy_from_slice(b"node");
        name[4] = b'0' + n;
        ContactRecord {
            pub_key: [n; 32],
            name,
            kind: 1 + n % 3,
            flags: n,
            sync_since: 0x0102_0300 + u32::from(n),
            out_path_len: if n == 2 { 0xFF } else { n },
            last_advert_timestamp: 1_700_000_000 + u32::from(n),
            out_path: [n ^ 0x5A; 64],
            lastmod: 1_700_001_000 + u32::from(n),
            gps_lat: -33_868_800 * i32::from(n),
            gps_lon: 151_209_300,
        }
    }

    fn channel(n: u8) -> ChannelRecord {
        let mut name = [0u8; 32];
        name[..3].copy_from_slice(b"ch0");
        name[2] = b'0' + n;
        ChannelRecord {
            name,
            secret: [0xA0 + n; 32],
        }
    }

    // ---- shutdown reason ----------------------------------------------------------------------

    #[test]
    fn bond_erase_marker_set_probe_clear() {
        let mut r = Ram::new();
        assert_eq!(block_on(bond_erase_pending(&mut r)), Ok(false));
        block_on(set_bond_erase_pending(&mut r)).unwrap();
        block_on(set_bond_erase_pending(&mut r)).unwrap();
        assert_eq!(block_on(bond_erase_pending(&mut r)), Ok(true));
        block_on(clear_bond_erase_pending(&mut r)).unwrap();
        assert_eq!(block_on(bond_erase_pending(&mut r)), Ok(false));
        // Clearing an absent marker is fine.
        assert_eq!(block_on(clear_bond_erase_pending(&mut r)), Ok(()));
    }

    #[test]
    fn bond_erase_marker_is_dropped_by_a_format() {
        let mut r = Ram::new();
        block_on(set_bond_erase_pending(&mut r)).unwrap();
        block_on(r.format()).unwrap();
        assert_eq!(block_on(bond_erase_pending(&mut r)), Ok(false));
    }

    #[test]
    fn shutdown_reason_round_trips_and_is_taken_once() {
        let mut r = Ram::new();
        block_on(save_shutdown_reason(&mut r, SHUTDOWN_USER)).unwrap();
        assert_eq!(block_on(r.len(SHUTDOWN_REASON)), Ok(1));
        assert_eq!(block_on(take_shutdown_reason(&mut r)), Ok(0x55));
        // Taken: the marker is gone, so the next boot reports none.
        assert_eq!(block_on(r.len(SHUTDOWN_REASON)), Err(StoreError::NotFound));
        assert_eq!(block_on(take_shutdown_reason(&mut r)), Ok(SHUTDOWN_NONE));
    }

    #[test]
    fn shutdown_reason_save_replaces_the_marker() {
        let mut r = Ram::new();
        block_on(save_shutdown_reason(&mut r, SHUTDOWN_USER)).unwrap();
        block_on(save_shutdown_reason(&mut r, SHUTDOWN_LOW_VOLTAGE)).unwrap();
        assert_eq!(block_on(take_shutdown_reason(&mut r)), Ok(0x4C));
    }

    #[test]
    fn shutdown_reason_legacy_one_is_low_voltage() {
        let mut r = Ram::new();
        block_on(save_shutdown_reason(&mut r, 1)).unwrap();
        assert_eq!(block_on(take_shutdown_reason(&mut r)), Ok(0x4C));
        assert_eq!(block_on(take_shutdown_reason(&mut r)), Ok(0));
    }

    #[test]
    fn shutdown_reason_absent_is_none_and_creates_nothing() {
        let mut r = Ram::new();
        assert_eq!(block_on(take_shutdown_reason(&mut r)), Ok(0));
        assert_eq!(block_on(r.len(SHUTDOWN_REASON)), Err(StoreError::NotFound));
    }

    #[test]
    fn shutdown_reason_empty_or_unknown_marker() {
        let mut r = Ram::new();
        block_on(r.write_atomic(SHUTDOWN_REASON, &mut SliceSource::new(&[]))).unwrap();
        assert_eq!(block_on(take_shutdown_reason(&mut r)), Ok(SHUTDOWN_NONE));
        assert_eq!(block_on(r.len(SHUTDOWN_REASON)), Err(StoreError::NotFound));
        // An unknown byte is passed through and reads as "Unknown"; only the first byte counts.
        block_on(r.write_atomic(SHUTDOWN_REASON, &mut SliceSource::new(&[0x7E, 0x55]))).unwrap();
        let code = block_on(take_shutdown_reason(&mut r)).unwrap();
        assert_eq!((code, shutdown_reason_str(code)), (0x7E, "Unknown"));
    }

    #[test]
    fn shutdown_reason_errors_are_reported_and_the_marker_is_dropped() {
        let mut r = Ram::new();
        block_on(save_shutdown_reason(&mut r, SHUTDOWN_USER)).unwrap();
        r.fail_reads = true;
        assert_eq!(block_on(take_shutdown_reason(&mut r)), Err(StoreError::Io));
        r.fail_reads = false;
        // Removed anyway: not reported twice.
        assert_eq!(block_on(take_shutdown_reason(&mut r)), Ok(SHUTDOWN_NONE));
        // A failed save keeps the old state and says why.
        r.fail_writes = 1;
        assert_eq!(
            block_on(save_shutdown_reason(&mut r, SHUTDOWN_USER)),
            Err(StoreError::Io)
        );
    }

    #[test]
    fn shutdown_reason_strings_are_upstreams() {
        assert_eq!(shutdown_reason_str(SHUTDOWN_NONE), "None");
        assert_eq!(shutdown_reason_str(SHUTDOWN_LOW_VOLTAGE), "Low Voltage");
        assert_eq!(shutdown_reason_str(SHUTDOWN_USER), "User Request");
        assert_eq!(shutdown_reason_str(2), "Unknown");
    }

    // ---- records ----------------------------------------------------------------------------

    #[test]
    fn contact_record_layout_is_152_bytes() {
        let c = contact(3);
        let b = c.to_bytes();
        assert_eq!(b.len(), 152);
        assert_eq!(&b[..32], &[3u8; 32]);
        assert_eq!(&b[32..36], b"node");
        assert_eq!((b[64], b[65], b[66]), (c.kind, c.flags, 0)); // type, flags, unused
        assert_eq!(&b[67..71], &c.sync_since.to_le_bytes());
        assert_eq!(b[71], c.out_path_len);
        assert_eq!(&b[72..76], &c.last_advert_timestamp.to_le_bytes());
        assert_eq!(&b[76..140], &[3u8 ^ 0x5A; 64]);
        assert_eq!(&b[140..144], &c.lastmod.to_le_bytes());
        assert_eq!(&b[144..148], &c.gps_lat.to_le_bytes());
        assert_eq!(&b[148..152], &c.gps_lon.to_le_bytes());
        assert_eq!(ContactRecord::from_bytes(&b), c);
    }

    #[test]
    fn channel_record_layout_is_68_bytes() {
        let c = channel(1);
        let b = c.to_bytes();
        assert_eq!(&b[..4], &[0; 4]);
        assert_eq!(&b[4..36], &c.name);
        assert_eq!(&b[36..], &[0xA1; 32]);
        let mut with_junk = b;
        with_junk[..4].fill(0xEE);
        assert_eq!(ChannelRecord::from_bytes(&with_junk), c);
        assert!(!std::format!("{c:?}").contains("161"));
    }

    // ---- identity ---------------------------------------------------------------------------

    #[test]
    fn identity_saved_as_pub_then_prv() {
        let mut s = companion();
        let a = id(7);
        block_on(s.save_identity(&a)).unwrap();
        let file = s.storage().get(paths::COMPANION_IDENTITY).unwrap();
        assert_eq!(file.len(), 96);
        assert_eq!(&file[..32], &a.identity().pub_key);
        assert_eq!(file, &a.to_storage()[..]);
        match block_on(s.load_identity()).unwrap() {
            IdentityLoad::Loaded(b) => assert_eq!(b.identity(), a.identity()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn identity_loads_every_layout_either_firmware_wrote() {
        let a = id(9);
        let canonical = a.to_storage();
        let legacy = a.export(); // prv || pub: ZephCore companion <= 1.17
        for (bytes, what) in [
            (&canonical[..], "pub||prv"),
            (&legacy[..], "prv||pub"),
            (&legacy[..64], "prv only"),
        ] {
            let mut s = server();
            s.storage().put(paths::SERVER_IDENTITY, bytes).unwrap();
            match block_on(s.load_identity()).unwrap() {
                IdentityLoad::Loaded(b) => assert_eq!(b.identity(), a.identity(), "{what}"),
                other => panic!("{what}: {other:?}"),
            }
            // Loading never rewrites the file.
            assert_eq!(s.storage().get(paths::SERVER_IDENTITY), Some(bytes));
        }
    }

    #[test]
    fn missing_identity_is_reported_not_created() {
        let mut s = companion();
        assert!(matches!(
            block_on(s.load_identity()).unwrap(),
            IdentityLoad::Missing
        ));
        assert_eq!(s.storage().file_count(), 0);
    }

    #[test]
    fn mismatched_pub_is_repaired_in_ram_only() {
        let a = id(7);
        let mut bytes = a.to_storage().to_vec();
        bytes[0] ^= 0x55; // stored pub no longer matches its private key
        let mut s = companion();
        s.storage().put(paths::COMPANION_IDENTITY, &bytes).unwrap();
        match block_on(s.load_identity()).unwrap() {
            IdentityLoad::Recovered(b) => assert_eq!(b.identity(), a.identity()),
            other => panic!("{other:?}"),
        }
        assert_eq!(s.storage().get(paths::COMPANION_IDENTITY), Some(&bytes[..]));
        assert_eq!(s.storage().get(paths::COMPANION_IDENTITY_BAD), None);
    }

    #[test]
    fn incoherent_identity_is_parked_and_never_overwritten_by_load() {
        for len in [0usize, 31, 63, 65, 95, 97, 128] {
            let junk: Vec<u8> = (0..len)
                .map(|i| (i as u8).wrapping_mul(37).wrapping_add(11))
                .collect();
            let mut s = companion();
            s.storage().put(paths::COMPANION_IDENTITY, &junk).unwrap();
            match block_on(s.load_identity()).unwrap() {
                IdentityLoad::Incoherent { parked } => assert!(parked, "len {len}"),
                other => panic!("len {len}: {other:?}"),
            }
            assert_eq!(s.storage().get(paths::COMPANION_IDENTITY), Some(&junk[..]));
            assert_eq!(
                s.storage().get(paths::COMPANION_IDENTITY_BAD),
                Some(&junk[..])
            );
        }
    }

    #[test]
    fn identity_read_error_is_not_mistaken_for_corruption() {
        let mut s = companion();
        block_on(s.save_identity(&id(7))).unwrap();
        s.storage().fail_reads = true;
        assert_eq!(block_on(s.load_identity()).unwrap_err(), StoreError::Io);
        assert_eq!(s.storage().get(paths::COMPANION_IDENTITY_BAD), None);
        s.storage().fail_reads = false;
        s.storage().fail_writes = 1;
        assert_eq!(
            block_on(s.save_identity(&id(8))).unwrap_err(),
            StoreError::Io
        );
        assert!(matches!(
            block_on(s.load_identity()).unwrap(),
            IdentityLoad::Loaded(_)
        ));
    }

    // ---- prefs ------------------------------------------------------------------------------

    #[test]
    fn first_boot_persists_the_defaults() {
        let mut s = companion();
        let mut p = NodePrefs::companion(&build());
        let r = block_on(s.load_prefs(&mut p)).unwrap();
        assert_eq!(
            r,
            PrefsLoad {
                source: PrefsSource::Defaults,
                fault: None,
                persisted: true
            }
        );
        assert_eq!(p, NodePrefs::companion(&build()));
        assert_eq!(
            s.storage().get(paths::COMPANION_PREFS_JSON),
            Some(golden::COMPANION_DEFAULT.as_bytes())
        );
    }

    #[test]
    fn saved_prefs_load_back_and_unchanged_saves_skip_the_flash() {
        let mut s = companion();
        let p = sample();
        assert_eq!(block_on(s.save_prefs(&p)), Ok(true));
        assert_eq!(
            s.storage().get(paths::COMPANION_PREFS_JSON),
            Some(golden::COMPANION_SAMPLE.as_bytes())
        );
        let writes = s.storage().writes;
        assert_eq!(block_on(s.save_prefs(&p)), Ok(false));
        assert_eq!(s.storage().writes, writes);

        let mut q = NodePrefs::companion(&build());
        let r = block_on(s.load_prefs(&mut q)).unwrap();
        assert_eq!((r.source, r.fault), (PrefsSource::Json, None));
        assert_eq!(s.storage().writes, writes); // a good file is not rewritten on load
        assert_eq!(companion_text(&q), golden::COMPANION_SAMPLE);

        let mut p2 = p.clone();
        p2.ble_pin = 654_321;
        assert_eq!(block_on(s.save_prefs(&p2)), Ok(true));
    }

    #[test]
    fn server_prefs_use_the_repeater_path() {
        let mut s = server();
        let mut p = NodePrefs::repeater(&build());
        block_on(s.load_prefs(&mut p)).unwrap();
        assert_eq!(
            s.storage().get(paths::SERVER_PREFS_JSON),
            Some(golden::REPEATER_DEFAULT.as_bytes())
        );
        let mut room = NodePrefs::room(&build());
        let mut s = server();
        block_on(s.load_prefs(&mut room)).unwrap();
        assert_eq!(
            s.storage().get(paths::SERVER_PREFS_JSON),
            Some(golden::ROOM_DEFAULT.as_bytes())
        );
    }

    #[test]
    fn corrupt_prefs_json_gives_defaults_and_a_fault_then_is_replaced() {
        for (bytes, fault) in [
            (
                &b"{name:\"x\""[..],
                PrefsFault::Parse(ConfigError::Unbalanced),
            ),
            (b"", PrefsFault::Empty),
        ] {
            let mut s = companion();
            s.storage().put(paths::COMPANION_PREFS_JSON, bytes).unwrap();
            let mut p = NodePrefs::companion(&build());
            let r = block_on(s.load_prefs(&mut p)).unwrap();
            assert_eq!(r.source, PrefsSource::Defaults);
            assert!(r.persisted);
            match (r.fault, fault) {
                (Some(PrefsFault::Parse(_)), PrefsFault::Parse(_)) => {}
                (got, want) => assert_eq!(got, Some(want)),
            }
            assert_eq!(p, NodePrefs::companion(&build()));
            // ZephCore persists the defaults over the damaged file.
            assert_eq!(
                s.storage().get(paths::COMPANION_PREFS_JSON),
                Some(golden::COMPANION_DEFAULT.as_bytes())
            );
        }
    }

    #[test]
    fn oversized_prefs_json_is_a_fault_not_a_panic() {
        let big = [b' '; 4000];
        let mut s = CompanionStore::new(RamStorage::<4, 4096>::new(), build());
        s.storage().put(paths::COMPANION_PREFS_JSON, &big).unwrap();
        let mut p = NodePrefs::companion(&build());
        let r = block_on(s.load_prefs(&mut p)).unwrap();
        assert_eq!(r.fault, Some(PrefsFault::TooLarge));
    }

    #[test]
    fn prefs_read_error_is_an_error_and_keeps_the_file() {
        let mut s = companion();
        block_on(s.save_prefs(&sample())).unwrap();
        s.storage().fail_reads = true;
        let mut p = NodePrefs::companion(&build());
        assert_eq!(block_on(s.load_prefs(&mut p)).unwrap_err(), StoreError::Io);
        assert_eq!(
            s.storage().get(paths::COMPANION_PREFS_JSON),
            Some(golden::COMPANION_SAMPLE.as_bytes())
        );
    }

    #[test]
    fn failed_persist_on_load_is_reported() {
        let mut s = companion();
        s.storage().fail_writes = 1;
        let mut p = NodePrefs::companion(&build());
        let r = block_on(s.load_prefs(&mut p)).unwrap();
        assert!(!r.persisted);
        assert_eq!(r.source, PrefsSource::Defaults);
        assert_eq!(s.storage().get(paths::COMPANION_PREFS_JSON), None);
    }

    #[test]
    fn legacy_companion_prefs_migrate_and_the_old_file_stays() {
        let bin = hex(golden::COMPANION_LEGACY_BIN);
        let mut s = companion();
        s.storage()
            .put(paths::COMPANION_PREFS_LEGACY, &bin)
            .unwrap();
        let mut p = NodePrefs::companion(&build());
        let r = block_on(s.load_prefs(&mut p)).unwrap();
        assert_eq!((r.source, r.fault), (PrefsSource::MigratedLegacy, None));
        assert_eq!(
            s.storage().get(paths::COMPANION_PREFS_JSON),
            Some(golden::COMPANION_LEGACY_JSON.as_bytes())
        );
        assert_eq!(
            s.storage().get(paths::COMPANION_PREFS_LEGACY),
            Some(&bin[..])
        );

        // A prefs.json that does not parse next to a good legacy file is recovered from it.
        let mut s = companion();
        s.storage()
            .put(paths::COMPANION_PREFS_LEGACY, &bin)
            .unwrap();
        s.storage()
            .put(paths::COMPANION_PREFS_JSON, b"{oops")
            .unwrap();
        let mut p = NodePrefs::companion(&build());
        let r = block_on(s.load_prefs(&mut p)).unwrap();
        assert_eq!(r.source, PrefsSource::RecoveredLegacy);
        assert!(r.fault.is_some());
        assert_eq!(companion_text(&p), golden::COMPANION_LEGACY_JSON);
    }

    #[test]
    fn unusable_legacy_companion_prefs_fall_back_to_defaults_with_a_fault() {
        let mut bin = hex(golden::COMPANION_LEGACY_BIN);
        bin[56..60].fill(0);
        for (data, fault) in [
            (bin.clone(), PrefsFault::LegacyRadio),
            (bin[..50].to_vec(), PrefsFault::LegacyTooShort),
        ] {
            let mut s = companion();
            s.storage()
                .put(paths::COMPANION_PREFS_LEGACY, &data)
                .unwrap();
            let mut p = NodePrefs::companion(&build());
            let r = block_on(s.load_prefs(&mut p)).unwrap();
            assert_eq!((r.source, r.fault), (PrefsSource::Defaults, Some(fault)));
            assert_eq!(p, NodePrefs::companion(&build()));
            assert_eq!(
                s.storage().get(paths::COMPANION_PREFS_LEGACY),
                Some(&data[..])
            );
        }
    }

    #[test]
    fn legacy_server_prefs_migrate() {
        let bin = hex(golden::SERVER_LEGACY_BIN);
        for (len, want) in [
            (311, golden::SERVER_LEGACY_JSON_311),
            (200, golden::SERVER_LEGACY_JSON_200),
            (60, golden::SERVER_LEGACY_JSON_60),
        ] {
            let mut s = server();
            s.storage()
                .put(paths::SERVER_PREFS_LEGACY, &bin[..len])
                .unwrap();
            let mut p = NodePrefs::repeater(&build());
            let r = block_on(s.load_prefs(&mut p)).unwrap();
            assert_eq!(
                (r.source, r.fault),
                (PrefsSource::MigratedLegacy, None),
                "{len}"
            );
            assert_eq!(
                s.storage().get(paths::SERVER_PREFS_JSON),
                Some(want.as_bytes()),
                "{len}"
            );
            assert_eq!(
                s.storage().get(paths::SERVER_PREFS_LEGACY),
                Some(&bin[..len])
            );
        }
    }

    #[test]
    fn has_role_data_looks_only_at_server_files() {
        let mut s = server();
        assert_eq!(block_on(s.has_role_data()), Ok(false));
        s.storage().put(paths::COMPANION_PREFS_JSON, b"{}").unwrap();
        assert_eq!(block_on(s.has_role_data()), Ok(false));
        for path in [
            paths::SERVER_PREFS_JSON,
            paths::SERVER_PREFS_LEGACY,
            paths::SERVER_IDENTITY,
        ] {
            let mut s = server();
            s.storage().put(path, b"x").unwrap();
            assert_eq!(block_on(s.has_role_data()), Ok(true), "{path}");
        }
    }

    // ---- contacts and channels --------------------------------------------------------------

    #[test]
    fn contacts_roundtrip_and_skip_transient_ones() {
        let mut s = companion();
        let mut list: Vec<ContactRecord> = (1..=5).map(contact).collect();
        list[1].kind = ADV_TYPE_NONE; // a non-contact request: never persisted
        let n = block_on(s.save_contacts(&mut ContactsLayout::default(), |i| {
            list.get(i as usize).cloned()
        }))
        .unwrap();
        assert_eq!(n, 4);
        assert_eq!(s.storage().get(paths::CONTACTS).unwrap().len(), 4 * 152);

        let mut got = Vec::new();
        let r = block_on(s.load_contacts(&mut ContactsLayout::default(), |c| {
            got.push(c);
            true
        }))
        .unwrap();
        assert_eq!(
            r,
            ListLoad {
                count: 4,
                truncated: false
            }
        );
        let want: Vec<_> = [0, 2, 3, 4].iter().map(|&i| list[i].clone()).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn contacts_edge_cases() {
        let mut s = companion();
        // Missing file: empty list.
        assert_eq!(
            block_on(s.load_contacts(&mut ContactsLayout::default(), |_| true)).unwrap(),
            ListLoad::default()
        );
        // Saving nothing writes an empty file.
        assert_eq!(
            block_on(s.save_contacts(&mut ContactsLayout::default(), |_| None)),
            Ok(0)
        );
        assert_eq!(s.storage().get(paths::CONTACTS), Some(&[][..]));
        // Truncated tail is ignored and reported.
        let mut file: Vec<u8> = Vec::new();
        file.extend_from_slice(&contact(1).to_bytes());
        file.extend_from_slice(&contact(2).to_bytes()[..100]);
        s.storage().put(paths::CONTACTS, &file).unwrap();
        let mut count = 0;
        let r = block_on(s.load_contacts(&mut ContactsLayout::default(), |_| {
            count += 1;
            true
        }))
        .unwrap();
        assert_eq!(
            (count, r),
            (
                1,
                ListLoad {
                    count: 1,
                    truncated: true
                }
            )
        );
        // The callback can refuse records (table full): every record is still offered, and
        // only the taken ones count.
        file.clear();
        for n in 1..=3 {
            file.extend_from_slice(&contact(n).to_bytes());
        }
        s.storage().put(paths::CONTACTS, &file).unwrap();
        let mut seen = 0;
        let r = block_on(s.load_contacts(&mut ContactsLayout::default(), |_| {
            seen += 1;
            seen < 2
        }))
        .unwrap();
        assert_eq!((seen, r.count), (3, 1));
        // A failed write keeps the old file.
        s.storage().fail_writes = 1;
        assert_eq!(
            block_on(s.save_contacts(&mut ContactsLayout::default(), |i| {
                (i < 1).then(|| contact(9))
            })),
            Err(StoreError::Io)
        );
        assert_eq!(s.storage().get(paths::CONTACTS), Some(&file[..]));
        // In place: a volume that cannot hold the file reports NoSpace, and the file is left
        // partly overwritten (new prefix, old tail), never unlinked.
        assert_eq!(
            block_on(s.save_contacts(&mut ContactsLayout::default(), |i| {
                (i < 100).then(|| contact(4))
            })),
            Err(StoreError::NoSpace)
        );
        assert_eq!(s.storage().get(paths::CONTACTS).unwrap().len(), 6144);
    }

    #[test]
    fn contacts_are_written_in_place_and_truncated() {
        let mut s = companion();
        block_on(s.save_contacts(&mut ContactsLayout::default(), |i| {
            (i < 5).then(|| contact(1))
        }))
        .unwrap();
        assert_eq!(s.storage().get(paths::CONTACTS).unwrap().len(), 5 * 152);
        // A shorter list truncates the file.
        block_on(s.save_contacts(&mut ContactsLayout::default(), |i| {
            (i < 2).then(|| contact(2))
        }))
        .unwrap();
        let file = s.storage().get(paths::CONTACTS).unwrap();
        assert_eq!(file.len(), 2 * 152);
        assert_eq!(&file[..152], &contact(2).to_bytes()[..]);
        // A fault after 200 bytes: new prefix over the old tail, file length unchanged.
        s.storage().fail_in_place_after = Some(200);
        assert_eq!(
            block_on(s.save_contacts(&mut ContactsLayout::default(), |i| {
                (i < 5).then(|| contact(3))
            })),
            Err(StoreError::Io)
        );
        let file = s.storage().get(paths::CONTACTS).unwrap();
        assert_eq!(file.len(), 2 * 152);
        assert_eq!(&file[..152], &contact(3).to_bytes()[..]);
        assert_eq!(&file[152..200], &contact(3).to_bytes()[..48]);
        assert_eq!(&file[200..304], &contact(2).to_bytes()[48..]);
    }

    #[test]
    fn contacts_are_replaced_atomically_where_the_volume_prefers_it() {
        let mut s = companion();
        s.storage().put(paths::CONTACTS, &[9; 5 * 152]).unwrap();
        s.storage().atomic_preferred = Some(paths::CONTACTS);
        // A fault in the middle of an atomic replace leaves the old file whole.
        s.storage().fail_writes = 1;
        assert_eq!(
            block_on(s.save_contacts(&mut ContactsLayout::default(), |i| {
                (i < 2).then(|| contact(1))
            })),
            Err(StoreError::Io)
        );
        assert_eq!(s.storage().get(paths::CONTACTS), Some(&[9; 5 * 152][..]));
        // A good one replaces it (and not through the in-place path).
        let before = s.storage().writes;
        block_on(s.save_contacts(&mut ContactsLayout::default(), |i| {
            (i < 2).then(|| contact(2))
        }))
        .unwrap();
        assert_eq!(
            s.storage().get(paths::CONTACTS).map(<[u8]>::len),
            Some(2 * 152)
        );
        assert_eq!(s.storage().writes, before + 1);
        // The in-place fault injection does not apply to it.
        s.storage().fail_in_place_after = Some(10);
        block_on(s.save_contacts(&mut ContactsLayout::default(), |i| {
            (i < 2).then(|| contact(3))
        }))
        .unwrap();
        assert_eq!(
            &s.storage().get(paths::CONTACTS).unwrap()[..152],
            &contact(3).to_bytes()[..]
        );
        // Elsewhere the default stays in place.
        s.storage().atomic_preferred = None;
        s.storage().fail_in_place_after = Some(10);
        assert_eq!(
            block_on(s.save_contacts(&mut ContactsLayout::default(), |i| {
                (i < 2).then(|| contact(4))
            })),
            Err(StoreError::Io)
        );
    }

    // ---- contacts in one file (builds without `contacts-split`) -------------------------------

    #[test]
    fn head_only_save_writes_one_file_in_place_or_atomically() {
        let mut s = companion();
        s.storage().put(paths::CONTACTS, &[9; 3 * 152]).unwrap();
        s.storage().put(&contacts_chunk_path(1), &[8; 152]).unwrap();
        // In place where the volume cannot hold two copies (the in-place fault applies).
        s.storage().fail_in_place_after = Some(10);
        assert_eq!(
            block_on(s.save_contacts_head(|i| (i < 4).then(|| contact(1)))),
            Err(StoreError::Io)
        );
        let five = |i: u32| {
            (i < 5).then(|| {
                let mut c = contact(u8::try_from(i).unwrap() + 1);
                if i == 2 {
                    c.kind = ADV_TYPE_NONE; // transient: not saved
                }
                c
            })
        };
        assert_eq!(block_on(s.save_contacts_head(five)), Ok(4));
        let head = s.storage().get(paths::CONTACTS).unwrap().to_vec();
        assert_eq!(head.len(), 4 * 152);
        assert_eq!(&head[2 * 152..3 * 152], &contact(4).to_bytes()[..]);
        // Overflow files are never touched.
        assert_eq!(
            s.storage().get(&contacts_chunk_path(1)),
            Some(&[8; 152][..])
        );
        // Atomically where it prefers that: a failed replace keeps the old file whole.
        s.storage().atomic_preferred = Some(paths::CONTACTS);
        s.storage().fail_writes = 1;
        assert_eq!(
            block_on(s.save_contacts_head(|i| (i < 1).then(|| contact(7)))),
            Err(StoreError::Io)
        );
        assert_eq!(s.storage().get(paths::CONTACTS), Some(&head[..]));
        s.storage().fail_in_place_after = Some(0);
        assert_eq!(block_on(s.save_contacts_head(|_| None)), Ok(0));
        assert_eq!(s.storage().get(paths::CONTACTS), Some(&[][..]));
    }

    #[test]
    fn head_only_load_streams_contacts3_alone() {
        let mut s = companion();
        // No file: an empty list.
        assert_eq!(
            block_on(s.load_contacts_head(|_| true)),
            Ok(ListLoad::default())
        );
        let mut file: Vec<u8> = (1..=3).flat_map(|n| contact(n).to_bytes()).collect();
        file.extend_from_slice(&[0; 10]); // a partial trailing record
        s.storage().put(paths::CONTACTS, &file).unwrap();
        s.storage()
            .put(&contacts_chunk_path(1), &contact(9).to_bytes())
            .unwrap();
        let mut keys = Vec::new();
        let out = block_on(s.load_contacts_head(|c| {
            keys.push(c.pub_key[0]);
            true
        }))
        .unwrap();
        assert_eq!((out.count, out.truncated), (3, true));
        assert_eq!(keys, [1, 2, 3]);
        // A refused contact stops the load.
        let out = block_on(s.load_contacts_head(|c| c.pub_key[0] < 2)).unwrap();
        assert_eq!((out.count, out.truncated), (1, false));
        // A device error is passed on.
        s.storage().fail_reads = true;
        assert_eq!(
            block_on(s.load_contacts_head(|_| true)),
            Err(StoreError::Io)
        );
    }

    #[test]
    fn one_file_room_counts_a_second_copy_of_the_whole_file() {
        assert_eq!(max_saveable_contacts_one_file(0, 4096), 0);
        assert_eq!(max_saveable_contacts_one_file(1, 4096), 0);
        // One data block beside the spare: 4072 bytes, 26 records.
        assert_eq!(max_saveable_contacts_one_file(2, 4096), 26);
        // 15 free blocks: 14 data blocks, 375 records (a 350-contact file fits).
        assert_eq!(max_saveable_contacts_one_file(15, 4096), 375);
        // Blocks no bigger than the pointer allowance hold nothing; huge counts do not overflow.
        assert_eq!(max_saveable_contacts_one_file(100, 24), 0);
        assert!(max_saveable_contacts_one_file(u32::MAX, u32::MAX) > 0);
    }

    #[test]
    fn acl_and_regions_are_unlinked_then_written() {
        let mut s = server();
        let mut acl = ClientAcl::new();
        acl.put_client(id(2).identity(), 3).unwrap().permissions = 3;
        block_on(s.save_acl(&acl, |_| true)).unwrap();
        let mut map = RegionMap::new();
        map.put_region(b"eu", 0, 0).unwrap();
        block_on(s.save_regions(&map)).unwrap();
        // A failed write has already removed the old file: ZephCore's behaviour.
        acl.get_by_idx_mut(0).unwrap().out_path_len = 2; // an identical file is not rewritten
        s.storage().fail_writes = 1;
        assert_eq!(block_on(s.save_acl(&acl, |_| true)), Err(StoreError::Io));
        assert_eq!(s.storage().get(paths::ACL), None);
        s.storage().fail_writes = 1;
        assert_eq!(block_on(s.save_regions(&map)), Err(StoreError::Io));
        assert_eq!(s.storage().get(paths::REGIONS), None);
        block_on(s.save_acl(&acl, |_| true)).unwrap();
        assert_eq!(s.storage().get(paths::ACL).unwrap().len(), ACL_RECORD_SIZE);
    }

    #[test]
    fn channels_roundtrip_in_68_byte_records() {
        let mut s = companion();
        let n = block_on(s.save_channels(|i| (i < 3).then(|| channel(i)))).unwrap();
        assert_eq!(n, 3);
        let file = s.storage().get(paths::CHANNELS).unwrap();
        assert_eq!(file.len(), 3 * 68);
        assert_eq!(&file[..4], &[0; 4]);
        assert_eq!(&file[68 + 4..68 + 8], b"ch1\0"[..].get(..4).unwrap());

        let mut got = Vec::new();
        let r = block_on(s.load_channels(|i, c| {
            got.push((i, c));
            true
        }))
        .unwrap();
        assert_eq!(
            r,
            ListLoad {
                count: 3,
                truncated: false
            }
        );
        assert_eq!(got, (0..3).map(|i| (i, channel(i))).collect::<Vec<_>>());
    }

    #[test]
    fn channels_edge_cases() {
        let mut s = companion();
        assert_eq!(
            block_on(s.load_channels(|_, _| true)).unwrap(),
            ListLoad::default()
        );
        let mut file: Vec<u8> = channel(0).to_bytes().to_vec();
        file.extend_from_slice(&channel(1).to_bytes()[..67]);
        s.storage().put(paths::CHANNELS, &file).unwrap();
        let r = block_on(s.load_channels(|_, _| true)).unwrap();
        assert_eq!(
            r,
            ListLoad {
                count: 1,
                truncated: true
            }
        );
        // Stops after the callback says so.
        let mut full: Vec<u8> = Vec::new();
        for i in 0..3 {
            full.extend_from_slice(&channel(i).to_bytes()[..]);
        }
        s.storage().put(paths::CHANNELS, &full).unwrap();
        let r = block_on(s.load_channels(|i, _| i < 1)).unwrap();
        assert_eq!(r.count, 2);
        // Hard limit of 256 channels (`uint8_t channel_idx`).
        let mut big = CompanionStore::new(RamStorage::<2, 20000>::new(), build());
        let n = block_on(big.save_channels(|_| Some(channel(1)))).unwrap();
        assert_eq!(n, 256);
    }

    // ---- ACL and regions --------------------------------------------------------------------

    #[test]
    fn acl_roundtrip_in_136_byte_records() {
        let me = id(1);
        let mut s = server();
        let mut acl = ClientAcl::new();
        for seed in [2u8, 3, 4] {
            let c = acl.put_client(id(seed).identity(), 0).unwrap();
            c.permissions = 2;
            c.out_path_len = seed;
        }
        acl.get_by_idx_mut(1).unwrap().permissions = 0; // deleted entry: not saved
        block_on(s.save_acl(&acl, |_| true)).unwrap();
        assert_eq!(
            s.storage().get(paths::ACL).unwrap().len(),
            2 * ACL_RECORD_SIZE
        );

        let mut back = ClientAcl::new();
        assert_eq!(block_on(s.load_acl(&mut back, &me)), Ok(2));
        assert_eq!(back.get_by_idx(0).unwrap().id, *id(2).identity());
        assert_eq!(back.get_by_idx(1).unwrap().id, *id(4).identity());
        assert_eq!(back.get_by_idx(1).unwrap().out_path_len, 4);

        // The filter hides entries from the file.
        block_on(s.save_acl(&acl, |c| c.id != *id(2).identity())).unwrap();
        assert_eq!(s.storage().get(paths::ACL).unwrap().len(), ACL_RECORD_SIZE);
    }

    #[test]
    fn acl_timestamp_sidecar_roundtrip_and_flash_wear() {
        let me = id(1);
        let mut s = server();
        let mut acl = ClientAcl::new();
        let c = acl.put_client(id(2).identity(), 3).unwrap();
        c.permissions = 3;
        c.last_timestamp = 1234;
        block_on(s.save_acl(&acl, |_| true)).unwrap();
        // The ACL file keeps ZephCore's records; the timestamps are in the sidecar.
        assert_eq!(s.storage().get(paths::ACL).unwrap().len(), ACL_RECORD_SIZE);
        assert!(s.storage().get(paths::ACL_TS).is_some());
        let mut back = ClientAcl::new();
        assert_eq!(block_on(s.load_acl(&mut back, &me)), Ok(1));
        assert_eq!(back.get_by_idx(0).unwrap().last_timestamp, 1234);
        // Saving the same content again writes nothing (a write would fail here).
        s.storage().fail_writes = 1;
        block_on(s.save_acl(&acl, |_| true)).unwrap();
        s.storage().fail_writes = 0;
        // A timestamp-only change rewrites the sidecar alone.
        acl.get_by_idx_mut(0).unwrap().last_timestamp = 2000;
        let acl_file = s.storage().get(paths::ACL).unwrap().to_vec();
        s.storage().fail_writes = 0;
        block_on(s.save_acl(&acl, |_| true)).unwrap();
        assert_eq!(s.storage().get(paths::ACL).unwrap(), &acl_file[..]);
        assert_eq!(block_on(s.load_acl(&mut back, &me)), Ok(1));
        assert_eq!(back.get_by_idx(0).unwrap().last_timestamp, 2000);
        // A damaged, truncated or unreadable-as-sidecar file is ignored; the ACL still loads.
        for junk in [&b"EMT1"[..], &b"xx"[..], &[0u8; 200][..]] {
            s.storage().put(paths::ACL_TS, junk).unwrap();
            let mut b = ClientAcl::new();
            assert_eq!(block_on(s.load_acl(&mut b, &me)), Ok(1));
            assert_eq!(b.get_by_idx(0).unwrap().last_timestamp, 0);
        }
        // A sidecar entry for a client that is gone is ignored.
        block_on(s.save_acl(&acl, |_| true)).unwrap();
        let mut other = ClientAcl::new();
        other.put_client(id(3).identity(), 3).unwrap().permissions = 3;
        block_on(s.save_acl(&other, |_| true)).unwrap();
        let sidecar = s.storage().get(paths::ACL_TS).unwrap().to_vec();
        assert_eq!(
            sidecar.len(),
            8,
            "no timestamps to keep: header and checksum"
        );
        // Removing the ACL removes the sidecars with it.
        block_on(s.remove_acl()).unwrap();
        assert_eq!(s.storage().get(paths::ACL_TS), None);
        assert_eq!(s.storage().get(paths::ACL_MARKS), None);
    }

    #[test]
    fn acl_marks_sidecar_carries_the_other_marks_and_the_role_trailer() {
        let me = id(1);
        let mut s = server();
        let mut acl = ClientAcl::new();
        let c = acl.put_client(id(2).identity(), 3).unwrap();
        c.permissions = 3;
        c.last_timestamp = 100;
        c.last_req_timestamp = 200;
        c.last_blank_timestamp = 150;
        c.note_reply(120, 300, true);
        c.note_reply(90, 301, false); // older than the client's last timestamp: dropped on load
        block_on(s.save_acl_with(&acl, |_| true, b"echo")).unwrap();
        // The timestamp sidecar keeps its older format; the marks file is the second one.
        assert_eq!(&s.storage().get(paths::ACL_TS).unwrap()[..4], b"EMT1");
        assert_eq!(&s.storage().get(paths::ACL_MARKS).unwrap()[..4], b"EMM2");
        let mut back = ClientAcl::new();
        let mut t = [0u8; 16];
        assert_eq!(
            block_on(s.load_acl_with(&mut back, &me, &mut t)),
            Ok((1, Some(4)))
        );
        assert_eq!(&t[..4], b"echo");
        let b = back.get_by_idx(0).unwrap();
        assert_eq!(
            (
                b.last_timestamp,
                b.last_req_timestamp,
                b.last_blank_timestamp
            ),
            (100, 200, 150)
        );
        assert!(b.is_reply(120, 300) && !b.is_reply(90, 301));
        assert!(b.replies[0].is_command(), "the command flag is saved");
        // No marks file: the request mark starts at the timestamp sidecar's mark.
        block_on(crate::storage::Storage::remove(
            s.storage(),
            paths::ACL_MARKS,
        ))
        .unwrap();
        let mut back = ClientAcl::new();
        assert_eq!(
            block_on(s.load_acl_with(&mut back, &me, &mut t)),
            Ok((1, None))
        );
        assert_eq!(back.get_by_idx(0).unwrap().last_req_timestamp, 100);
        // A trailer longer than the caller's buffer is not handed back.
        block_on(s.save_acl_with(&acl, |_| true, &[7; 20])).unwrap();
        assert_eq!(
            block_on(s.load_acl_with(&mut ClientAcl::new(), &me, &mut t)),
            Ok((1, None))
        );
    }

    #[test]
    fn shared_marks_sidecar_exists_only_while_there_are_read_only_marks() {
        let me = id(1);
        let mut s = server();
        let mut acl = ClientAcl::new();
        // A guest login only: no file.
        acl.put_shared_client(id(3).identity(), 0)
            .unwrap()
            .last_timestamp = 5;
        block_on(s.save_acl(&acl, |_| true)).unwrap();
        assert_eq!(s.storage().get(paths::ACL_SHARED), None);
        // A read-only shared login: written, and an unchanged save leaves the file alone.
        acl.put_shared_client(id(2).identity(), 1)
            .unwrap()
            .last_timestamp = 100;
        block_on(s.save_acl(&acl, |_| true)).unwrap();
        assert_eq!(&s.storage().get(paths::ACL_SHARED).unwrap()[..4], b"EMS1");
        let writes = s.storage().writes;
        block_on(s.save_acl(&acl, |_| true)).unwrap();
        assert_eq!(s.storage().writes, writes, "no rewrite");
        // Loaded, even with no ACL file: the marks are back, as for an evicted entry.
        let mut back = ClientAcl::new();
        assert_eq!(block_on(s.load_acl(&mut back, &me)), Ok(0));
        assert_eq!(back.forgotten_timestamp(&id(2).identity().pub_key), 100);
        assert_eq!(back.forgotten_timestamp(&id(3).identity().pub_key), 0);
        // A damaged file is ignored.
        s.storage().put(paths::ACL_SHARED, b"junk").unwrap();
        let mut back = ClientAcl::new();
        assert_eq!(block_on(s.load_acl(&mut back, &me)), Ok(0));
        assert_eq!(back.forgotten_timestamp(&id(2).identity().pub_key), 0);
        // Cleared (nothing left to keep), the file goes; `remove_acl` removes it too.
        acl.clear();
        block_on(s.save_acl(&acl, |_| true)).unwrap();
        assert_eq!(s.storage().get(paths::ACL_SHARED), None);
        s.storage().put(paths::ACL_SHARED, b"x").unwrap();
        block_on(s.remove_acl()).unwrap();
        assert_eq!(s.storage().get(paths::ACL_SHARED), None);
    }

    #[test]
    fn acl_edge_cases() {
        let me = id(1);
        let mut s = server();
        let mut acl = ClientAcl::new();
        // Missing file clears the table.
        acl.put_client(id(2).identity(), 3).unwrap();
        assert_eq!(block_on(s.load_acl(&mut acl, &me)), Ok(0));
        assert!(acl.is_empty());
        // A trailing partial record is ignored.
        let mut acl2 = ClientAcl::new();
        acl2.put_client(id(2).identity(), 3).unwrap().permissions = 3;
        block_on(s.save_acl(&acl2, |_| true)).unwrap();
        let mut file = s.storage().get(paths::ACL).unwrap().to_vec();
        file.extend_from_slice(&[0xAA; 100]);
        s.storage().put(paths::ACL, &file).unwrap();
        assert_eq!(block_on(s.load_acl(&mut acl, &me)), Ok(1));
        // remove_acl tolerates a missing file.
        block_on(s.remove_acl()).unwrap();
        block_on(s.remove_acl()).unwrap();
        assert_eq!(s.storage().get(paths::ACL), None);
        // Records with garbage keys never panic.
        let junk: Vec<u8> = (0..ACL_FILE_MAX + 50)
            .map(|i| (i * 31 % 251) as u8)
            .collect();
        s.storage().put(paths::ACL, &junk[..4000]).unwrap();
        let _ = block_on(s.load_acl(&mut acl, &me)).unwrap();
        // Read errors surface.
        s.storage().fail_reads = true;
        assert_eq!(block_on(s.load_acl(&mut acl, &me)), Err(StoreError::Io));
    }

    #[test]
    fn regions_roundtrip_and_layout() {
        let mut s = server();
        let mut map = RegionMap::new();
        map.put_region(b"eu", 0, 0).unwrap();
        map.put_region(b"hu", 1, 0).unwrap();
        block_on(s.save_regions(&map)).unwrap();
        let file = s.storage().get(paths::REGIONS).unwrap();
        assert_eq!(file.len(), REGIONS_HEADER_SIZE + 2 * REGION_RECORD_SIZE);
        assert_eq!(REGION_RECORD_SIZE, 164);

        let mut back = RegionMap::new();
        assert_eq!(block_on(s.load_regions(&mut back)), Ok(true));
        assert_eq!(back.count(), 2);
        assert_eq!(back.find_by_name(b"hu").unwrap().parent, 1);
        assert_eq!(back.next_id(), map.next_id());
    }

    #[test]
    fn regions_edge_cases() {
        let mut s = server();
        // Missing file leaves the map untouched and says so.
        let mut map = RegionMap::new();
        map.put_region(b"eu", 0, 0).unwrap();
        assert_eq!(block_on(s.load_regions(&mut map)), Ok(false));
        assert_eq!(map.count(), 1);
        // Truncated file: error, map keeps the complete records.
        block_on(s.save_regions(&map)).unwrap();
        let mut file = s.storage().get(paths::REGIONS).unwrap().to_vec();
        file.truncate(file.len() - 5);
        s.storage().put(paths::REGIONS, &file).unwrap();
        let mut back = RegionMap::new();
        assert_eq!(
            block_on(s.load_regions(&mut back)),
            Err(StoreError::Corrupt)
        );
        assert_eq!(back.count(), 0);
        file.truncate(4);
        s.storage().put(paths::REGIONS, &file).unwrap();
        assert_eq!(
            block_on(s.load_regions(&mut back)),
            Err(StoreError::Corrupt)
        );
        // Garbage of every length never panics.
        for len in [0usize, 9, 10, 11, 174, 175, 500, 5258, 6000] {
            let junk: Vec<u8> = (0..len).map(|i| (i * 7 % 253) as u8).collect();
            s.storage().put(paths::REGIONS, &junk).unwrap();
            let _ = block_on(s.load_regions(&mut back));
        }
    }

    // ---- misc -------------------------------------------------------------------------------

    #[test]
    fn factory_reset_formats_only_on_request() {
        let mut s = companion();
        block_on(s.save_prefs(&sample())).unwrap();
        let mut p = NodePrefs::companion(&build());
        s.storage()
            .put(paths::COMPANION_PREFS_JSON, b"{broken")
            .unwrap();
        block_on(s.load_prefs(&mut p)).unwrap();
        block_on(s.load_identity()).unwrap();
        assert_eq!(s.storage().formats, 0);
        block_on(s.factory_reset()).unwrap();
        assert_eq!(s.storage().formats, 1);
        assert_eq!(s.storage().file_count(), 0);
    }

    #[test]
    fn garbage_in_every_file_never_panics() {
        let mut x = 0xDEAD_BEEF_CAFE_F00D_u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for round in 0..60 {
            let mut c = companion();
            let mut sv = server();
            for path in [
                paths::COMPANION_IDENTITY,
                paths::COMPANION_PREFS_JSON,
                paths::COMPANION_PREFS_LEGACY,
                paths::CONTACTS,
                paths::CHANNELS,
            ] {
                let len = usize::try_from(next() % 700).unwrap();
                let junk: Vec<u8> = (0..len).map(|_| next().to_le_bytes()[2]).collect();
                c.storage().put(path, &junk).unwrap();
            }
            for path in [
                paths::SERVER_IDENTITY,
                paths::SERVER_PREFS_JSON,
                paths::SERVER_PREFS_LEGACY,
                paths::ACL,
                paths::REGIONS,
            ] {
                let len = usize::try_from(next() % 900).unwrap();
                let junk: Vec<u8> = (0..len).map(|_| next().to_le_bytes()[3]).collect();
                sv.storage().put(path, &junk).unwrap();
            }
            let b = build();
            let me = id(1);
            let _ = block_on(c.load_identity());
            let _ = block_on(c.load_prefs(&mut NodePrefs::companion(&b)));
            let _ = block_on(c.load_contacts(&mut ContactsLayout::default(), |_| true));
            let _ = block_on(c.load_channels(|_, _| true));
            let _ = block_on(sv.load_identity());
            let _ = block_on(sv.load_prefs(&mut NodePrefs::room(&b)));
            let _ = block_on(sv.load_acl(&mut ClientAcl::new(), &me));
            let _ = block_on(sv.load_regions(&mut RegionMap::new()));
            // After loading garbage the stores still work.
            let mut p = NodePrefs::companion(&b);
            let r = block_on(c.load_prefs(&mut p)).unwrap();
            // The first load replaced the damaged file, so the next one is clean.
            assert_eq!(
                (r.source, r.fault),
                (PrefsSource::Json, None),
                "round {round}"
            );
            assert_eq!(block_on(c.save_prefs(&p)), Ok(false));
            let _ = server_text(&NodePrefs::room(&b));
        }
    }

    // ---- split contacts layout ----------------------------------------------------------------

    /// Room for a 340-record ZephCore head and every overflow file.
    type Big = RamStorage<{ CONTACT_FILES + 4 }, { 64 * 1024 }>;
    type BigStore = CompanionStore<Big>;

    const HEAD: usize = CONTACTS_HEAD_SLOTS;
    const CH: usize = CONTACTS_CHUNK_SLOTS;

    /// Runs `f` on a thread with a stack big enough for a few [`Big`] stores.
    fn big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap()
    }

    fn big() -> BigStore {
        CompanionStore::new(Big::new(), build())
    }

    /// Contact number `i`: a distinct key, a kind that is never `ADV_TYPE_NONE`.
    fn person(i: u16) -> ContactRecord {
        let mut c = contact(1);
        c.pub_key = [0x5A; 32];
        c.pub_key[..2].copy_from_slice(&i.to_le_bytes());
        c.kind = 1 + (i % 3) as u8;
        c.lastmod = u32::from(i);
        c
    }

    fn people(r: core::ops::Range<u16>) -> Vec<ContactRecord> {
        r.map(person).collect()
    }

    fn persisted(list: &[ContactRecord]) -> Vec<ContactRecord> {
        list.iter()
            .filter(|c| c.kind != ADV_TYPE_NONE)
            .cloned()
            .collect()
    }

    fn bytes_of(list: &[ContactRecord]) -> Vec<u8> {
        list.iter().flat_map(|c| c.to_bytes()).collect()
    }

    fn save_list(
        s: &mut BigStore,
        l: &mut ContactsLayout,
        list: &[ContactRecord],
    ) -> Result<u32, StoreError> {
        block_on(s.save_contacts(l, |i| list.get(i as usize).cloned()))
    }

    /// Loads as the role does: a key already held is skipped, so the first copy wins.
    fn load_list(s: &mut BigStore, l: &mut ContactsLayout) -> Vec<ContactRecord> {
        let mut got: Vec<ContactRecord> = Vec::new();
        block_on(s.load_contacts(l, |c| {
            if !got.iter().any(|g| g.pub_key == c.pub_key) {
                got.push(c);
            }
            true
        }))
        .unwrap();
        got
    }

    fn chunk(j: usize) -> heapless::String<16> {
        contacts_chunk_path(u8::try_from(j).unwrap())
    }

    /// Every contacts file holds exactly the records of its slots of `list`, an overflow file
    /// with none does not exist, and there is no marker.
    fn assert_files(s: &mut BigStore, list: &[ContactRecord]) {
        for f in 0..CONTACT_FILES {
            let (lo, hi) = contact_file_slots(f);
            let want = bytes_of(&persisted(&list[lo.min(list.len())..hi.min(list.len())]));
            let got = s.storage().get(&chunk(f)).map(<[u8]>::to_vec);
            if f > 0 && want.is_empty() {
                assert_eq!(got, None, "file {f} must not exist");
            } else {
                assert_eq!(got.as_deref(), Some(&want[..]), "file {f}");
            }
        }
        assert_eq!(s.storage().get(paths::CONTACTS_MIG), None, "no marker");
    }

    /// After a cut, every contact in both lists is there, nothing outside them is, each
    /// record is the old or the new version, and no key is held twice.
    fn assert_kept(got: &[ContactRecord], old: &[ContactRecord], new: &[ContactRecord], ctx: &str) {
        let (old, new) = (persisted(old), persisted(new));
        for c in &old {
            if new.iter().any(|n| n.pub_key == c.pub_key) {
                assert!(
                    got.iter().any(|g| g.pub_key == c.pub_key),
                    "{ctx}: lost {:?}",
                    &c.pub_key[..2]
                );
            }
        }
        for g in got {
            let o = old.iter().find(|c| c.pub_key == g.pub_key);
            let n = new.iter().find(|c| c.pub_key == g.pub_key);
            assert!(
                o == Some(g) || n == Some(g),
                "{ctx}: {:?} is neither the old nor the new record",
                &g.pub_key[..2]
            );
        }
    }

    #[test]
    fn crc32_matches_zlib() {
        let crc = |d: &[u8]| {
            let mut c = Crc32::new();
            c.update(d);
            c.finish()
        };
        assert_eq!(crc(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc(b""), EMPTY_CRC);
        assert_eq!(crc(&[0u8; 32]), 0x190A_55AD);
    }

    #[test]
    fn chunk_paths_and_slots() {
        assert_eq!(contacts_chunk_path(0).as_str(), paths::CONTACTS);
        assert_eq!(contacts_chunk_path(1).as_str(), "/contacts3.1");
        assert_eq!(contacts_chunk_path(24).as_str(), "/contacts3.24");
        assert_eq!(contacts_chunk_path(255).as_str(), "/contacts3.255");
        assert_eq!(contact_file_slots(0), (0, HEAD));
        assert_eq!(contact_file_slots(1), (HEAD, HEAD + CH));
        assert_eq!(
            contact_file_slots(MAX_CONTACT_CHUNKS).1,
            MAX_CONTACT_SLOTS,
            "the last file ends at the capacity"
        );
    }

    #[test]
    fn lfs_block_counts_follow_the_ctz_layout() {
        // Block 0 holds 4096 data bytes, block i loses 4 * (ctz(i) + 1) to pointers.
        for (bytes, blocks) in [
            (0, 0),
            (1, 1),
            (4096, 1),
            (4097, 2),
            (4096 + 4092, 2),
            (4096 + 4092 + 1, 3),
            (4096 + 4092 + 4088 + 4092, 4),
            (4096 + 4092 + 4088 + 4092 + 1, 5),
            (4096 + 4092 + 4088 + 4092 + 4084, 5),
        ] {
            assert_eq!(lfs_file_blocks(bytes, 4096), blocks, "{bytes} bytes");
        }
        assert_eq!(
            contact_file_blocks(CH, 4096),
            1,
            "an overflow file is one block"
        );
        assert_eq!(lfs_file_blocks(4, 4), 1);
        assert_eq!(lfs_file_blocks(5, 4), u32::MAX, "no room past the pointers");
    }

    #[test]
    fn peak_and_guard_arithmetic() {
        let bs = 4096;
        let head = contact_file_blocks(HEAD, bs);
        let chunks = |n: usize| u32::try_from(n.saturating_sub(HEAD).div_ceil(CH)).unwrap();
        assert_eq!(contacts_peak_blocks(0, bs), LFS_SPARE_BLOCKS);
        for n in [1, HEAD, HEAD + 1, 350, 352, MAX_CONTACT_SLOTS] {
            let h = contact_file_blocks(n.min(HEAD), bs);
            assert_eq!(
                contacts_peak_blocks(n, bs),
                h + chunks(n) + h + LFS_SPARE_BLOCKS,
                "{n} contacts"
            );
        }
        // From nothing, the guard is the largest count whose peak fits.
        let empty = ContactsLayout::default();
        assert_eq!(max_saveable_contacts(0, bs, &empty), 0);
        for free in [1, 2, 5, 10, 20, 24, 30] {
            let max = max_saveable_contacts(free, bs, &empty);
            assert!(contacts_peak_blocks(max, bs) <= free, "free {free}");
            if max < MAX_CONTACT_SLOTS {
                assert!(contacts_peak_blocks(max + 1, bs) > free, "free {free}");
            }
        }
        assert_eq!(
            max_saveable_contacts(u32::MAX, bs, &empty),
            MAX_CONTACT_SLOTS
        );
        // What the files hold is already allocated: a known layout of 350 contacts on a volume
        // with `head + 1` blocks free (just room to replace the head) still takes 352.
        let mut l = ContactsLayout::default();
        for f in 0..CONTACT_FILES {
            l.records[f] = u16::try_from(packed_records(350, f)).unwrap();
            l.crc[f] = Some(0);
        }
        assert_eq!(l.held_blocks(bs), head + chunks(350));
        let free = head + LFS_SPARE_BLOCKS;
        assert!(max_saveable_contacts(free, bs, &l) >= 352);
        assert!(
            max_saveable_contacts(free - 1, bs, &l) < HEAD,
            "not even the head"
        );
        // The same free space with nothing known allows far fewer.
        assert!(max_saveable_contacts(free, bs, &empty) < max_saveable_contacts(free, bs, &l));
    }

    #[test]
    fn split_round_trip_of_350_and_352() {
        big_stack(|| {
            for n in [350u16, 352] {
                let list = people(0..n);
                let mut s = big();
                let mut l = ContactsLayout::default();
                assert_eq!(save_list(&mut s, &mut l, &list), Ok(u32::from(n)));
                assert_files(&mut s, &list);
                // The head is a ZephCore contacts3 of the first slots.
                assert_eq!(
                    s.storage().get(paths::CONTACTS),
                    Some(&bytes_of(&list[..HEAD])[..])
                );
                assert_eq!(
                    s.storage().file_count(),
                    1 + usize::from(n).saturating_sub(HEAD).div_ceil(CH)
                );
                let mut l2 = ContactsLayout::default();
                let mut count = 0;
                let r = block_on(s.load_contacts(&mut l2, |c| {
                    assert_eq!(c, list[count]);
                    count += 1;
                    true
                }))
                .unwrap();
                assert_eq!(
                    r,
                    ListLoad {
                        count: u32::from(n),
                        truncated: false
                    }
                );
                assert_eq!(l2, l, "{n}: the load sees what the save wrote");
                assert!(!l2.migration_pending);
            }
        });
    }

    #[test]
    fn only_changed_files_are_rewritten() {
        big_stack(|| {
            let mut list = people(0..350);
            let mut s = big();
            let mut l = ContactsLayout::default();
            save_list(&mut s, &mut l, &list).unwrap();
            let mut l = ContactsLayout::default();
            load_list(&mut s, &mut l);
            let w = s.storage().writes;
            let ops = s.storage().ops;
            save_list(&mut s, &mut l, &list).unwrap();
            assert_eq!(s.storage().ops, ops, "an unchanged list touches nothing");
            // One field of slot 200: only the file holding it is written.
            let before: Vec<_> = (0..CONTACT_FILES)
                .map(|f| s.storage().get(&chunk(f)).map(<[u8]>::to_vec))
                .collect();
            list[200].lastmod += 1;
            save_list(&mut s, &mut l, &list).unwrap();
            assert_eq!(s.storage().writes, w + 1);
            let target = (1..CONTACT_FILES)
                .find(|&f| (contact_file_slots(f).0..contact_file_slots(f).1).contains(&200))
                .unwrap();
            for (f, old) in before.iter().enumerate() {
                let now = s.storage().get(&chunk(f)).map(<[u8]>::to_vec);
                assert_eq!(&now != old, f == target, "file {f}");
            }
            assert_files(&mut s, &list);
        });
    }

    #[test]
    fn removing_slot_200_then_slot_0() {
        big_stack(|| {
            // Two slots past a whole number of overflow files: the two removals empty the last.
            let k = (350 - HEAD) / CH;
            let n = u16::try_from(HEAD + CH * k + 2).unwrap();
            let mut list = people(0..n);
            let mut s = big();
            let mut l = ContactsLayout::default();
            save_list(&mut s, &mut l, &list).unwrap();
            let head = s.storage().get(paths::CONTACTS).unwrap().to_vec();
            let w = s.storage().writes;
            list.remove(200);
            save_list(&mut s, &mut l, &list).unwrap();
            assert_eq!(
                s.storage().get(paths::CONTACTS),
                Some(&head[..]),
                "head untouched"
            );
            let first = 1 + (200 - HEAD) / CH;
            let files = s.storage().writes - w;
            assert_eq!(
                files as usize,
                k + 1 - first + 1,
                "slot 200's file and the ones above"
            );
            assert_files(&mut s, &list);
            list.remove(0);
            save_list(&mut s, &mut l, &list).unwrap();
            assert_files(&mut s, &list);
            assert_eq!(
                s.storage().get(&chunk(k + 1)),
                None,
                "the emptied file is removed"
            );
            let mut l2 = ContactsLayout::default();
            assert_eq!(load_list(&mut s, &mut l2), list);
            assert_eq!(l2, l);
        });
    }

    #[test]
    fn adv_type_promotion_rewrites_only_its_file() {
        big_stack(|| {
            let mut list = people(0..350);
            list[150].kind = ADV_TYPE_NONE;
            list[5].kind = ADV_TYPE_NONE;
            let mut s = big();
            let mut l = ContactsLayout::default();
            assert_eq!(save_list(&mut s, &mut l, &list), Ok(348));
            // A transient slot leaves its file a record short; nothing moves to another file.
            assert_files(&mut s, &list);
            for slot in [150, 5] {
                let w = s.storage().writes;
                list[slot].kind = 1;
                assert_eq!(
                    save_list(&mut s, &mut l, &list),
                    Ok(if slot == 5 { 350 } else { 349 })
                );
                assert_eq!(s.storage().writes, w + 1, "slot {slot}");
                assert_files(&mut s, &list);
            }
            let mut l2 = ContactsLayout::default();
            assert_eq!(load_list(&mut s, &mut l2), list);
        });
    }

    #[test]
    fn an_empty_list_removes_every_overflow_file() {
        big_stack(|| {
            let mut s = big();
            let mut l = ContactsLayout::default();
            save_list(&mut s, &mut l, &people(0..350)).unwrap();
            assert_eq!(save_list(&mut s, &mut l, &[]), Ok(0));
            assert_eq!(s.storage().file_count(), 1);
            assert_eq!(s.storage().get(paths::CONTACTS), Some(&[][..]));
            let mut l2 = ContactsLayout::default();
            assert!(load_list(&mut s, &mut l2).is_empty());
            assert_eq!(l2, l);
        });
    }

    #[test]
    fn a_key_in_two_files_keeps_the_first_copy() {
        big_stack(|| {
            let list = people(0..u16::try_from(HEAD + 3).unwrap());
            let mut s = big();
            // A save cut after the head: the record moved into the head is still in file 1.
            let mut head = list.clone();
            head.remove(0);
            let mut newer = head[HEAD - 1].clone();
            newer.lastmod += 1000;
            head[HEAD - 1] = newer.clone();
            s.storage()
                .put(paths::CONTACTS, &bytes_of(&head[..HEAD]))
                .unwrap();
            s.storage()
                .put(&chunk(1), &bytes_of(&list[HEAD..]))
                .unwrap();
            let mut seen = Vec::new();
            let mut l = ContactsLayout::default();
            let r = block_on(s.load_contacts(&mut l, |c| {
                seen.push(c);
                true
            }))
            .unwrap();
            assert_eq!(
                r.count,
                u32::try_from(HEAD + 3).unwrap(),
                "both copies are delivered"
            );
            let first = seen
                .iter()
                .position(|c| c.pub_key == newer.pub_key)
                .unwrap();
            assert_eq!(seen[first], newer, "the newer copy comes first");
            let got = load_list(&mut s, &mut ContactsLayout::default());
            assert_eq!(got.len(), HEAD + 2);
            assert_eq!(got[HEAD - 1], newer);
            // Saving what was loaded leaves each key once.
            save_list(&mut s, &mut l, &got).unwrap();
            assert_files(&mut s, &got);
        });
    }

    #[test]
    fn a_gap_in_the_overflow_files_is_skipped() {
        big_stack(|| {
            let list = people(0..u16::try_from(HEAD + 2 * CH).unwrap());
            let mut s = big();
            s.storage()
                .put(paths::CONTACTS, &bytes_of(&list[..HEAD]))
                .unwrap();
            s.storage()
                .put(&chunk(1), &bytes_of(&list[HEAD..HEAD + CH]))
                .unwrap();
            s.storage()
                .put(&chunk(3), &bytes_of(&list[HEAD + CH..]))
                .unwrap();
            let mut l = ContactsLayout::default();
            assert_eq!(load_list(&mut s, &mut l), list);
            assert_eq!((l.crc[2], l.records[2]), (Some(EMPTY_CRC), 0));
            assert_eq!(l.records[3], u16::try_from(CH).unwrap());
            // The next save packs them: file 2 is written before file 3 is removed.
            save_list(&mut s, &mut l, &list).unwrap();
            assert_files(&mut s, &list);
        });
    }

    #[test]
    fn a_partial_record_in_an_overflow_file_is_ignored_and_rewritten() {
        big_stack(|| {
            let list = people(0..u16::try_from(HEAD + 2).unwrap());
            let mut s = big();
            s.storage()
                .put(paths::CONTACTS, &bytes_of(&list[..HEAD]))
                .unwrap();
            let mut tail = bytes_of(&list[HEAD..]);
            tail.extend_from_slice(&[7; 40]);
            s.storage().put(&chunk(1), &tail).unwrap();
            let mut l = ContactsLayout::default();
            let r = block_on(s.load_contacts(&mut l, |_| true)).unwrap();
            assert!(r.truncated);
            assert_eq!(r.count, u32::try_from(HEAD + 2).unwrap());
            assert_eq!((l.crc[1], l.records[1]), (None, 2));
            save_list(&mut s, &mut l, &list).unwrap();
            assert_files(&mut s, &list);
        });
    }

    #[test]
    fn a_full_table_stops_delivery_but_the_layout_is_complete() {
        big_stack(|| {
            let list = people(0..300);
            let mut s = big();
            let mut l = ContactsLayout::default();
            save_list(&mut s, &mut l, &list).unwrap();
            let mut l2 = ContactsLayout::default();
            let mut n = 0;
            let r = block_on(s.load_contacts(&mut l2, |_| {
                n += 1;
                n <= 120
            }))
            .unwrap();
            assert_eq!((n, r.count), (300, 120));
            // The layout knows every file, and protects the ones holding records not taken:
            // record 121 is in overflow file 1.
            assert_eq!(l2.crc, l.crc);
            assert_eq!(l2.records, l.records);
            assert_eq!(l2.keep_from, Some(1));
            // The table (120 contacts) saves the head; file 1 and above are left alone, and
            // the save says it could not write everything.
            let ops = s.storage().ops;
            let mut table = list[..120].to_vec();
            table[3].lastmod += 1;
            assert_eq!(save_list(&mut s, &mut l2, &table), Ok(120));
            assert!(l2.unsaved);
            assert_eq!(l2.saveable_slots(), Some(HEAD));
            assert_eq!(s.storage().ops, ops + 1, "only the head");
            // Nothing was lost: a load without a limit has all 300, with the edit.
            let mut want = list.clone();
            want[3] = table[3].clone();
            assert_eq!(load_list(&mut s, &mut ContactsLayout::default()), want);
        });
    }

    #[test]
    fn records_past_the_capacity_are_refused_before_any_write() {
        let mut s = companion();
        let list = people(0..u16::try_from(MAX_CONTACT_SLOTS + 1).unwrap());
        let mut l = ContactsLayout::default();
        assert_eq!(
            block_on(s.save_contacts(&mut l, |i| list.get(i as usize).cloned())),
            Err(StoreError::NoSpace)
        );
        assert_eq!(s.storage().ops, 0);
        // A transient contact past the capacity is never saved, so it does not count.
        let mut list = list;
        list[MAX_CONTACT_SLOTS].kind = ADV_TYPE_NONE;
        list.truncate(MAX_CONTACT_SLOTS + 1);
        let mut first = list[..MAX_CONTACT_SLOTS].to_vec();
        first.iter_mut().for_each(|c| c.kind = ADV_TYPE_NONE);
        first.push(list[MAX_CONTACT_SLOTS].clone());
        assert_eq!(
            block_on(s.save_contacts(&mut l, |i| first.get(i as usize).cloned())),
            Ok(0)
        );
    }

    /// A ZephCore volume: every contact in `/contacts3`.
    fn zephcore(n: u16) -> (BigStore, Vec<ContactRecord>) {
        let list = people(0..n);
        let mut s = big();
        s.storage().put(paths::CONTACTS, &bytes_of(&list)).unwrap();
        (s, list)
    }

    /// A ZephCore head of 200 after a downgrade, with two overflow files ZephCore never saw.
    fn zephcore_with_stale_chunks() -> (BigStore, Vec<ContactRecord>) {
        let (mut s, head) = zephcore(200);
        let stale = people(1000..u16::try_from(1000 + 2 * CH).unwrap());
        s.storage().put(&chunk(1), &bytes_of(&stale[..CH])).unwrap();
        s.storage().put(&chunk(2), &bytes_of(&stale[CH..])).unwrap();
        // The order the migration leaves: head slots, the stale files, the rest of the head.
        let mut want = head[..HEAD].to_vec();
        want.extend_from_slice(&stale);
        want.extend_from_slice(&head[HEAD..]);
        (s, want)
    }

    #[test]
    fn an_oversized_head_is_migrated_and_loads_the_same_before_and_after() {
        big_stack(|| {
            for (mut s, want, base) in [
                {
                    let (s, l) = zephcore(340);
                    (s, l, 0)
                },
                {
                    let (s, l) = zephcore_with_stale_chunks();
                    (s, l, 2)
                },
            ] {
                let mut l = ContactsLayout::default();
                assert_eq!(load_list(&mut s, &mut l), want, "before");
                assert!(l.migration_pending);
                block_on(s.migrate_contacts(&mut l)).unwrap();
                assert!(!l.migration_pending);
                assert_eq!(
                    s.storage().get(paths::CONTACTS).map(<[u8]>::len),
                    Some(HEAD * CONTACT_RECORD_SIZE)
                );
                assert_eq!(s.storage().get(paths::CONTACTS_MIG), None);
                let moved = (want.len() - HEAD - base * CH).div_ceil(CH);
                assert!(s.storage().get(&chunk(base + moved)).is_some());
                assert!(s.storage().get(&chunk(base + moved + 1)).is_none());
                let mut l = ContactsLayout::default();
                assert_eq!(load_list(&mut s, &mut l), want, "after");
                assert!(!l.migration_pending);
                // Nothing to do the second time.
                let ops = s.storage().ops;
                block_on(s.migrate_contacts(&mut l)).unwrap();
                assert_eq!(s.storage().ops, ops);
                // A save of the same list writes nothing when the migration packed it already.
                if base == 0 {
                    save_list(&mut s, &mut l, &want).unwrap();
                    assert_eq!(s.storage().ops, ops);
                }
                save_list(&mut s, &mut l, &want).unwrap();
                assert_files(&mut s, &want);
            }
        });
    }

    #[test]
    fn migration_edge_cases() {
        big_stack(|| {
            // A stale marker beside a small head is removed.
            let (mut s, _) = zephcore(HEAD.try_into().unwrap());
            s.storage().put(paths::CONTACTS_MIG, &[3]).unwrap();
            let mut l = ContactsLayout::default();
            block_on(s.migrate_contacts(&mut l)).unwrap();
            assert_eq!(s.storage().get(paths::CONTACTS_MIG), None);
            // A missing head: nothing to do.
            let mut s = big();
            block_on(s.migrate_contacts(&mut l)).unwrap();
            assert_eq!(s.storage().ops, 0);
            // A partial trailing record of the oversized head is dropped.
            let (mut s, list) = zephcore(200);
            let mut head = bytes_of(&list);
            head.extend_from_slice(&[1; 50]);
            s.storage().put(paths::CONTACTS, &head).unwrap();
            block_on(s.migrate_contacts(&mut l)).unwrap();
            assert_eq!(load_list(&mut s, &mut l), list);
            // An invalid marker is replaced by the highest overflow file.
            let (mut s, want) = zephcore_with_stale_chunks();
            s.storage().put(paths::CONTACTS_MIG, &[200]).unwrap();
            assert_eq!(load_list(&mut s, &mut l), want);
            block_on(s.migrate_contacts(&mut l)).unwrap();
            assert_eq!(load_list(&mut s, &mut l), want);
        });
    }

    /// Too few free overflow file numbers for the head's extra records: nothing moves, the
    /// extras load last, and saves leave every file alone (they all come after the head).
    #[test]
    fn an_oversized_head_with_no_free_file_numbers_is_kept_whole() {
        big_stack(|| {
            let (mut s, head) = zephcore(340);
            let pieces = (340 - HEAD).div_ceil(CH);
            let stale_files = MAX_CONTACT_CHUNKS - pieces + 1;
            let stale = people(1000..u16::try_from(1000 + stale_files).unwrap());
            for (j, c) in stale.iter().enumerate() {
                s.storage().put(&chunk(j + 1), &c.to_bytes()).unwrap();
            }
            let ops = s.storage().ops;
            let mut l = ContactsLayout::default();
            block_on(s.migrate_contacts(&mut l)).unwrap();
            assert!(l.migration_blocked && !l.migration_pending);
            assert_eq!(l.keep_from, Some(0));
            assert_eq!(s.storage().ops, ops, "nothing written");
            let mut want = head[..HEAD].to_vec();
            want.extend_from_slice(&stale);
            want.extend_from_slice(&head[HEAD..]);
            let mut l = ContactsLayout::default();
            let got = load_list(&mut s, &mut l);
            assert_eq!(got, want, "the extras load last");
            assert!(l.migration_blocked);
            assert_eq!(l.keep_from, Some(0));
            let mut edited = got.clone();
            edited.remove(0);
            assert_eq!(
                save_list(&mut s, &mut l, &edited),
                Ok(u32::try_from(edited.len()).unwrap())
            );
            assert!(l.unsaved);
            assert_eq!(l.saveable_slots(), Some(0));
            assert_eq!(s.storage().ops, ops, "saves leave the files alone");
            assert_eq!(s.storage().get(paths::CONTACTS), Some(&bytes_of(&head)[..]));
            assert!(!l.needs_compaction() || l.migration_blocked);
        });
    }

    /// A split interrupted by a power cut, then a downgrade: ZephCore sees only the shortened
    /// head, rewrites it with fewer contacts, and leaves the marker. Back on EmberMesh the
    /// marker no longer fits and is ignored, so the overflow files that hold the only copy of
    /// the moved contacts are never overwritten.
    #[test]
    fn a_stale_marker_after_zephcore_rewrote_the_head_overwrites_nothing() {
        big_stack(|| {
            let (mut s, list) = zephcore(350);
            // Cut after the marker and the first three pieces (copy + truncate each; a
            // piece of 26 records is one write_in_place and six write_at).
            s.storage().cut_at_op = Some(1 + 3 * 8);
            let mut l = ContactsLayout::default();
            assert!(block_on(s.migrate_contacts(&mut l)).is_err());
            s.storage().cut_at_op = None;
            assert!(s.storage().get(paths::CONTACTS_MIG).is_some());
            let head_now = s.storage().get(paths::CONTACTS).unwrap().len() / CONTACT_RECORD_SIZE;
            assert!(head_now < 350 && head_now > HEAD);
            // Only in the overflow files: what ZephCore cannot see.
            let moved: Vec<_> = list[head_now..].to_vec();
            // ZephCore keeps 240 of what it saw and adds 10.
            let mut zc = list[..240].to_vec();
            zc.extend(people(2000..2010));
            s.storage().put(paths::CONTACTS, &bytes_of(&zc)).unwrap();
            let before: Vec<_> = (1..CONTACT_FILES)
                .map(|f| s.storage().get(&chunk(f)).map(<[u8]>::to_vec))
                .collect();
            let mut l = ContactsLayout::default();
            block_on(s.migrate_contacts(&mut l)).unwrap();
            for (i, old) in before.iter().enumerate() {
                if old.is_some() {
                    assert_eq!(
                        &s.storage().get(&chunk(i + 1)).map(<[u8]>::to_vec),
                        old,
                        "overflow file {} untouched",
                        i + 1
                    );
                }
            }
            let got = load_list(&mut s, &mut l);
            for c in zc.iter().chain(&moved) {
                assert!(got.iter().any(|g| g.pub_key == c.pub_key), "lost a contact");
            }
            // Nothing from outside (a copy of a piece the cut left half-made may bring back a
            // contact ZephCore deleted, as documented).
            for g in &got {
                assert!(list.contains(g) || zc.contains(g), "foreign record");
            }
            assert!(l.needs_compaction() || !l.migration_pending);
            save_list(&mut s, &mut l, &got).unwrap();
            assert_files(&mut s, &got);
        });
    }

    /// A split of a 350-contact head stopped after moving pieces 10 to 6 (the head is 237
    /// long), then ZephCore rewrote `/contacts3` with `zc` contacts and left the marker.
    fn split_stopped_then_zephcore(
        zc_len: usize,
    ) -> (BigStore, Vec<ContactRecord>, Vec<ContactRecord>) {
        let (mut s, list) = zephcore(350);
        // The marker, then five pieces of 8 operations (one write_in_place, six write_at,
        // one truncate).
        s.storage().cut_at_op = Some(1 + 5 * 8);
        let mut l = ContactsLayout::default();
        assert!(block_on(s.migrate_contacts(&mut l)).is_err());
        s.storage().cut_at_op = None;
        let head = s.storage().get(paths::CONTACTS).unwrap().len() / CONTACT_RECORD_SIZE;
        assert_eq!(head, HEAD + 5 * CH);
        let mut zc = list[..head].to_vec();
        zc.extend(people(3000..u16::try_from(3000 + zc_len - head).unwrap()));
        s.storage().put(paths::CONTACTS, &bytes_of(&zc)).unwrap();
        assert!(s.storage().get(paths::CONTACTS_MIG).is_some());
        (s, list, zc)
    }

    /// The marker of the stopped split is ignored when ZephCore wrote the head back to the
    /// split's starting length, or to a piece boundary: the overflow files holding the moved
    /// contacts (which ZephCore never saw) are never overwritten, also with a power cut at any
    /// step of the re-upgrade.
    #[test]
    fn a_stale_marker_is_ignored_when_zephcore_wrote_the_same_or_a_boundary_length() {
        big_stack(|| {
            for zc_len in [350, HEAD + 6 * CH] {
                let (s, list, zc) = split_stopped_then_zephcore(zc_len);
                let moved = list[HEAD + 5 * CH..].to_vec();
                let mut s = s;
                let before: Vec<_> = (1..CONTACT_FILES)
                    .map(|f| s.storage().get(&chunk(f)).map(<[u8]>::to_vec))
                    .collect();
                let check = |s: &mut BigStore, ctx: &str| {
                    for (i, old) in before.iter().enumerate() {
                        if old.is_some() {
                            assert_eq!(
                                &s.storage().get(&chunk(i + 1)).map(<[u8]>::to_vec),
                                old,
                                "{ctx}: overflow file {} untouched",
                                i + 1
                            );
                        }
                    }
                    let got = load_list(s, &mut ContactsLayout::default());
                    for c in zc.iter().chain(&moved) {
                        assert!(
                            got.iter().any(|g| g.pub_key == c.pub_key),
                            "{ctx}: lost a contact"
                        );
                    }
                };
                let mut l = ContactsLayout::default();
                block_on(s.migrate_contacts(&mut l)).unwrap();
                check(&mut s, &std::format!("{zc_len}"));
                let total = sweep(
                    || {
                        let (s, _, _) = split_stopped_then_zephcore(zc_len);
                        (s, ContactsLayout::default(), ())
                    },
                    |s, l, ()| block_on(s.migrate_contacts(l)),
                    |s, (), k, _| {
                        check(s, &std::format!("{zc_len}, cut {k}"));
                        let mut l = ContactsLayout::default();
                        block_on(s.migrate_contacts(&mut l)).unwrap();
                        check(s, &std::format!("{zc_len}, cut {k}, resumed"));
                    },
                );
                assert!(total > 4);
            }
        });
    }

    /// A genuine resume is still trusted: the half-made copy of the highest piece in the
    /// source is a byte prefix of it, and it is redone in place.
    #[test]
    fn a_genuine_marker_with_a_half_made_copy_is_resumed() {
        big_stack(|| {
            let (mut s, list) = zephcore(350);
            // The marker, piece 10 (9 records: one write_in_place, two write_at, a truncate),
            // then three batches of piece 9 before the cut.
            s.storage().cut_at_op = Some(1 + 4 + 3);
            let mut l = ContactsLayout::default();
            assert!(block_on(s.migrate_contacts(&mut l)).is_err());
            s.storage().cut_at_op = None;
            let half = s.storage().get(&chunk(9)).map(<[u8]>::len);
            assert_eq!(half, Some(3 * MIGRATE_BATCH * CONTACT_RECORD_SIZE));
            let ops = s.storage().ops;
            block_on(s.migrate_contacts(&mut l)).unwrap();
            // Resumed: nothing beyond the planned ten files was written.
            assert!(s.storage().get(&chunk(11)).is_none());
            assert!(s.storage().ops > ops);
            assert_eq!(load_list(&mut s, &mut ContactsLayout::default()), list);
        });
    }

    /// A damaged or foreign overflow file holds more records than its slots: its extras are
    /// split off like an oversized head's, and the load order is the same at every step.
    #[test]
    fn an_oversized_overflow_file_is_split_without_loss() {
        big_stack(|| {
            let setup = || {
                let list = people(0..u16::try_from(HEAD + 40 + 5).unwrap());
                let mut s = big();
                s.storage()
                    .put(paths::CONTACTS, &bytes_of(&list[..HEAD]))
                    .unwrap();
                s.storage()
                    .put(&chunk(1), &bytes_of(&list[HEAD..HEAD + 40]))
                    .unwrap();
                s.storage()
                    .put(&chunk(3), &bytes_of(&list[HEAD + 40..]))
                    .unwrap();
                // The split puts file 1's 14 extras in file 2, the lowest free number above.
                let mut want = list[..HEAD + CH].to_vec();
                want.extend_from_slice(&list[HEAD + CH..HEAD + 40]);
                want.extend_from_slice(&list[HEAD + 40..]);
                (s, ContactsLayout::default(), want)
            };
            let (mut s, mut l, want) = setup();
            assert_eq!(load_list(&mut s, &mut l), want);
            assert!(l.migration_pending);
            let total = sweep(
                setup,
                |s, l, _| block_on(s.migrate_contacts(l)),
                |s, want, k, _| {
                    let mut l = ContactsLayout::default();
                    assert_eq!(&load_list(s, &mut l), want, "cut {k}");
                    block_on(s.migrate_contacts(&mut l)).unwrap();
                    assert_eq!(&load_list(s, &mut l), want, "cut {k}: resumed");
                    assert_eq!(s.storage().get(&chunk(1)).map(<[u8]>::len), Some(CH * 152));
                    assert_eq!(s.storage().get(&chunk(2)).map(<[u8]>::len), Some(14 * 152));
                    save_list(s, &mut l, want).unwrap();
                    assert_files(s, want);
                },
            );
            assert!(total > 2);
            // And with the split inside a save that also removes a contact.
            let old = want.clone();
            let mut new = want.clone();
            new.remove(2);
            let setup2 = || {
                let (mut s, _, _) = setup();
                let mut l = ContactsLayout::default();
                load_list(&mut s, &mut l);
                (s, l, ())
            };
            save_sweep_from("oversized overflow file", setup2, &old, &new);
        });
    }

    /// Cuts the power at every mutating operation of `run` on the store `setup` builds, and
    /// checks the volume after each cut with `check`.
    fn sweep<T>(
        setup: impl Fn() -> (BigStore, ContactsLayout, T),
        run: impl Fn(&mut BigStore, &mut ContactsLayout, &T) -> Result<(), StoreError>,
        check: impl Fn(&mut BigStore, &T, u32, bool),
    ) -> u32 {
        let (mut s, mut l, t) = setup();
        let o0 = s.storage().ops;
        run(&mut s, &mut l, &t).unwrap();
        let total = s.storage().ops - o0;
        check(&mut s, &t, total, true);
        for k in 0..total {
            let (mut s, mut l, t) = setup();
            let o0 = s.storage().ops;
            s.storage().cut_at_op = Some(o0 + k);
            assert_eq!(run(&mut s, &mut l, &t), Err(StoreError::Io), "cut {k}");
            s.storage().cut_at_op = None;
            check(&mut s, &t, k, false);
        }
        total
    }

    /// Power-cut and failed-write sweeps over one save from `old` (saved, then loaded as at
    /// boot) to `new`.
    fn save_sweep(name: &str, old: &[ContactRecord], new: &[ContactRecord]) {
        let old_v = old.to_vec();
        let setup = move || {
            let mut s = big();
            let mut l = ContactsLayout::default();
            save_list(&mut s, &mut l, &old_v).unwrap();
            let mut l = ContactsLayout::default();
            load_list(&mut s, &mut l);
            (s, l, ())
        };
        save_sweep_from(name, setup, old, new);
    }

    fn save_sweep_from(
        name: &str,
        setup: impl Fn() -> (BigStore, ContactsLayout, ()),
        old: &[ContactRecord],
        new: &[ContactRecord],
    ) {
        let want = persisted(new);
        // Power cut: reload from what is on the volume.
        let total = sweep(
            &setup,
            |s, l, ()| save_list(s, l, new).map(|_| ()),
            |s, (), k, done| {
                let mut l = ContactsLayout::default();
                let got = load_list(s, &mut l);
                if done {
                    assert_eq!(got, want, "{name}: uncut");
                    assert_files(s, new);
                    return;
                }
                assert_kept(&got, old, new, &std::format!("{name}, cut {k}"));
                // The volume stays consistent: what was loaded saves and loads back.
                save_list(s, &mut l, &got).unwrap();
                let mut l2 = ContactsLayout::default();
                assert_eq!(load_list(s, &mut l2), got, "{name}, cut {k}: resave");
            },
        );
        assert!(total > 0, "{name}: the save writes something");
        // A failed write (the device recovers): retrying with the same layout gives the new
        // list exactly.
        for k in 0..total {
            let (mut s, mut l, ()) = setup();
            s.storage().cut_at_op = Some(s.storage().ops + k);
            assert_eq!(save_list(&mut s, &mut l, new), Err(StoreError::Io));
            s.storage().cut_at_op = None;
            save_list(&mut s, &mut l, new).unwrap();
            assert_files(&mut s, new);
            assert_eq!(
                load_list(&mut s, &mut ContactsLayout::default()),
                want,
                "{name}, fail {k}"
            );
        }
    }

    #[test]
    fn save_power_cut_sweep_removing_slot_0() {
        big_stack(|| {
            let old = people(0..350);
            let mut new = old.clone();
            new.remove(0);
            save_sweep("remove slot 0", &old, &new);
        });
    }

    #[test]
    fn save_power_cut_sweep_removing_and_adding() {
        big_stack(|| {
            let old = people(0..350);
            let mut new = old.clone();
            new.remove(200);
            new.remove(3);
            new.extend(people(350..354));
            new[10].lastmod += 1;
            save_sweep("remove and add", &old, &new);
        });
    }

    #[test]
    fn save_power_cut_sweep_promotion_and_clearing() {
        big_stack(|| {
            let mut old = people(0..350);
            old[150].kind = ADV_TYPE_NONE;
            let mut new = old.clone();
            new[150].kind = 2;
            save_sweep("promotion", &old, &new);
            // A transient in the head when saved: the reloaded table is one slot shorter there,
            // so the first record of every overflow file moves down a file.
            let mut old = people(0..350);
            old[5].kind = ADV_TYPE_NONE;
            save_sweep(
                "transient in the head, then compacted",
                &old,
                &persisted(&old),
            );
            save_sweep("clear all", &people(0..350), &[]);
            save_sweep("from nothing", &[], &people(0..352));
        });
    }

    #[test]
    fn save_power_cut_sweep_with_the_migration_inside() {
        big_stack(|| {
            // Boot loaded an unmigrated ZephCore head (the boot migration failed); the save
            // migrates first, then writes 10 more contacts.
            let old = people(0..340);
            let mut new = old.clone();
            new.extend(people(340..350));
            new.remove(120);
            let setup = || {
                let (mut s, _) = zephcore(340);
                let mut l = ContactsLayout::default();
                load_list(&mut s, &mut l);
                assert!(l.migration_pending);
                (s, l, ())
            };
            save_sweep_from("migration in save", setup, &old, &new);
        });
    }

    #[test]
    fn migration_power_cut_sweep_resumes_from_the_marker() {
        big_stack(|| {
            for stale in [false, true] {
                let setup = move || {
                    let (s, want) = if stale {
                        zephcore_with_stale_chunks()
                    } else {
                        zephcore(340)
                    };
                    (s, ContactsLayout::default(), want)
                };
                let total = sweep(
                    setup,
                    |s, l, _| block_on(s.migrate_contacts(l)),
                    |s, want, k, done| {
                        let mut l = ContactsLayout::default();
                        assert_eq!(&load_list(s, &mut l), want, "cut {k}: same order");
                        // Pending until the head is truncated and the marker removed.
                        let head = s.storage().get(paths::CONTACTS).map_or(0, <[u8]>::len);
                        let marker = s.storage().get(paths::CONTACTS_MIG).is_some();
                        assert_eq!(
                            l.migration_pending,
                            marker || head > HEAD * CONTACT_RECORD_SIZE
                        );
                        if !done {
                            block_on(s.migrate_contacts(&mut l)).unwrap();
                        }
                        assert_eq!(&load_list(s, &mut l), want, "cut {k}: resumed");
                        assert!(!l.migration_pending);
                        assert_eq!(s.storage().get(paths::CONTACTS_MIG), None);
                        assert_eq!(
                            s.storage().get(paths::CONTACTS).map(<[u8]>::len),
                            Some(HEAD * CONTACT_RECORD_SIZE)
                        );
                    },
                );
                assert!(total > 4, "the sweep covers several operations");
            }
        });
    }

    #[test]
    fn a_volume_with_two_copies_keeps_every_contact_in_the_head() {
        big_stack(|| {
            let list = people(0..350);
            let mut s = big();
            let mut l = ContactsLayout::default();
            save_list(&mut s, &mut l, &list).unwrap();
            // The volume now prefers atomic replaces (contacts3 moved to /ext): the load merges
            // the overflow files and the save puts everything in the head.
            s.storage().atomic_preferred = Some("");
            s.storage().put(paths::CONTACTS_MIG, &[0]).unwrap();
            let mut l = ContactsLayout::default();
            assert_eq!(load_list(&mut s, &mut l), list);
            assert!(!l.migration_pending);
            block_on(s.migrate_contacts(&mut l)).unwrap();
            assert_eq!(
                s.storage().get(paths::CONTACTS_MIG),
                None,
                "stale marker removed"
            );
            assert_eq!(save_list(&mut s, &mut l, &list), Ok(350));
            assert_eq!(s.storage().get(paths::CONTACTS), Some(&bytes_of(&list)[..]));
            assert_eq!(s.storage().file_count(), 1);
            // Nothing changed: nothing written. An oversized head is not migrated there.
            let ops = s.storage().ops;
            assert_eq!(save_list(&mut s, &mut l, &list), Ok(350));
            block_on(s.migrate_contacts(&mut l)).unwrap();
            assert_eq!(s.storage().ops - ops, 1, "only the marker probe-removal");
            let mut l2 = ContactsLayout::default();
            assert_eq!(load_list(&mut s, &mut l2), list);
            assert_eq!(l2, l);
        });
    }
}
