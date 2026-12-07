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
    /// Contacts, 152-byte records.
    pub const CONTACTS: &str = "/contacts3";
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

/// The most contacts `contacts3` can hold and still be rewritten on a volume with `free`
/// blocks of `block_size` bytes: the new file's blocks plus [`LFS_SPARE_BLOCKS`] must be free
/// while the old file is held (littlefs copy-on-write), so `blocks(n * 152) + 1 <= free`. A
/// block holds `block_size - LFS_CTZ_POINTER_ALLOWANCE` bytes of file data.
#[must_use]
pub fn max_saveable_contacts(free: u32, block_size: u32) -> usize {
    let payload = (block_size as usize).saturating_sub(LFS_CTZ_POINTER_ALLOWANCE);
    (free.saturating_sub(LFS_SPARE_BLOCKS) as usize).saturating_mul(payload) / CONTACT_RECORD_SIZE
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

    /// Streams `contacts3` to `on_contact` until it returns false or the file ends.
    ///
    /// A missing file is an empty list. A partial trailing record is ignored and reported.
    ///
    /// # Errors
    ///
    /// A device error while reading.
    pub async fn load_contacts(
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

    /// Rewrites `contacts3` from `next(0)`, `next(1)`, ... until it returns `None`
    /// (`saveContacts`). Records of type `ADV_TYPE_NONE` are skipped. Returns the number of
    /// records written.
    ///
    /// Where the volume can hold two copies ([`Storage::atomic_replace_preferred`], ZephCore's
    /// `/ext`) the file is replaced atomically (temporary file and rename). Elsewhere it is
    /// written in place, as ZephCore does on the internal volume: overwritten from the start,
    /// then truncated and synced, and never unlinked first. A power cut or error part-way then
    /// leaves the new records followed by the old tail, so the file can mix old and new
    /// contacts (or show a half-written record); it is not lost.
    ///
    /// # Errors
    ///
    /// The storage error; the file may then be partly overwritten.
    pub async fn save_contacts(
        &mut self,
        mut next: impl FnMut(u32) -> Option<ContactRecord>,
    ) -> Result<u32, StoreError> {
        let mut idx = 0u32;
        let mut written = 0u32;
        {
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
        }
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
        let n = block_on(s.save_contacts(|i| list.get(i as usize).cloned())).unwrap();
        assert_eq!(n, 4);
        assert_eq!(s.storage().get(paths::CONTACTS).unwrap().len(), 4 * 152);

        let mut got = Vec::new();
        let r = block_on(s.load_contacts(|c| {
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
            block_on(s.load_contacts(|_| true)).unwrap(),
            ListLoad::default()
        );
        // Saving nothing writes an empty file.
        assert_eq!(block_on(s.save_contacts(|_| None)), Ok(0));
        assert_eq!(s.storage().get(paths::CONTACTS), Some(&[][..]));
        // Truncated tail is ignored and reported.
        let mut file: Vec<u8> = Vec::new();
        file.extend_from_slice(&contact(1).to_bytes());
        file.extend_from_slice(&contact(2).to_bytes()[..100]);
        s.storage().put(paths::CONTACTS, &file).unwrap();
        let mut count = 0;
        let r = block_on(s.load_contacts(|_| {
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
        // The callback can stop the load (table full).
        file.clear();
        for n in 1..=3 {
            file.extend_from_slice(&contact(n).to_bytes());
        }
        s.storage().put(paths::CONTACTS, &file).unwrap();
        let mut seen = 0;
        let r = block_on(s.load_contacts(|_| {
            seen += 1;
            seen < 2
        }))
        .unwrap();
        assert_eq!((seen, r.count), (2, 1));
        // A failed write keeps the old file.
        s.storage().fail_writes = 1;
        assert_eq!(
            block_on(s.save_contacts(|i| (i < 1).then(|| contact(9)))),
            Err(StoreError::Io)
        );
        assert_eq!(s.storage().get(paths::CONTACTS), Some(&file[..]));
        // In place: a volume that cannot hold the file reports NoSpace, and the file is left
        // partly overwritten (new prefix, old tail), never unlinked.
        assert_eq!(
            block_on(s.save_contacts(|i| (i < 100).then(|| contact(4)))),
            Err(StoreError::NoSpace)
        );
        assert_eq!(s.storage().get(paths::CONTACTS).unwrap().len(), 6144);
    }

    #[test]
    fn contacts_are_written_in_place_and_truncated() {
        let mut s = companion();
        block_on(s.save_contacts(|i| (i < 5).then(|| contact(1)))).unwrap();
        assert_eq!(s.storage().get(paths::CONTACTS).unwrap().len(), 5 * 152);
        // A shorter list truncates the file.
        block_on(s.save_contacts(|i| (i < 2).then(|| contact(2)))).unwrap();
        let file = s.storage().get(paths::CONTACTS).unwrap();
        assert_eq!(file.len(), 2 * 152);
        assert_eq!(&file[..152], &contact(2).to_bytes()[..]);
        // A fault after 200 bytes: new prefix over the old tail, file length unchanged.
        s.storage().fail_in_place_after = Some(200);
        assert_eq!(
            block_on(s.save_contacts(|i| (i < 5).then(|| contact(3)))),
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
            block_on(s.save_contacts(|i| (i < 2).then(|| contact(1)))),
            Err(StoreError::Io)
        );
        assert_eq!(s.storage().get(paths::CONTACTS), Some(&[9; 5 * 152][..]));
        // A good one replaces it (and not through the in-place path).
        let before = s.storage().writes;
        block_on(s.save_contacts(|i| (i < 2).then(|| contact(2)))).unwrap();
        assert_eq!(
            s.storage().get(paths::CONTACTS).map(<[u8]>::len),
            Some(2 * 152)
        );
        assert_eq!(s.storage().writes, before + 1);
        // The in-place fault injection does not apply to it.
        s.storage().fail_in_place_after = Some(10);
        block_on(s.save_contacts(|i| (i < 2).then(|| contact(3)))).unwrap();
        assert_eq!(
            &s.storage().get(paths::CONTACTS).unwrap()[..152],
            &contact(3).to_bytes()[..]
        );
        // Elsewhere the default stays in place.
        s.storage().atomic_preferred = None;
        s.storage().fail_in_place_after = Some(10);
        assert_eq!(
            block_on(s.save_contacts(|i| (i < 2).then(|| contact(4)))),
            Err(StoreError::Io)
        );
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
            let _ = block_on(c.load_contacts(|_| true));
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
}
