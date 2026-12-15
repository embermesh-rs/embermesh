//! BLE bond records and the raw A/B bond store at 0xD0000..0xD4000 (S1BD format v1, two 4 KB
//! slots), and the rules that decide which bonds live where.
//!
//! The rules:
//!
//! - never evict on connect; after an authenticated pairing completes: sanitize the stack's
//!   table (drop stubs and duplicates, never persist a stub), evict the oldest bonds other than
//!   the new peer until at most [`MAX_BONDS`] remain, skip persisting if rebuilding the stack's
//!   table failed, save, and let every RAM copy drop (each [`BondRecord`] zeroizes itself);
//! - factory reset clears the stack's bonds and erases the store;
//! - each bond also keeps what the GATT server knows of that peer ([`PeerGatt`]): whether it
//!   subscribed to Service Changed, and which attribute table it last saw. A save after a pairing
//!   carries both over for the other peers.
//!
//! [`BondTable`] stands for the stack's bond table so the rules run (and are tested) without a
//! BLE stack.

use core::fmt;

use zeroize::{Zeroize, ZeroizeOnDrop};

use super::bond_format::{DecodeError, HEADER_LEN, SLOT_COUNT, SLOT_LEN, Slot};
use super::bond_format::{current_slot, next_seq, next_slot};
use super::bond_list::{Dropped, is_stub, same_peer, sanitize};
use crate::storage::device::{BlockDevice, FlashFault};

/// Most bonds the store keeps.
pub const MAX_BONDS: usize = 8;
/// Bonds the BLE stack holds: room for a pairing (and a possible stub) before eviction.
pub const STACK_BOND_CAPACITY: usize = MAX_BONDS + 2;

/// What the GATT server remembers about a bonded peer, as ZephCore (Zephyr) keeps the Service
/// Changed CCCD and a per-peer GATT layout version with each bond.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Zeroize)]
pub struct PeerGatt {
    /// The peer enabled Service Changed indications (its CCCD value, kept across connections
    /// and reboots as the spec asks for a bonded client).
    pub service_changed: bool,
    /// The attribute table the peer is known to have discovered: the low 32 bits of the GATT
    /// database hash (see `table_tag`). 0: unknown (a bond saved by an older image), which
    /// never matches.
    pub table_tag: u32,
}

/// What [`BondStore::set_peer_gatt`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GattSave {
    /// The new state was written.
    Saved,
    /// The store already held this state: nothing written.
    Unchanged,
    /// The store holds no bond for the peer (a stub, or evicted): nothing written.
    NoBond,
}

/// A bonded peer's identity address: what the GATT state is looked up by. No key material, so
/// it is `Copy` and can live for a whole connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerId {
    /// Identity address kind as an HCI address type.
    pub addr_kind: u8,
    /// Identity address, little-endian.
    pub addr: [u8; 6],
}

/// Bytes of a [`StoredBond::key_tag`].
#[cfg(any(feature = "ble-ota", test))]
pub const KEY_TAG_LEN: usize = 8;

/// A stored bond as the update service's trust list sees it: the identity, and a tag of its keys
/// (a bond replaced under the same identity has another tag). Never the keys themselves.
#[cfg(any(feature = "ble-ota", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredBond {
    /// The identity.
    pub id: PeerId,
    /// The first [`KEY_TAG_LEN`] bytes of a SHA-256 over the bond's identity and keys.
    pub key_tag: [u8; KEY_TAG_LEN],
}

/// The tag of `r`'s keys: SHA-256 over a domain string, the identity, whether there is an IRK,
/// the IRK (zeros when none) and the LTK, truncated. One-way: the keys cannot be had from it.
/// The IRK's copy is wiped when it drops, and so is the hash state (`sha2` zeroizes its own).
#[cfg(any(feature = "ble-ota", test))]
fn key_tag(r: &BondRecord) -> [u8; KEY_TAG_LEN] {
    let mut tag = [0u8; KEY_TAG_LEN];
    let irk = zeroize::Zeroizing::new(r.irk.unwrap_or([0; 16]));
    meshcore::crypto::sha256_into(
        &mut tag,
        &[
            b"embermesh ble ota trust key tag",
            &[r.addr_kind],
            &r.addr,
            &[u8::from(r.irk.is_some())],
            &irk[..],
            &r.ltk,
        ],
    );
    tag
}

impl PeerId {
    /// Whether `rec` is this peer's bond.
    fn is(self, rec: &BondRecord) -> bool {
        rec.addr_kind == self.addr_kind && rec.addr == self.addr
    }
}

/// A bonded peer's GATT state during one connection. Changes (the phone toggling its Service
/// Changed subscription) stay in RAM; [`persist`](Self::persist) writes them, and only when they
/// differ from what is stored, so a phone cannot wear the bond pages out by toggling a CCCD: the
/// connection handler persists at most when Service Changed is confirmed and when the link ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerLink {
    /// The peer's identity address.
    pub id: PeerId,
    /// The state on this link.
    pub live: PeerGatt,
    /// The state in the bond store.
    stored: PeerGatt,
}

impl PeerLink {
    /// A link to `id`, whose stored state is `stored`.
    pub const fn new(id: PeerId, stored: PeerGatt) -> Self {
        Self {
            id,
            live: stored,
            stored,
        }
    }

    /// Whether the live state differs from the stored one.
    pub fn dirty(&self) -> bool {
        self.live != self.stored
    }

    /// Writes the live state to the store if it differs from the stored one.
    ///
    /// # Errors
    ///
    /// As [`BondStore::set_peer_gatt`]; the state stays dirty and the next call tries again.
    pub fn persist<D: BlockDevice>(
        &mut self,
        store: &mut BondStore<D>,
    ) -> Result<GattSave, BondStoreError> {
        if !self.dirty() {
            return Ok(GattSave::Unchanged);
        }
        let saved = store.set_peer_gatt(self.id, self.live)?;
        // `NoBond`: nothing to keep it with; do not try again on this link.
        self.stored = self.live;
        Ok(saved)
    }
}

/// One stored bond. Key material: no `Copy`, zeroized on drop, and `Debug` shows only the
/// address kind and address.
#[derive(Clone, Default, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct BondRecord {
    /// Peer identity address kind as an HCI address type (0 public, 1 random).
    pub addr_kind: u8,
    /// Peer identity address, little-endian.
    pub addr: [u8; 6],
    /// Peer identity resolving key, if the peer distributed one.
    pub irk: Option<[u8; 16]>,
    /// Long term key.
    pub ltk: [u8; 16],
    /// Security level: 0 none, 1 encrypted, 2 encrypted and authenticated.
    pub security_level: u8,
    /// Whether the pairing was a bonding pairing.
    pub bonded: bool,
    /// The GATT server's state for this peer. Not part of the BLE stack's bond: the stack's
    /// table reports the default, and [`commit_pairing`] fills it from the store.
    pub gatt: PeerGatt,
}

impl fmt::Debug for BondRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BondRecord")
            .field("addr_kind", &self.addr_kind)
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

/// Why a bond store call failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BondStoreError {
    /// The flash device failed.
    Device,
    /// More bonds than [`MAX_BONDS`].
    TooMany,
    /// The written slot did not read back.
    Verify,
    /// The list holds a pre-identity stub, which is never persisted.
    Stub,
}

impl fmt::Display for BondStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Device => "flash error",
            Self::TooMany => "more bonds than the store holds",
            Self::Verify => "slot did not read back",
            Self::Stub => "list holds a stub bond",
        })
    }
}

impl core::error::Error for BondStoreError {}

/// The A/B bond store on a block device (slot `i` at offset `i * BLOCK_SIZE`).
///
/// The device is the whole bond region: [`erase_all`](Self::erase_all) erases all of it,
/// including blocks ZephCore's NVS used.
pub struct BondStore<D: BlockDevice> {
    dev: D,
    /// The slot holding the newest valid list.
    current: Option<usize>,
    /// Its sequence number.
    seq: u32,
    /// Slot image buffer; holds key material only during a call, zeroized after it.
    buf: [u8; SLOT_LEN],
}

impl<D: BlockDevice> fmt::Debug for BondStore<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BondStore")
            .field("current", &self.current)
            .field("seq", &self.seq)
            .finish_non_exhaustive()
    }
}

impl<D: BlockDevice> Drop for BondStore<D> {
    fn drop(&mut self) {
        self.buf.zeroize();
    }
}

impl<D: BlockDevice> BondStore<D> {
    /// What the device must offer: room for two slots, and access sizes that divide the 16-byte
    /// header and record steps.
    const LAYOUT: () = {
        assert!(D::BLOCK_SIZE >= SLOT_LEN, "a slot must fit one block");
        assert!(D::BLOCK_COUNT >= SLOT_COUNT, "two slots are needed");
        assert!(
            16 % D::PROG_SIZE == 0 && 16 % D::READ_SIZE == 0,
            "access sizes must divide 16"
        );
    };

    /// A store over `dev`. Call [`load`](Self::load) before the first [`save`](Self::save), or
    /// the first save overwrites whatever is in slot 0.
    pub fn new(dev: D) -> Self {
        let () = Self::LAYOUT;
        Self {
            dev,
            current: None,
            seq: 0,
            buf: [0; SLOT_LEN],
        }
    }

    /// The device (tests).
    pub fn device(&self) -> &D {
        &self.dev
    }

    const fn slot_offset(slot: usize) -> u32 {
        (slot * D::BLOCK_SIZE) as u32
    }

    fn read_slot(&mut self, slot: usize) -> Result<Slot, DecodeError> {
        if let Err(e) = self.dev.read(Self::slot_offset(slot), &mut self.buf) {
            log::warn!("bond store: slot {slot} read failed: {e:?}");
            return Err(DecodeError::TooShort);
        }
        Slot::decode(&self.buf)
    }

    /// Reads the newest valid slot into `out` (empty if none), without stubs and duplicates,
    /// and remembers which slot to write next.
    pub fn load(&mut self, out: &mut heapless::Vec<BondRecord, MAX_BONDS>) {
        self.read_current(out, true);
    }

    /// [`load`](Self::load), logging each slot's state when `verbose`.
    fn read_current(&mut self, out: &mut heapless::Vec<BondRecord, MAX_BONDS>, verbose: bool) {
        out.clear();
        let slots: [Result<Slot, DecodeError>; SLOT_COUNT] =
            core::array::from_fn(|i| self.read_slot(i));
        for (i, s) in slots.iter().enumerate().filter(|_| verbose) {
            match s {
                Ok(s) => log::info!(
                    "bond store: slot {i}: valid, seq {}, {} bond(s)",
                    s.seq,
                    s.bonds.len()
                ),
                Err(e) => log::info!("bond store: slot {i}: {e}"),
            }
        }
        self.current = current_slot(&slots);
        self.seq = 0;
        if let Some(slot) = self.current.and_then(|i| slots[i].as_ref().ok()) {
            self.seq = slot.seq;
            out.extend(slot.bonds.iter().cloned());
        }
        self.buf.zeroize();
        let dropped = sanitize(out);
        if !dropped.is_empty() {
            log::warn!(
                "bond store: ignored {} stub and {} duplicate bond(s)",
                dropped.stubs,
                dropped.duplicates
            );
        }
    }

    /// Reads the bonds of the slot [`load`](Self::load) or the last save chose, without changing
    /// which slot is current or its sequence number (a read error must not make the next save
    /// lose to an older slot). Empty when there is no current slot.
    ///
    /// # Errors
    ///
    /// [`BondStoreError::Device`] if the current slot cannot be read or no longer decodes.
    fn read_cached(
        &mut self,
        out: &mut heapless::Vec<BondRecord, MAX_BONDS>,
    ) -> Result<(), BondStoreError> {
        out.clear();
        let Some(slot) = self.current else {
            return Ok(());
        };
        let result = match self.read_slot(slot) {
            Ok(s) => {
                out.extend(s.bonds.iter().cloned());
                Ok(())
            }
            Err(e) => {
                log::warn!("bond store: current slot {slot} unreadable: {e}");
                Err(BondStoreError::Device)
            }
        };
        self.buf.zeroize();
        result
    }

    /// The bonds the store holds, in its order, each with the tag of its keys.
    ///
    /// # Errors
    ///
    /// [`BondStoreError::Device`] when the store cannot be read (`out` is then empty).
    #[cfg(any(feature = "ble-ota", test))]
    pub fn stored_bonds(
        &mut self,
        out: &mut heapless::Vec<StoredBond, MAX_BONDS>,
    ) -> Result<(), BondStoreError> {
        out.clear();
        let mut list = heapless::Vec::new();
        self.read_cached(&mut list)?;
        for r in &list {
            // Never more than MAX_BONDS: `list` has the same capacity.
            let _ = out.push(StoredBond {
                id: PeerId {
                    addr_kind: r.addr_kind,
                    addr: r.addr,
                },
                key_tag: key_tag(r),
            });
        }
        Ok(())
    }

    /// The GATT state stored with `peer`'s bond; `None` when the store holds no bond for it or
    /// cannot be read.
    pub fn peer_gatt(&mut self, peer: PeerId) -> Option<PeerGatt> {
        let mut list = heapless::Vec::new();
        self.read_cached(&mut list).ok()?;
        list.iter().find(|r| peer.is(r)).map(|r| r.gatt)
    }

    /// Stores `gatt` with `peer`'s bond. Nothing is written when the store holds no bond for
    /// `peer` or already has this state.
    ///
    /// # Errors
    ///
    /// [`BondStoreError::Device`] if the current slot cannot be read (nothing is written), or as
    /// [`save`](Self::save); the previous list is then still the current one.
    pub fn set_peer_gatt(
        &mut self,
        peer: PeerId,
        gatt: PeerGatt,
    ) -> Result<GattSave, BondStoreError> {
        let mut list = heapless::Vec::new();
        self.read_cached(&mut list)?;
        let Some(rec) = list.iter_mut().find(|r| peer.is(r)) else {
            return Ok(GattSave::NoBond);
        };
        if rec.gatt == gatt {
            return Ok(GattSave::Unchanged);
        }
        rec.gatt = gatt;
        self.save(&list).map(|()| GattSave::Saved)
    }

    /// Writes `b` to the older slot, header last, and verifies it.
    ///
    /// # Errors
    ///
    /// [`BondStoreError`] on a device failure, too many bonds, a stub bond in the list or a
    /// failed read-back. On every error the previous list is still the current one.
    pub fn save(&mut self, b: &[BondRecord]) -> Result<(), BondStoreError> {
        if b.iter().any(is_stub) {
            return Err(BondStoreError::Stub);
        }
        let seq = next_seq(self.current.map(|_| self.seq));
        let slot = Slot::new(seq, b).ok_or(BondStoreError::TooMany)?;
        let target = next_slot(self.current);
        let result = self.write_verified(target, &slot);
        self.buf.zeroize();
        if result.is_ok() {
            self.current = Some(target);
            self.seq = seq;
            self.scrub_stale(target);
        }
        result
    }

    /// Erases every slot other than `keep`, so a replaced or unbonded peer's keys do not linger
    /// in the old page. `keep` is already written and verified, and boot picks the only
    /// valid slot, so a power cut anywhere in here loses nothing; a failed erase only leaves
    /// the old page as it was (the next save erases it first).
    fn scrub_stale(&mut self, keep: usize) {
        let Ok(block) = u32::try_from(D::BLOCK_SIZE) else {
            return;
        };
        for slot in (0..SLOT_COUNT).filter(|&s| s != keep) {
            if let Err(e) = self.dev.erase(Self::slot_offset(slot), block) {
                log::warn!("bond store: scrubbing stale slot {slot} failed: {e:?}");
            }
        }
    }

    fn write_verified(&mut self, target: usize, slot: &Slot) -> Result<(), BondStoreError> {
        let off = Self::slot_offset(target);
        slot.encode(&mut self.buf);
        let used = slot.used_len();
        let block = u32::try_from(D::BLOCK_SIZE).map_err(|_| BondStoreError::Device)?;
        let device = |e: FlashFault| {
            log::error!("bond store: slot {target} write failed: {e:?}");
            BondStoreError::Device
        };
        self.dev.erase(off, block).map_err(device)?;
        // Records first, header last: an interrupted save leaves this slot invalid and the
        // other slot current.
        if used > HEADER_LEN {
            self.dev
                .write(off + HEADER_LEN as u32, &self.buf[HEADER_LEN..used])
                .map_err(device)?;
        }
        self.dev
            .write(off, &self.buf[..HEADER_LEN])
            .map_err(device)?;
        match self.read_slot(target) {
            Ok(check) if check == *slot => Ok(()),
            _ => Err(BondStoreError::Verify),
        }
    }

    /// Erases the whole device, both slots included.
    ///
    /// # Errors
    ///
    /// [`BondStoreError::Device`] if an erase fails.
    pub fn erase_all(&mut self) -> Result<(), BondStoreError> {
        let len =
            u32::try_from(D::BLOCK_SIZE * D::BLOCK_COUNT).map_err(|_| BondStoreError::Device)?;
        self.dev.erase(0, len).map_err(|e| {
            log::error!("bond store: erase failed: {e:?}");
            BondStoreError::Device
        })?;
        self.current = None;
        self.seq = 0;
        Ok(())
    }
}

/// A bond table operation the stack refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableError;

/// The BLE stack's bond table, as the bond rules see it.
pub trait BondTable {
    /// The bonds in table order, oldest first (at most [`STACK_BOND_CAPACITY`]).
    fn records(&self, out: &mut heapless::Vec<BondRecord, STACK_BOND_CAPACITY>);
    /// Removes every bond.
    ///
    /// # Errors
    ///
    /// [`TableError`] if a removal failed.
    fn clear(&mut self) -> Result<(), TableError>;
    /// Appends a bond.
    ///
    /// # Errors
    ///
    /// [`TableError`] if the stack refuses it (full).
    fn add(&mut self, rec: &BondRecord) -> Result<(), TableError>;
}

/// What to do with the stack's bond list after a pairing.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// The list to keep, oldest first; the new peer, if present, is last.
    pub kept: heapless::Vec<BondRecord, STACK_BOND_CAPACITY>,
    /// What sanitizing removed.
    pub dropped: Dropped,
    /// Bonds evicted to get down to [`MAX_BONDS`].
    pub evicted: usize,
    /// The stack's table differs from `kept` and must be rebuilt.
    pub rebuild: bool,
}

/// Plans the table after a pairing: sanitize, move the new peer to the newest position, then
/// (if `evict`) drop the oldest bonds other than the new peer until at most [`MAX_BONDS`] remain.
///
/// `raw` is the stack's table. A `new_peer` that is a stub is dropped by the sanitize step, so it
/// is never persisted and never protects itself from eviction.
pub fn plan(raw: &[BondRecord], new_peer: Option<&BondRecord>, evict: bool) -> Plan {
    let mut kept: heapless::Vec<BondRecord, STACK_BOND_CAPACITY> =
        raw.iter().take(STACK_BOND_CAPACITY).cloned().collect();
    let dropped = sanitize(&mut kept);
    if let Some(np) = new_peer
        && let Some(pos) = kept.iter().position(|r| same_peer(r, np))
    {
        let rec = kept.remove(pos);
        // Cannot fail: one slot was just freed.
        let _ = kept.push(rec);
    }
    let mut evicted = 0;
    while evict && kept.len() > MAX_BONDS {
        let victim = kept
            .iter()
            .position(|r| new_peer.is_none_or(|np| !same_peer(r, np)));
        let Some(i) = victim else { break };
        kept.remove(i);
        evicted += 1;
    }
    let rebuild = kept.as_slice() != raw;
    Plan {
        kept,
        dropped,
        evicted,
        rebuild,
    }
}

/// Rewrites the stack's table to `list`: empties it, then re-adds in order.
///
/// # Errors
///
/// [`TableError`] if the table could not be emptied or a bond could not be added again; the
/// table is then in an unknown state.
pub fn rebuild_table<T: BondTable>(table: &mut T, list: &[BondRecord]) -> Result<(), TableError> {
    table.clear()?;
    let mut result = Ok(());
    for rec in list {
        if table.add(rec).is_err() {
            log::error!("bond table: re-adding bond {:?} failed", rec);
            result = Err(TableError);
        }
    }
    result
}

/// How [`commit_pairing`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Commit {
    /// The list was saved.
    Saved {
        /// Bonds now stored.
        stored: usize,
        /// Bonds evicted to make room.
        evicted: usize,
        /// What sanitizing removed.
        dropped: Dropped,
    },
    /// Rebuilding the stack's table failed; nothing was persisted.
    RebuildFailed,
    /// The save failed.
    SaveFailed(BondStoreError),
}

/// Applies the rules after `PairingComplete { EncryptedAuthenticated, Some(bond) }`: sanitize,
/// evict, rebuild the stack's table if it changed, and persist unless the rebuild failed.
///
/// The saved list takes each bond's [`PeerGatt`] from the store, and `new_peer.gatt` for the new
/// peer (the stack's table does not hold it).
pub fn commit_pairing<T: BondTable, D: BlockDevice>(
    table: &mut T,
    store: &mut BondStore<D>,
    new_peer: &BondRecord,
) -> Commit {
    let mut raw = heapless::Vec::new();
    table.records(&mut raw);
    let mut plan = plan(&raw, Some(new_peer), true);
    drop(raw);
    if plan.rebuild && rebuild_table(table, &plan.kept).is_err() {
        return Commit::RebuildFailed;
    }
    let mut stored = heapless::Vec::new();
    if store.read_cached(&mut stored).is_err() {
        log::warn!("bond store: GATT state of the other bonds unreadable; reset to unknown");
    }
    for rec in &mut plan.kept {
        rec.gatt = if same_peer(rec, new_peer) {
            new_peer.gatt
        } else {
            stored
                .iter()
                .find(|s| same_peer(s, rec))
                .map(|s| s.gatt)
                .unwrap_or_default()
        };
    }
    drop(stored);
    match store.save(&plan.kept) {
        Ok(()) => Commit::Saved {
            stored: plan.kept.len(),
            evicted: plan.evicted,
            dropped: plan.dropped,
        },
        Err(e) => Commit::SaveFailed(e),
    }
}

/// Cleans the stack's table without evicting or persisting: used when a pairing was refused and
/// its keys removed.
///
/// # Errors
///
/// [`TableError`] if the rebuild failed.
pub fn tidy_table<T: BondTable>(table: &mut T) -> Result<Dropped, TableError> {
    let mut raw = heapless::Vec::new();
    table.records(&mut raw);
    let plan = plan(&raw, None, false);
    drop(raw);
    if plan.rebuild {
        rebuild_table(table, &plan.kept)?;
    }
    Ok(plan.dropped)
}

/// Puts the stack's table back to what the flash store holds: clears it, then restores every
/// stored bond. Used when a pairing was refused: the stack may already have replaced a bond with
/// the refused pairing's keys, so the table is rebuilt from the store, not from itself.
///
/// # Errors
///
/// [`TableError`] if the clear failed (the restore is not attempted then).
pub fn reload_table<T: BondTable, D: BlockDevice>(
    table: &mut T,
    store: &mut BondStore<D>,
) -> Result<usize, TableError> {
    table.clear()?;
    Ok(restore_table(table, store))
}

/// Copies the stored bonds into the stack's table (boot). Returns how many were added.
pub fn restore_table<T: BondTable, D: BlockDevice>(
    table: &mut T,
    store: &mut BondStore<D>,
) -> usize {
    let mut list = heapless::Vec::new();
    store.load(&mut list);
    let mut added = 0;
    for rec in &list {
        match table.add(rec) {
            Ok(()) => added += 1,
            Err(TableError) => log::error!("bond table: restoring bond {:?} failed", rec),
        }
    }
    added
}

/// Factory reset (unlike ZephCore, which leaves its bonds in place): clears the stack's bonds and erases the store.
///
/// # Errors
///
/// [`BondStoreError::Device`] if the erase failed. A failure to clear the stack's table is
/// logged; the erase is still attempted.
pub fn factory_reset<T: BondTable, D: BlockDevice>(
    table: &mut T,
    store: &mut BondStore<D>,
) -> Result<(), BondStoreError> {
    if table.clear().is_err() {
        log::error!("bond reset: clearing the stack's bonds failed");
    }
    store.erase_all()
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;
    use crate::storage::device::RamBlockDevice;

    type Dev = RamBlockDevice<16384>;

    const PHONE: [u8; 6] = [0xE8, 0x08, 0x0E, 0x18, 0xD6, 0xAC];
    const RPA: [u8; 6] = [0x84, 0x92, 0x7F, 0x9A, 0xEC, 0x5F];

    fn peer(n: u8) -> BondRecord {
        BondRecord {
            gatt: PeerGatt::default(),
            addr_kind: 1,
            addr: [n, 1, 1, 1, 1, 0xC0],
            irk: Some([n; 16]),
            ltk: [n.wrapping_add(100); 16],
            security_level: 2,
            bonded: true,
        }
    }

    fn stub(ltk: u8) -> BondRecord {
        BondRecord {
            gatt: PeerGatt::default(),
            addr_kind: 1,
            addr: RPA,
            irk: None,
            ltk: [ltk; 16],
            security_level: 2,
            bonded: true,
        }
    }

    /// A fake stack table following TrouBLE's rules: capacity 10; `add` replaces the first
    /// bond that matches by identity address or IRK, else appends.
    #[derive(Default)]
    struct FakeTable {
        list: Vec<BondRecord>,
        fail_add_for: Option<u8>,
        fail_clear: bool,
        clears: usize,
    }

    impl BondTable for FakeTable {
        fn records(&self, out: &mut heapless::Vec<BondRecord, STACK_BOND_CAPACITY>) {
            out.extend(self.list.iter().cloned());
        }
        fn clear(&mut self) -> Result<(), TableError> {
            self.clears += 1;
            if self.fail_clear {
                return Err(TableError);
            }
            self.list.clear();
            Ok(())
        }
        fn add(&mut self, rec: &BondRecord) -> Result<(), TableError> {
            if self.fail_add_for == Some(rec.ltk[0]) {
                return Err(TableError);
            }
            if let Some(slot) = self.list.iter_mut().find(|b| same_peer(b, rec)) {
                *slot = rec.clone();
            } else if self.list.len() >= STACK_BOND_CAPACITY {
                return Err(TableError);
            } else {
                self.list.push(rec.clone());
            }
            Ok(())
        }
    }

    fn store() -> BondStore<Dev> {
        BondStore::new(Dev::new())
    }

    fn loaded(s: &mut BondStore<Dev>) -> Vec<BondRecord> {
        let mut v = heapless::Vec::new();
        s.load(&mut v);
        v.iter().cloned().collect()
    }

    // ---- store ----

    #[test]
    fn empty_store_loads_nothing() {
        let mut s = store();
        assert!(loaded(&mut s).is_empty());
    }

    #[test]
    fn save_then_load_round_trips_in_a_fresh_store() {
        let mut s = store();
        let list = [peer(1), peer(2)];
        assert_eq!(s.save(&list), Ok(()));
        // A new store over the same flash sees it.
        let dev = s.device().clone();
        let mut s2 = BondStore::new(dev);
        assert_eq!(loaded(&mut s2), list);
    }

    #[test]
    fn saves_alternate_slots_and_newest_wins() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        s.save(&[peer(2)]).unwrap();
        s.save(&[peer(3)]).unwrap();
        let mut s2 = BondStore::new(s.device().clone());
        assert_eq!(loaded(&mut s2), [peer(3)]);
        // Slot 0 holds seq 1 and 3 over time; slot 1 seq 2: after three saves slot 0 is newest,
        // and the stale slot 1 has been scrubbed.
        let img = s.device().as_slice();
        assert_eq!(img[8], 3);
        assert!(img[4096..].iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn a_save_scrubs_the_stale_page_so_old_keys_do_not_linger() {
        let mut s = store();
        s.save(&[peer(1), peer(2)]).unwrap();
        s.save(&[peer(3)]).unwrap();
        let img = s.device().as_slice();
        // The keys of the replaced list are gone from both pages.
        for p in [peer(1), peer(2)] {
            assert!(!img.windows(16).any(|w| w == p.ltk), "ltk lingers");
        }
        // Slot 0 (stale) blank, slot 1 holds the list; the next boot finds it.
        assert!(img[..4096].iter().all(|&b| b == 0xFF));
        let mut s2 = BondStore::new(s.device().clone());
        assert_eq!(loaded(&mut s2), [peer(3)]);
        // The next save alternates back and still works.
        s2.save(&[peer(4)]).unwrap();
        let mut s3 = BondStore::new(s2.device().clone());
        assert_eq!(loaded(&mut s3), [peer(4)]);
    }

    #[test]
    fn a_failed_scrub_does_not_fail_the_save() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        let mut dev = s.device().clone();
        // Ops of the next save: erase, records, header, then the scrub erase.
        dev.fail_after = Some(3);
        let mut s2 = BondStore::new(dev);
        let _ = loaded(&mut s2);
        let erases = s2.device().erases;
        assert_eq!(s2.save(&[peer(2)]), Ok(()));
        // The scrub was attempted and failed: only the target page was erased, and the stale page
        // still holds the old image.
        assert_eq!(
            s2.device().erases,
            erases + 1,
            "the scrub erase must have failed"
        );
        assert!(
            s2.device().as_slice().windows(16).any(|w| w == peer(1).ltk),
            "the stale page was scrubbed after all"
        );
        s2.dev.fail_after = None;
        let mut s3 = BondStore::new(s2.device().clone());
        assert_eq!(loaded(&mut s3), [peer(2)]);
        // The next save scrubs what is left.
        s3.save(&[peer(3)]).unwrap();
        let img = s3.device().as_slice();
        for p in [peer(1), peer(2)] {
            assert!(!img.windows(16).any(|w| w == p.ltk), "ltk lingers");
        }
    }

    #[test]
    fn a_power_cut_between_the_target_write_and_the_scrub_loads_the_new_list() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        let mut dev = s.device().clone();
        // Erase, records, header done; the power goes before the scrub erase.
        dev.fail_after = Some(3);
        let mut cut = BondStore::new(dev);
        let _ = loaded(&mut cut);
        let _ = cut.save(&[peer(2)]);
        let mut dev = cut.device().clone();
        dev.fail_after = None;
        // Both pages hold a valid list now; the newer sequence wins on every boot.
        let mut boot = BondStore::new(dev.clone());
        assert_eq!(loaded(&mut boot), [peer(2)]);
        let mut boot2 = BondStore::new(boot.device().clone());
        assert_eq!(loaded(&mut boot2), [peer(2)]);
        // A cut before the header write keeps the old list.
        let mut dev0 = s.device().clone();
        dev0.fail_after = Some(2);
        let mut early = BondStore::new(dev0);
        let _ = loaded(&mut early);
        let _ = early.save(&[peer(2)]);
        let mut dev0 = early.device().clone();
        dev0.fail_after = None;
        assert_eq!(loaded(&mut BondStore::new(dev0)), [peer(1)]);
    }

    #[test]
    fn corrupt_newest_slot_falls_back_to_the_older_one_when_it_is_still_there() {
        // After a completed save the stale slot is scrubbed, so the fallback exists only
        // while a save is in flight; build that state from two images.
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        let old = s.device().as_slice()[..4096].to_vec();
        s.save(&[peer(2)]).unwrap();
        let mut dev = s.device().clone();
        dev.as_mut_slice()[..4096].copy_from_slice(&old); // the page the scrub would have erased
        dev.as_mut_slice()[4096 + 20] ^= 0xFF; // slot 1 record byte
        let mut s2 = BondStore::new(dev);
        assert_eq!(loaded(&mut s2), [peer(1)]);
    }

    #[test]
    fn a_corrupt_only_slot_loads_empty() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        s.save(&[peer(2)]).unwrap();
        let mut dev = s.device().clone();
        dev.as_mut_slice()[4096 + 20] ^= 0xFF;
        let mut s2 = BondStore::new(dev);
        assert!(loaded(&mut s2).is_empty());
    }

    #[test]
    fn foreign_data_in_both_slots_loads_empty_and_first_save_wins() {
        let mut dev = Dev::new();
        dev.as_mut_slice()[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        dev.as_mut_slice()[4096..4104].copy_from_slice(&[9; 8]);
        let mut s = BondStore::new(dev);
        assert!(loaded(&mut s).is_empty());
        assert_eq!(s.save(&[peer(1)]), Ok(()));
        let mut s2 = BondStore::new(s.device().clone());
        assert_eq!(loaded(&mut s2), [peer(1)]);
    }

    #[test]
    fn load_sanitizes_a_corrupted_store() {
        // The S2.5 table in flash: real bond plus a stub.
        let real = BondRecord {
            addr_kind: 0,
            addr: PHONE,
            ..peer(5)
        };
        let mut raw = Slot::new(1, &[stub(9)]).unwrap();
        raw.bonds.push(real.clone()).unwrap();
        let mut buf = [0u8; SLOT_LEN];
        raw.encode(&mut buf);
        let mut dev = Dev::new();
        dev.write(0, &buf).unwrap();
        let mut s = BondStore::new(dev);
        assert_eq!(loaded(&mut s), [real]);
    }

    #[test]
    fn save_refuses_stubs_and_too_many_bonds_and_writes_nothing() {
        let mut s = store();
        assert_eq!(s.save(&[peer(1), stub(1)]), Err(BondStoreError::Stub));
        let nine: Vec<_> = (0..9).map(peer).collect();
        assert_eq!(s.save(&nine), Err(BondStoreError::TooMany));
        assert_eq!(s.device().writes + s.device().erases, 0);
    }

    #[test]
    fn eight_bonds_fit() {
        let mut s = store();
        let eight: Vec<_> = (0..8).map(peer).collect();
        assert_eq!(s.save(&eight), Ok(()));
        let mut s2 = BondStore::new(s.device().clone());
        assert_eq!(loaded(&mut s2), eight);
    }

    #[test]
    fn empty_list_saves_and_clears_bonds() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        assert_eq!(s.save(&[]), Ok(()));
        let mut s2 = BondStore::new(s.device().clone());
        assert!(loaded(&mut s2).is_empty());
    }

    #[test]
    fn a_failed_save_at_every_step_keeps_the_previous_list() {
        for fail_after in 0..4 {
            let mut s = store();
            s.save(&[peer(1)]).unwrap();
            let mut dev = s.device().clone();
            dev.fail_after = Some(fail_after);
            let mut s = BondStore::new(dev);
            assert_eq!(loaded(&mut s), [peer(1)]);
            // erase, records write, header write: the 4th op would be none; all 3 may fail.
            let r = s.save(&[peer(2), peer(3)]);
            if fail_after < 3 {
                assert_eq!(r, Err(BondStoreError::Device), "fail_after {fail_after}");
                // Previous list still current in memory and in flash.
                let mut dev = s.device().clone();
                dev.fail_after = None;
                let mut s2 = BondStore::new(dev);
                assert_eq!(loaded(&mut s2), [peer(1)], "fail_after {fail_after}");
            } else {
                assert_eq!(r, Ok(()));
            }
        }
    }

    #[test]
    fn a_failed_save_does_not_advance_the_slot_or_sequence() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        let mut dev = s.device().clone();
        let mut s2 = BondStore::new(dev.clone());
        let _ = loaded(&mut s2);
        dev.fail_after = Some(1);
        let mut s3 = BondStore::new(dev);
        let _ = loaded(&mut s3);
        assert_eq!(s3.save(&[peer(2)]), Err(BondStoreError::Device));
        s3.dev.fail_after = None;
        assert_eq!(s3.save(&[peer(3)]), Ok(()));
        let mut s4 = BondStore::new(s3.device().clone());
        assert_eq!(loaded(&mut s4), [peer(3)]);
    }

    #[test]
    fn verify_failure_is_reported() {
        // A device whose reads of the written slot return something else cannot be built with
        // RamBlockDevice; emulate by corrupting after write via a wrapper.
        struct Lying(Dev);
        impl BlockDevice for Lying {
            const BLOCK_SIZE: usize = Dev::BLOCK_SIZE;
            const BLOCK_COUNT: usize = Dev::BLOCK_COUNT;
            const READ_SIZE: usize = Dev::READ_SIZE;
            const PROG_SIZE: usize = Dev::PROG_SIZE;
            fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
                self.0.read(off, buf)?;
                if buf.len() > 20 {
                    buf[20] ^= 1;
                }
                Ok(())
            }
            fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
                self.0.write(off, data)
            }
            fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
                self.0.erase(off, len)
            }
        }
        let mut s = BondStore::new(Lying(Dev::new()));
        assert_eq!(s.save(&[peer(1)]), Err(BondStoreError::Verify));
    }

    #[test]
    fn erase_all_wipes_everything_and_restarts_sequence() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        s.save(&[peer(2)]).unwrap();
        s.dev.as_mut_slice()[3 * 4096] = 0x00; // old ZephCore NVS page
        assert_eq!(s.erase_all(), Ok(()));
        assert!(s.device().as_slice().iter().all(|&b| b == 0xFF));
        s.save(&[peer(3)]).unwrap();
        assert_eq!(s.device().as_slice()[8], 1);
    }

    #[test]
    fn erase_failure_is_a_device_error() {
        let mut dev = Dev::new();
        dev.fail_after = Some(0);
        let mut s = BondStore::new(dev);
        assert_eq!(s.erase_all(), Err(BondStoreError::Device));
    }

    #[test]
    fn the_slot_buffer_is_zeroized_after_use() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        assert!(s.buf.iter().all(|&b| b == 0));
        let _ = loaded(&mut s);
        assert!(s.buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn debug_output_hides_key_material() {
        let r = BondRecord {
            ltk: [0xAB; 16],
            irk: Some([0xCD; 16]),
            ..peer(1)
        };
        let text = std::format!("{r:?}");
        assert!(text.contains("addr"));
        assert!(!text.contains("171") && !text.contains("205"));
        assert!(!text.contains("ltk") && !text.contains("irk"));
    }

    #[test]
    fn record_zeroizes() {
        let mut r = peer(7);
        r.zeroize();
        assert_eq!(r, BondRecord::default());
    }

    // ---- plan ----

    #[test]
    fn plan_of_a_clean_short_list_changes_nothing() {
        let raw = [peer(1), peer(2)];
        let p = plan(&raw, Some(&peer(2)), true);
        assert!(!p.rebuild && p.evicted == 0 && p.dropped.is_empty());
        assert_eq!(p.kept.as_slice(), raw);
    }

    #[test]
    fn plan_drops_the_stub_and_the_new_peer_moves_to_newest() {
        let new = BondRecord {
            addr_kind: 0,
            addr: PHONE,
            ..peer(5)
        };
        let raw = [new.clone(), peer(1), stub(9)];
        let p = plan(&raw, Some(&new), true);
        assert_eq!(p.kept.as_slice(), [peer(1), new]);
        assert_eq!(p.dropped.stubs, 1);
        assert!(p.rebuild);
    }

    #[test]
    fn plan_evicts_the_oldest_other_than_the_new_peer() {
        // Nine real bonds (8 stored + the new one) in the stack.
        let raw: Vec<_> = (0..9).map(peer).collect();
        let p = plan(&raw, Some(&peer(8)), true);
        assert_eq!(p.evicted, 1);
        assert_eq!(p.kept.len(), MAX_BONDS);
        assert_eq!(p.kept[0], peer(1));
        assert_eq!(p.kept.last(), Some(&peer(8)));
        assert!(p.rebuild);
    }

    #[test]
    fn plan_never_evicts_the_new_peer_even_when_it_is_first() {
        let raw: Vec<_> = (0..9).map(peer).collect();
        let p = plan(&raw, Some(&peer(0)), true);
        assert_eq!(p.evicted, 1);
        assert!(p.kept.contains(&peer(0)));
        assert!(!p.kept.contains(&peer(1)));
        assert_eq!(p.kept.last(), Some(&peer(0)));
    }

    #[test]
    fn plan_with_stack_full_of_ten_evicts_down_to_eight() {
        // 8 old + new + stub: sanitize removes the stub, eviction removes one old bond.
        let mut raw: Vec<_> = (0..9).map(peer).collect();
        raw.push(stub(7));
        let p = plan(&raw, Some(&peer(8)), true);
        assert_eq!((p.dropped.stubs, p.evicted, p.kept.len()), (1, 1, 8));
    }

    #[test]
    fn plan_without_evict_keeps_more_than_eight() {
        let raw: Vec<_> = (0..9).map(peer).collect();
        let p = plan(&raw, None, false);
        assert_eq!(p.kept.len(), 9);
        assert_eq!(p.evicted, 0);
        assert!(!p.rebuild);
    }

    #[test]
    fn plan_for_a_stub_new_peer_does_not_protect_or_persist_it() {
        let raw = [peer(1), stub(3)];
        let p = plan(&raw, Some(&stub(3)), true);
        assert_eq!(p.kept.as_slice(), [peer(1)]);
        assert_eq!(p.dropped.stubs, 1);
    }

    #[test]
    fn plan_truncates_a_table_longer_than_the_stack_capacity() {
        let raw: Vec<_> = (0..12).map(peer).collect();
        let p = plan(&raw, None, false);
        assert_eq!(p.kept.len(), STACK_BOND_CAPACITY);
        assert!(p.rebuild);
    }

    // ---- stored identities (the update service's bond events) ----

    fn ids(s: &mut BondStore<Dev>) -> Vec<PeerId> {
        let mut v = heapless::Vec::new();
        if s.stored_bonds(&mut v).is_err() {
            assert!(v.is_empty());
        }
        v.iter().map(|b| b.id).collect()
    }

    /// What a pairing's event reports: the store's identities after the commit, so an evicted
    /// bond is gone from the list the trusted marks are kept to; none after a factory reset, and
    /// none from a store that cannot be read.
    #[test]
    fn stored_ids_follow_commits_evictions_and_the_reset() {
        let mut s = store();
        assert!(ids(&mut s).is_empty(), "nothing loaded or saved yet");
        let mut t = FakeTable {
            list: (0..8).map(peer).collect(),
            ..Default::default()
        };
        s.load(&mut heapless::Vec::new());
        commit_pairing(&mut t, &mut s, &peer(7));
        assert_eq!(ids(&mut s), (0..8).map(id).collect::<Vec<_>>());
        t.list.push(peer(8));
        commit_pairing(&mut t, &mut s, &peer(8));
        let after = ids(&mut s);
        assert_eq!(after.len(), 8);
        assert!(!after.contains(&id(0)), "the evicted bond");
        assert!(after.contains(&id(8)));
        factory_reset(&mut t, &mut s).unwrap();
        assert!(ids(&mut s).is_empty());
        // An unreadable current slot reports nothing (fails closed).
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        let slot = s.current.expect("a current slot");
        let mut s2 = BondStore::new(s.device().clone());
        s2.load(&mut heapless::Vec::new());
        assert_eq!(ids(&mut s2), [id(1)]);
        s2.current = Some(1 - slot);
        assert!(ids(&mut s2).is_empty());
        let mut v = heapless::Vec::new();
        assert_eq!(s2.stored_bonds(&mut v), Err(BondStoreError::Device));
    }

    #[test]
    fn a_key_tag_follows_the_keys_not_only_the_identity() {
        let mut s = store();
        s.save(&[peer(1), peer(2)]).unwrap();
        let mut v = heapless::Vec::new();
        s.stored_bonds(&mut v).unwrap();
        assert_eq!(v.len(), 2);
        assert_ne!(v[0].key_tag, v[1].key_tag);
        assert_eq!(v[0].key_tag, key_tag(&peer(1)));
        // The same identity with another LTK, or another IRK, or none: another tag.
        let base = peer(1);
        for other in [
            BondRecord {
                ltk: [0xEE; 16],
                ..peer(1)
            },
            BondRecord {
                irk: Some([0xEE; 16]),
                ..peer(1)
            },
            BondRecord {
                irk: None,
                ..peer(1)
            },
        ] {
            assert_ne!(key_tag(&other), key_tag(&base));
        }
        // An IRK of zeros is not the same as none.
        let zeros = BondRecord {
            irk: Some([0; 16]),
            ..peer(1)
        };
        let none = BondRecord {
            irk: None,
            ..peer(1)
        };
        assert_ne!(key_tag(&zeros), key_tag(&none));
        // Stable across reads.
        s.stored_bonds(&mut v).unwrap();
        assert_eq!(v[0].key_tag, key_tag(&peer(1)));
    }

    // ---- commit ----

    #[test]
    fn commit_saves_a_clean_table_without_touching_it() {
        let mut t = FakeTable {
            list: std::vec![peer(1), peer(2)],
            ..Default::default()
        };
        let mut s = store();
        let c = commit_pairing(&mut t, &mut s, &peer(2));
        assert_eq!(
            c,
            Commit::Saved {
                stored: 2,
                evicted: 0,
                dropped: Dropped::default()
            }
        );
        assert_eq!(t.clears, 0);
        assert_eq!(
            loaded(&mut BondStore::new(s.device().clone())),
            [peer(1), peer(2)]
        );
    }

    #[test]
    fn commit_after_repair_with_a_new_irk_removes_the_stub_everywhere() {
        let new = BondRecord {
            addr_kind: 0,
            addr: PHONE,
            irk: Some([0x22; 16]),
            ..peer(5)
        };
        let mut t = FakeTable {
            list: std::vec![new.clone(), stub(9)],
            ..Default::default()
        };
        let mut s = store();
        let c = commit_pairing(&mut t, &mut s, &new);
        assert!(matches!(c, Commit::Saved { stored: 1, .. }));
        assert_eq!(t.list, core::slice::from_ref(&new));
        assert_eq!(loaded(&mut BondStore::new(s.device().clone())), [new]);
    }

    #[test]
    fn commit_evicts_the_oldest_only_after_pairing_and_persists_eight() {
        let mut t = FakeTable {
            list: (0..9).map(peer).collect(),
            ..Default::default()
        };
        let mut s = store();
        let c = commit_pairing(&mut t, &mut s, &peer(8));
        assert_eq!(
            c,
            Commit::Saved {
                stored: 8,
                evicted: 1,
                dropped: Dropped::default()
            }
        );
        assert_eq!(t.list.len(), 8);
        assert!(!t.list.contains(&peer(0)));
        let stored = loaded(&mut BondStore::new(s.device().clone()));
        assert_eq!(stored, t.list);
        assert_eq!(stored.last(), Some(&peer(8)));
    }

    #[test]
    fn failed_readd_skips_persisting() {
        let new = BondRecord {
            addr_kind: 0,
            addr: PHONE,
            ..peer(5)
        };
        let mut t = FakeTable {
            list: std::vec![peer(1), new.clone(), stub(9)],
            fail_add_for: Some(peer(1).ltk[0]),
            ..Default::default()
        };
        let mut s = store();
        s.save(&[peer(7)]).unwrap();
        let writes = s.device().writes;
        assert_eq!(commit_pairing(&mut t, &mut s, &new), Commit::RebuildFailed);
        assert_eq!(s.device().writes, writes);
        assert_eq!(loaded(&mut BondStore::new(s.device().clone())), [peer(7)]);
    }

    #[test]
    fn failed_clear_skips_persisting() {
        let mut t = FakeTable {
            list: std::vec![peer(1), stub(9)],
            fail_clear: true,
            ..Default::default()
        };
        let mut s = store();
        assert_eq!(
            commit_pairing(&mut t, &mut s, &peer(1)),
            Commit::RebuildFailed
        );
        assert_eq!(s.device().writes + s.device().erases, 0);
    }

    #[test]
    fn save_failure_is_reported() {
        let mut t = FakeTable {
            list: std::vec![peer(1)],
            ..Default::default()
        };
        let mut dev = Dev::new();
        dev.fail_after = Some(0);
        let mut s = BondStore::new(dev);
        assert_eq!(
            commit_pairing(&mut t, &mut s, &peer(1)),
            Commit::SaveFailed(BondStoreError::Device)
        );
    }

    fn id(n: u8) -> PeerId {
        let p = peer(n);
        PeerId {
            addr_kind: p.addr_kind,
            addr: p.addr,
        }
    }

    fn seen(table_tag: u32) -> PeerGatt {
        PeerGatt {
            service_changed: true,
            table_tag,
        }
    }

    #[test]
    fn peer_gatt_is_stored_with_the_bond() {
        let mut s = store();
        s.save(&[peer(1), peer(2)]).unwrap();
        assert_eq!(s.peer_gatt(id(2)), Some(PeerGatt::default()));
        assert_eq!(s.peer_gatt(id(3)), None);
        assert_eq!(s.set_peer_gatt(id(2), seen(7)), Ok(GattSave::Saved));
        // The same state again writes nothing.
        let seq = s.seq;
        assert_eq!(s.set_peer_gatt(id(2), seen(7)), Ok(GattSave::Unchanged));
        assert_eq!(s.seq, seq);
        // No bond for it: nothing is written.
        assert_eq!(s.set_peer_gatt(id(3), seen(7)), Ok(GattSave::NoBond));
        assert_eq!(s.seq, seq);
        // A fresh store over the same flash sees it, and the other bond is unchanged.
        let mut s2 = BondStore::new(s.device().clone());
        // Boot loads the store first (`ble_run`); before that there is no current slot.
        assert_eq!(s2.peer_gatt(id(2)), None);
        loaded(&mut s2);
        assert_eq!(s2.peer_gatt(id(2)), Some(seen(7)));
        assert_eq!(s2.peer_gatt(id(1)), Some(PeerGatt::default()));
        let keys = loaded(&mut s2);
        assert_eq!(keys[1].ltk, peer(2).ltk);
    }

    #[test]
    fn peer_gatt_matches_the_identity_address_kind_too() {
        let mut s = store();
        s.save(&[peer(4)]).unwrap();
        let other_kind = PeerId {
            addr_kind: 0,
            ..id(4)
        };
        assert_eq!(s.peer_gatt(other_kind), None);
        assert_eq!(s.set_peer_gatt(other_kind, seen(3)), Ok(GattSave::NoBond));
        assert_eq!(s.peer_gatt(id(4)), Some(PeerGatt::default()));
    }

    #[test]
    fn set_peer_gatt_reports_a_failed_save() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        s.dev.fail_after = Some(0);
        assert_eq!(s.set_peer_gatt(id(1), seen(1)), Err(BondStoreError::Device));
        s.dev.fail_after = None;
        assert_eq!(s.peer_gatt(id(1)), Some(PeerGatt::default()));
    }

    #[test]
    fn cccd_toggles_on_one_link_cost_at_most_one_save() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        let erases = s.device().erases;
        let writes = s.device().writes;
        let mut link = PeerLink::new(id(1), PeerGatt::default());
        // A phone flipping its Service Changed CCCD 100 times on one connection.
        for i in 0..100 {
            link.live.service_changed = i % 2 == 0;
        }
        // Ends subscribed? 100 toggles starting with `true` end on `false`: unchanged.
        assert!(!link.dirty());
        assert_eq!(link.persist(&mut s), Ok(GattSave::Unchanged));
        assert_eq!((s.device().erases, s.device().writes), (erases, writes));
        link.live.service_changed = true;
        assert_eq!(link.persist(&mut s), Ok(GattSave::Saved));
        assert_eq!(link.persist(&mut s), Ok(GattSave::Unchanged));
        // One save: the target slot and the scrubbed stale slot.
        assert!(s.device().erases - erases <= 2);
        assert_eq!(s.peer_gatt(id(1)), Some(seen(0)));
    }

    #[test]
    fn persist_without_a_stored_bond_writes_nothing_and_stops() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        let erases = s.device().erases;
        let mut link = PeerLink::new(id(2), PeerGatt::default());
        link.live = seen(4);
        assert_eq!(link.persist(&mut s), Ok(GattSave::NoBond));
        assert!(!link.dirty());
        assert_eq!(s.device().erases, erases);
    }

    #[test]
    fn a_failed_gatt_read_keeps_the_current_slot_and_sequence() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        s.save(&[peer(1), peer(2)]).unwrap();
        let (current, seq) = (s.current, s.seq);
        s.dev.fail_reads = true;
        assert_eq!(s.peer_gatt(id(1)), None);
        assert_eq!(s.set_peer_gatt(id(1), seen(3)), Err(BondStoreError::Device));
        assert_eq!((s.current, s.seq), (current, seq));
        // The next save still gets a higher sequence than the older slot.
        s.dev.fail_reads = false;
        let mut t = FakeTable {
            list: std::vec![peer(1), peer(2), peer(3)],
            ..Default::default()
        };
        assert!(matches!(
            commit_pairing(&mut t, &mut s, &peer(3)),
            Commit::Saved { stored: 3, .. }
        ));
        assert_eq!(s.seq, seq + 1);
        let mut s2 = BondStore::new(s.device().clone());
        assert_eq!(loaded(&mut s2), [peer(1), peer(2), peer(3)]);
    }

    #[test]
    fn commit_keeps_the_other_peers_gatt_state_and_stores_the_new_peers() {
        let mut s = store();
        s.save(&[peer(1), peer(2)]).unwrap();
        s.set_peer_gatt(id(1), seen(5)).unwrap();
        let mut t = FakeTable {
            list: std::vec![peer(1), peer(2), peer(3)],
            ..Default::default()
        };
        let new = BondRecord {
            gatt: seen(9),
            ..peer(3)
        };
        assert!(matches!(
            commit_pairing(&mut t, &mut s, &new),
            Commit::Saved { stored: 3, .. }
        ));
        let mut s2 = BondStore::new(s.device().clone());
        loaded(&mut s2);
        assert_eq!(s2.peer_gatt(id(1)), Some(seen(5)));
        assert_eq!(s2.peer_gatt(id(2)), Some(PeerGatt::default()));
        assert_eq!(s2.peer_gatt(id(3)), Some(seen(9)));
        // A re-pairing of a stored peer takes the new state.
        let again = BondRecord {
            gatt: PeerGatt::default(),
            ..peer(1)
        };
        commit_pairing(&mut t, &mut s, &again);
        assert_eq!(s.peer_gatt(id(1)), Some(PeerGatt::default()));
    }

    #[test]
    fn tidy_rebuilds_without_evicting_or_saving() {
        let mut t = FakeTable {
            list: (0..9).map(peer).chain([stub(1)]).collect(),
            ..Default::default()
        };
        let d = tidy_table(&mut t).unwrap();
        assert_eq!(d.stubs, 1);
        assert_eq!(t.list.len(), 9);
        // Already clean: untouched.
        let clears = t.clears;
        assert_eq!(tidy_table(&mut t).unwrap(), Dropped::default());
        assert_eq!(t.clears, clears);
    }

    #[test]
    fn restore_loads_the_stored_bonds_into_the_table() {
        let mut s = store();
        s.save(&[peer(1), peer(2)]).unwrap();
        let mut s2 = BondStore::new(s.device().clone());
        let mut t = FakeTable::default();
        assert_eq!(restore_table(&mut t, &mut s2), 2);
        assert_eq!(t.list, [peer(1), peer(2)]);
        // A refusal is counted out.
        let mut t = FakeTable {
            fail_add_for: Some(peer(1).ltk[0]),
            ..Default::default()
        };
        assert_eq!(restore_table(&mut t, &mut s2), 1);
    }

    /// The attack: the stack's table already holds the refused pairing's keys in place of the
    /// victim's. `reload_table` brings the victim's bond back from the flash store.
    #[test]
    fn reload_table_restores_the_stored_bond_over_a_replaced_one() {
        let mut s = store();
        s.save(&[peer(1), peer(2)]).unwrap();
        let mut t = FakeTable {
            // Slot 1 was overwritten by the attacker's keys; slot 2 is gone.
            list: std::vec![peer(9)],
            ..Default::default()
        };
        assert_eq!(reload_table(&mut t, &mut s), Ok(2));
        assert_eq!(t.list, [peer(1), peer(2)]);
    }

    #[test]
    fn factory_reset_clears_the_stack_and_the_flash() {
        let mut s = store();
        s.save(&[peer(1)]).unwrap();
        let mut t = FakeTable {
            list: std::vec![peer(1)],
            ..Default::default()
        };
        assert_eq!(factory_reset(&mut t, &mut s), Ok(()));
        assert!(t.list.is_empty());
        assert!(s.device().as_slice().iter().all(|&b| b == 0xFF));
        // Even if the stack refuses, the flash is erased.
        s.save(&[peer(2)]).unwrap();
        t.fail_clear = true;
        assert_eq!(factory_reset(&mut t, &mut s), Ok(()));
        assert!(s.device().as_slice().iter().all(|&b| b == 0xFF));
    }
}
