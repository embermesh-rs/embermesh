//! The OTA slot writer, the activation, the boot check and the confirmation of a new image.
//!
//! An update goes into the inactive application slot only (the one the chip did not boot from,
//! found by [`super::flash::install`] from the table and the booted slot's offset):
//!
//! 1. [`check_package_header`] checks the 160-byte package header against this board, this role,
//!    the inactive slot's size and the built-in key policy, before anything is erased;
//! 2. [`OtaSession::begin`] takes the one session and the one static 4 KiB sector buffer. It is
//!    refused while the running image is itself unconfirmed (the inactive slot is then the
//!    revert target) and for the rest of a run once [`activate`] was called.
//!    [`OtaSession::write`] buffers the body a sector at a time and erases each sector just
//!    before it programs it, checks the first 16 bytes look like an ESP32-S3 app image before
//!    the first erase, and refuses any byte past the image length. With the bench feature
//!    `ota-erase-ahead`, `OtaSession::erase_ahead` erases the rest of the image's sectors
//!    once that check has passed, and the writer then only programs them;
//! 3. [`OtaSession::finish`] (or [`OtaSession::finish_blocking`]) programs the last sector, reads
//!    exactly the image length back from the flash and compares its SHA-256 with the signed
//!    header's. On a build with a release key the image read back must also carry exactly one
//!    key block, with that key and the release flavour. Only then is there a [`Verified`];
//! 4. [`activate`] consumes the [`Verified`] and points `otadata` (through `OtaUpdater`) at that
//!    slot with the image state `New`. If that fails half way, it points `otadata` back at the
//!    running slot. Nothing else in the firmware selects a boot slot, except the revert of
//!    [`boot_check`].
//!
//! After the reset the new image runs. [`boot_check`], early at every boot, reverts to the other
//! slot when the selected image is still `New` (or `PendingVerify`) and the boot is the second
//! unclean one in a row ([`REVERT_AFTER_UNCLEAN`]): a crash loop of a new image ends on the old
//! image instead of the fault console. [`confirm_running`] (called by
//! [`super::boot::mark_healthy`] once the mesh has run well for a minute) marks the running image
//! `Valid`.
//!
//! A failure before [`activate`] leaves `otadata` alone: the old image keeps booting, and a
//! session that touched the slot erases its first sector so no half image looks bootable.
//!
//! Nothing here allocates: the sector buffer is a static, taken by the session and given back
//! when it ends, so a session and its `finish` future are a few hundred bytes.
//!
//! The hardware-free parts (the slot choice, the sector writer over [`SlotIo`], the key block
//! scan, the `otadata` logic over [`BootSelect`]) are at the top of this file, so the host tests
//! compile them; the rest is in `hw`.

use crate::pure::partition::{OtaParts, Part};

/// Bytes per sector: the erase unit and the writer's buffer.
pub const SECTOR_LEN: usize = 4096;
/// Program granularity of the slot (the last sector is padded with `0xFF` to it).
pub const PROG_ALIGN: usize = 16;
/// Bytes of the image the app-image check looks at before the first erase.
pub const PREFIX_LEN: usize = 16;
/// A `New` image is reverted when it boots for the second unclean time in a row (the count the
/// fault console runs at).
pub const REVERT_AFTER_UNCLEAN: u8 = 2;
/// Length of the image key block: marker, public key, flavour byte.
pub const KEY_BLOCK_LEN: usize = 41;
/// Length of the key block marker.
pub const MARKER_LEN: usize = 8;

/// The booted and the inactive slot of `parts` when the chip booted from the slot at
/// `booted_offset`. `None` if `booted_offset` is neither slot (a `factory` app, an unmapped page)
/// or both slots start at one offset, so an update is never written over the running image.
pub fn inactive_slot(parts: &OtaParts, booted_offset: u32) -> Option<(Part, Part)> {
    let [a, b] = parts.slots();
    if a.offset == b.offset {
        return None;
    }
    if booted_offset == a.offset {
        Some((a, b))
    } else if booted_offset == b.offset {
        Some((b, a))
    } else {
        None
    }
}

// --- the sector writer ----------------------------------------------------------------------

/// Flash operations on one application slot; offsets are relative to the slot.
pub trait SlotIo {
    /// The flash error.
    type Error;
    /// Erases the [`SECTOR_LEN`] sector at `off`.
    fn erase(&mut self, off: u32) -> Result<(), Self::Error>;
    /// Programs `data` at `off` (both multiples of [`PROG_ALIGN`], inside one erased sector).
    fn program(&mut self, off: u32, data: &[u8]) -> Result<(), Self::Error>;
    /// Reads `buf.len()` bytes at `off`.
    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), Self::Error>;
}

/// Why the writer refused or failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteError<E> {
    /// More body bytes than the image length.
    Overrun,
    /// Fewer body bytes than the image length at the end.
    Incomplete,
    /// The first bytes are not an app image for this chip.
    NotAppImage,
    /// The flash failed.
    Io(E),
}

/// Whether an image of `image_len` bytes can go into a slot of `slot_len` bytes.
pub const fn image_fits(image_len: u32, slot_len: u32) -> bool {
    image_len != 0 && image_len <= slot_len
}

/// Writes one image into a slot, a sector at a time, through a caller's sector buffer, and reads
/// it back.
pub struct Writer<'b> {
    image_len: u32,
    received: u32,
    /// Offset of the sector the buffer will be written to.
    sector: u32,
    /// Bytes buffered for that sector.
    fill: usize,
    /// A sector of the slot has been erased.
    touched: bool,
    /// Sectors below this offset were erased ahead of the data ([`Writer::erase_ahead_one`]):
    /// the flush programs them without erasing again.
    #[cfg(any(test, feature = "ota-erase-ahead", feature = "handheld-ota"))]
    erased_to: u32,
    prefix_ok: fn(&[u8; PREFIX_LEN]) -> bool,
    prefix_checked: bool,
    buf: &'b mut [u8; SECTOR_LEN],
}

impl core::fmt::Debug for Writer<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Writer")
            .field("image_len", &self.image_len)
            .field("received", &self.received)
            .field("sector", &self.sector)
            .field("fill", &self.fill)
            .field("touched", &self.touched)
            .finish_non_exhaustive()
    }
}

impl<'b> Writer<'b> {
    /// A writer for an image of `image_len` bytes into a slot of `slot_len` bytes, buffering in
    /// `buf`; `prefix_ok` judges the first [`PREFIX_LEN`] bytes before anything is erased.
    ///
    /// # Errors
    ///
    /// Gives `buf` back if the image does not fit ([`image_fits`]).
    pub fn new(
        image_len: u32,
        slot_len: u32,
        prefix_ok: fn(&[u8; PREFIX_LEN]) -> bool,
        buf: &'b mut [u8; SECTOR_LEN],
    ) -> Result<Self, &'b mut [u8; SECTOR_LEN]> {
        if !image_fits(image_len, slot_len) {
            return Err(buf);
        }
        buf.fill(0xFF);
        Ok(Self {
            image_len,
            received: 0,
            sector: 0,
            fill: 0,
            touched: false,
            #[cfg(any(test, feature = "ota-erase-ahead", feature = "handheld-ota"))]
            erased_to: 0,
            prefix_ok,
            prefix_checked: false,
            buf,
        })
    }

    /// Ends the writer and gives the buffer back.
    pub fn into_buf(self) -> &'b mut [u8; SECTOR_LEN] {
        self.buf
    }

    /// The image length.
    pub fn image_len(&self) -> u32 {
        self.image_len
    }

    /// Body bytes taken so far.
    pub fn received(&self) -> u32 {
        self.received
    }

    /// Whether any sector of the slot was erased (the slot no longer holds what it held).
    pub fn touched(&self) -> bool {
        self.touched
    }

    /// Checks the image prefix once the first [`PREFIX_LEN`] bytes are buffered.
    fn check_prefix(&mut self) -> bool {
        if self.prefix_checked {
            return true;
        }
        let Some(first) = self.buf.first_chunk::<PREFIX_LEN>() else {
            return false;
        };
        if !(self.prefix_ok)(first) {
            return false;
        }
        self.prefix_checked = true;
        true
    }

    /// Erases the buffer's sector and programs the buffer into it (padded with `0xFF` to
    /// [`PROG_ALIGN`]), then empties the buffer.
    fn flush<I: SlotIo>(&mut self, io: &mut I) -> Result<(), WriteError<I::Error>> {
        if self.fill == 0 {
            return Ok(());
        }
        // Never erase before the image is known to be an app image.
        if !self.check_prefix() {
            return Err(WriteError::NotAppImage);
        }
        self.touched = true;
        // A sector erased ahead is only programmed.
        #[cfg(any(test, feature = "ota-erase-ahead", feature = "handheld-ota"))]
        let erased = self.sector < self.erased_to;
        #[cfg(not(any(test, feature = "ota-erase-ahead", feature = "handheld-ota")))]
        let erased = false;
        if !erased {
            io.erase(self.sector).map_err(WriteError::Io)?;
        }
        let len = self.fill.next_multiple_of(PROG_ALIGN);
        io.program(self.sector, &self.buf[..len])
            .map_err(WriteError::Io)?;
        // SECTOR_LEN fits u32.
        self.sector += SECTOR_LEN as u32;
        self.fill = 0;
        self.buf.fill(0xFF);
        Ok(())
    }

    /// Whether the first [`PREFIX_LEN`] image bytes were seen and passed the app-image check:
    /// only then may the slot be erased.
    #[cfg(any(test, feature = "ota-erase-ahead", feature = "handheld-ota"))]
    pub fn prefix_checked(&self) -> bool {
        self.prefix_checked
    }

    /// Erases the next sector of the image's range that is neither written nor erased yet,
    /// ahead of its data (the sector being buffered counts as not written). `Ok(true)` when it
    /// erased one, `Ok(false)` when every sector up to the image length is erased or written.
    /// A later flush of an erased sector only programs it. The writer is marked as having
    /// touched the slot before the erase, so a failed or aborted session still clears the
    /// slot's first sector.
    ///
    /// # Errors
    ///
    /// [`WriteError::NotAppImage`] before the prefix check passed ([`Writer::prefix_checked`];
    /// nothing is erased), [`WriteError::Io`].
    #[cfg(any(test, feature = "ota-erase-ahead", feature = "handheld-ota"))]
    pub fn erase_ahead_one<I: SlotIo>(&mut self, io: &mut I) -> Result<bool, WriteError<I::Error>> {
        if !self.prefix_checked {
            return Err(WriteError::NotAppImage);
        }
        // image_len fits the slot (checked in `new`), whose length is a sector multiple, so
        // this stays inside the slot and fits u32.
        let end = self.image_len.next_multiple_of(SECTOR_LEN as u32);
        let next = self.erased_to.max(self.sector);
        if next >= end {
            return Ok(false);
        }
        self.touched = true;
        io.erase(next).map_err(WriteError::Io)?;
        self.erased_to = next + SECTOR_LEN as u32;
        Ok(true)
    }

    /// Takes the next body bytes. The whole call is refused with [`WriteError::Overrun`] (nothing
    /// taken) if it would pass the image length.
    ///
    /// # Errors
    ///
    /// [`WriteError::Overrun`], [`WriteError::NotAppImage`] (once the first 16 bytes are in),
    /// [`WriteError::Io`].
    pub fn write<I: SlotIo>(
        &mut self,
        io: &mut I,
        mut data: &[u8],
    ) -> Result<(), WriteError<I::Error>> {
        if u64::from(self.received) + data.len() as u64 > u64::from(self.image_len) {
            return Err(WriteError::Overrun);
        }
        while !data.is_empty() {
            let take = data.len().min(SECTOR_LEN - self.fill);
            self.buf[self.fill..self.fill + take].copy_from_slice(&data[..take]);
            self.fill += take;
            // Bounded by image_len (checked above), so it fits u32.
            self.received += take as u32;
            data = &data[take..];
            if self.sector == 0 && self.fill >= PREFIX_LEN && !self.check_prefix() {
                return Err(WriteError::NotAppImage);
            }
            if self.fill == SECTOR_LEN {
                self.flush(io)?;
            }
        }
        Ok(())
    }

    /// Programs the last, partial sector. Every image byte must have been written.
    ///
    /// # Errors
    ///
    /// [`WriteError::Incomplete`] before the image length is reached; as [`Writer::write`].
    pub fn finish_write<I: SlotIo>(&mut self, io: &mut I) -> Result<(), WriteError<I::Error>> {
        if self.received != self.image_len {
            return Err(WriteError::Incomplete);
        }
        self.flush(io)
    }

    /// Reads the image back from the slot, the sector at `off` (a multiple of [`SECTOR_LEN`]):
    /// the image bytes of that sector, never past the image length. Empty at or past the end.
    ///
    /// # Errors
    ///
    /// [`WriteError::Io`].
    pub fn read_back<I: SlotIo>(
        &mut self,
        io: &mut I,
        off: u32,
    ) -> Result<&[u8], WriteError<I::Error>> {
        let left = self.image_len.saturating_sub(off);
        // At most SECTOR_LEN.
        let n = (left as usize).min(SECTOR_LEN);
        if n == 0 {
            return Ok(&[]);
        }
        io.read(off, &mut self.buf[..n]).map_err(WriteError::Io)?;
        Ok(&self.buf[..n])
    }
}

// --- the key block in an incoming image ------------------------------------------------------

/// Why an image's key block is not usable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyScanError {
    /// No marker in the image.
    Missing,
    /// More than one marker.
    Multiple,
    /// The image ends inside the block.
    Truncated,
}

/// Finds the key block (marker, 32-byte key, flavour byte) in an image fed in pieces of any
/// size, with the rules of `embermesh::ota_image::find_key_block`: exactly one marker, the whole
/// block inside the image.
#[derive(Clone, Debug)]
pub struct KeyScan {
    marker: [u8; MARKER_LEN],
    /// The last bytes fed (up to `MARKER_LEN - 1`), for a marker split between two pieces.
    tail: [u8; MARKER_LEN - 1],
    tail_len: usize,
    count: u32,
    block: [u8; KEY_BLOCK_LEN],
    have: usize,
}

impl KeyScan {
    /// A scan for `marker`.
    pub const fn new(marker: [u8; MARKER_LEN]) -> Self {
        Self {
            marker,
            tail: [0; MARKER_LEN - 1],
            tail_len: 0,
            count: 0,
            block: [0; KEY_BLOCK_LEN],
            have: 0,
        }
    }

    /// A marker ends just before `after`: counts it; the first one's block is collected.
    fn found(&mut self, after: &[u8]) {
        self.count = self.count.saturating_add(1);
        if self.count == 1 {
            self.block[..MARKER_LEN].copy_from_slice(&self.marker);
            let n = after.len().min(KEY_BLOCK_LEN - MARKER_LEN);
            self.block[MARKER_LEN..MARKER_LEN + n].copy_from_slice(&after[..n]);
            self.have = MARKER_LEN + n;
        }
    }

    /// Feeds the next piece of the image.
    pub fn feed(&mut self, data: &[u8]) {
        // The rest of a block whose marker came in an earlier piece.
        if self.count >= 1 && self.have < KEY_BLOCK_LEN {
            let n = data.len().min(KEY_BLOCK_LEN - self.have);
            self.block[self.have..self.have + n].copy_from_slice(&data[..n]);
            self.have += n;
        }
        // Markers that start in the tail and end in this piece.
        for j in 0..self.tail_len {
            let k = self.tail_len - j;
            let rest = MARKER_LEN - k;
            if data.len() >= rest
                && self.tail[j..self.tail_len] == self.marker[..k]
                && data[..rest] == self.marker[k..]
            {
                self.found(&data[rest..]);
            }
        }
        // Markers inside this piece.
        if data.len() >= MARKER_LEN {
            for i in 0..=data.len() - MARKER_LEN {
                if data[i..i + MARKER_LEN] == self.marker {
                    self.found(&data[i + MARKER_LEN..]);
                }
            }
        }
        // Keep the last bytes for the next piece.
        let cap = MARKER_LEN - 1;
        if data.len() >= cap {
            self.tail.copy_from_slice(&data[data.len() - cap..]);
            self.tail_len = cap;
        } else {
            let keep = self.tail_len.min(cap - data.len());
            self.tail
                .copy_within(self.tail_len - keep..self.tail_len, 0);
            self.tail[keep..keep + data.len()].copy_from_slice(data);
            self.tail_len = keep + data.len();
        }
    }

    /// The key and the flavour byte of the one block found.
    ///
    /// # Errors
    ///
    /// [`KeyScanError`].
    pub fn result(&self) -> Result<([u8; 32], u8), KeyScanError> {
        match self.count {
            0 => Err(KeyScanError::Missing),
            1 if self.have < KEY_BLOCK_LEN => Err(KeyScanError::Truncated),
            1 => {
                let mut key = [0u8; 32];
                key.copy_from_slice(&self.block[MARKER_LEN..MARKER_LEN + 32]);
                Ok((key, self.block[KEY_BLOCK_LEN - 1]))
            }
            _ => Err(KeyScanError::Multiple),
        }
    }
}

/// The flavour bytes of the image key block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flavours {
    /// The running image's own flavour.
    pub own: u8,
    /// The release flavour.
    pub release: u8,
    /// The bench flavour.
    pub bench: u8,
}

/// Whether an incoming image's key block is acceptable: any image on a build without a key (a
/// dev build); on a build with key `required`, exactly one block with that key and the release
/// flavour, so an update can neither drop the key (a dev image would then accept unsigned
/// updates), change it, nor turn a release node into a bench one. A bench image (itself built
/// with bench-only features) may also take bench images, with the same key rules.
pub fn image_key_ok(
    found: Result<([u8; 32], u8), KeyScanError>,
    required: Option<&[u8; 32]>,
    fl: Flavours,
) -> bool {
    let flavour_ok = |f: u8| f == fl.release || (fl.own == fl.bench && f == fl.bench);
    match required {
        None => true,
        Some(k) => matches!(found, Ok((key, f)) if key == *k && flavour_ok(f)),
    }
}

// --- the boot selection ------------------------------------------------------------------------

/// The image state in `otadata` (ESP-IDF `esp_ota_img_states_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageState {
    /// Just activated, not yet booted to health.
    New,
    /// Booted once (a bootloader with rollback sets it), not yet confirmed.
    PendingVerify,
    /// Confirmed.
    Valid,
    /// Marked bad.
    Invalid,
    /// Given up by the bootloader.
    Aborted,
    /// No state recorded (a USB flash, a blank `otadata`).
    Undefined,
}

impl ImageState {
    /// Whether the image has still to prove itself.
    pub const fn is_unconfirmed(self) -> bool {
        matches!(self, Self::New | Self::PendingVerify)
    }
}

/// An application slot as `otadata` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotId {
    /// `ota_0`.
    Ota0,
    /// `ota_1`.
    Ota1,
}

/// `otadata`: which slot boots and its image state.
pub trait BootSelect {
    /// The access error.
    type Error;
    /// The selected slot; `None` for a blank `otadata` (the bootloader then boots `ota_0`).
    fn selected(&mut self) -> Result<Option<SlotId>, Self::Error>;
    /// Selects `s`.
    fn select(&mut self, s: SlotId) -> Result<(), Self::Error>;
    /// The selected slot's state ([`ImageState::Undefined`] for a blank `otadata`).
    fn state(&mut self) -> Result<ImageState, Self::Error>;
    /// Sets the selected slot's state.
    fn set_state(&mut self, st: ImageState) -> Result<(), Self::Error>;
}

/// Why a selection failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectError<E> {
    /// `otadata` could not be read or written.
    Io(E),
    /// Read back, `otadata` does not hold what was written.
    Verify,
}

/// Selects `target` with `state`, and reads it back. From a blank `otadata`, `ota_0` is
/// selected first: `OtaUpdater` gives `ota_1` the sequence number 0 from there, which only works
/// by the bootloader's wrap-around.
///
/// # Errors
///
/// [`SelectError`]; `otadata` may then select `target` with the old state.
pub fn select_slot<B: BootSelect>(
    b: &mut B,
    target: SlotId,
    state: ImageState,
) -> Result<(), SelectError<B::Error>> {
    if b.selected().map_err(SelectError::Io)?.is_none() && target == SlotId::Ota1 {
        b.select(SlotId::Ota0).map_err(SelectError::Io)?;
    }
    b.select(target).map_err(SelectError::Io)?;
    b.set_state(state).map_err(SelectError::Io)?;
    let sel = b.selected().map_err(SelectError::Io)?;
    let st = b.state().map_err(SelectError::Io)?;
    if sel != Some(target) || st != state {
        return Err(SelectError::Verify);
    }
    Ok(())
}

/// Why an activation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivateError<E> {
    /// What failed.
    pub cause: SelectError<E>,
    /// `otadata` was pointed back at the running slot (`Valid`).
    pub restored: bool,
}

/// Selects `target` with the state `New`. If that fails half way (say the slot was selected but
/// its state not written, so it could boot with a stale `Valid` and never be reverted), the
/// running slot `booted` is selected again, `Valid`.
///
/// # Errors
///
/// [`ActivateError`].
pub fn activate_slot<B: BootSelect>(
    b: &mut B,
    target: SlotId,
    booted: SlotId,
) -> Result<(), ActivateError<B::Error>> {
    select_slot(b, target, ImageState::New).map_err(|cause| ActivateError {
        cause,
        restored: select_slot(b, booted, ImageState::Valid).is_ok(),
    })
}

/// Whether `otadata` selects the running slot `booted` with an unconfirmed state: the other slot
/// is then the revert target and must not be written.
///
/// # Errors
///
/// The access error.
pub fn running_unconfirmed<B: BootSelect>(b: &mut B, booted: SlotId) -> Result<bool, B::Error> {
    Ok(b.selected()? == Some(booted) && b.state()?.is_unconfirmed())
}

/// Marks the running slot `booted` `Valid` if `otadata` selects it unconfirmed; `true` if it did.
///
/// # Errors
///
/// The access error.
pub fn confirm<B: BootSelect>(b: &mut B, booted: SlotId) -> Result<bool, B::Error> {
    if !running_unconfirmed(b, booted)? {
        return Ok(false);
    }
    b.set_state(ImageState::Valid)?;
    Ok(true)
}

/// What [`boot_check`] does at boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootAction {
    /// Boot on.
    Keep,
    /// Select the other slot and reset.
    Revert,
}

/// The boot decision: revert only an unconfirmed image that `otadata` selects and the chip runs,
/// after [`REVERT_AFTER_UNCLEAN`] unclean boots in a row.
pub const fn boot_action(state: ImageState, selected_is_booted: bool, unclean: u8) -> BootAction {
    if selected_is_booted && state.is_unconfirmed() && unclean >= REVERT_AFTER_UNCLEAN {
        BootAction::Revert
    } else {
        BootAction::Keep
    }
}

/// What [`boot_check`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootCheck {
    /// Nothing to do: boot on.
    Normal,
    /// The new image was reverted: `otadata` now selects the other slot; reset now.
    Reverted,
}

/// What `otadata` held at boot, and what the check did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootReport {
    /// The selected slot (`None`: blank).
    pub selected: Option<SlotId>,
    /// Its state.
    pub state: ImageState,
    /// The outcome.
    pub check: BootCheck,
}

/// The boot check over `otadata`: reverts to `other` (`Valid`) per [`boot_action`].
///
/// # Errors
///
/// [`SelectError`].
pub fn check_boot<B: BootSelect>(
    b: &mut B,
    booted: SlotId,
    other: SlotId,
    unclean: u8,
) -> Result<BootReport, SelectError<B::Error>> {
    let selected = b.selected().map_err(SelectError::Io)?;
    let state = b.state().map_err(SelectError::Io)?;
    let check = match boot_action(state, selected == Some(booted), unclean) {
        BootAction::Keep => BootCheck::Normal,
        BootAction::Revert => {
            select_slot(b, other, ImageState::Valid)?;
            BootCheck::Reverted
        }
    };
    Ok(BootReport {
        selected,
        state,
        check,
    })
}

#[cfg(target_os = "none")]
pub use hw::*;

#[cfg(target_os = "none")]
mod hw {
    use core::cell::Cell;
    use core::sync::atomic::{AtomicBool, Ordering};

    use em_app::storage::FlashFault;
    use embassy_sync::blocking_mutex::Mutex;
    use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
    use embermesh::ota_image::{
        self, FLAVOUR_BENCH, FLAVOUR_RELEASE, HEADER_LEN, HeaderError, KEY_MARKER, KeyPolicy,
        OtaHeader,
    };
    use embermesh::role::RoleKind;
    use esp_bootloader_esp_idf::ota::{Ota, OtaImageState};
    use esp_bootloader_esp_idf::partitions::{AppPartitionSubType, Error as PartError};
    use log::{error, info, warn};
    use sha2::{Digest, Sha256};
    use static_cell::ConstStaticCell;

    use super::{
        ActivateError, BootCheck, BootSelect, Flavours, ImageState, KEY_BLOCK_LEN, KeyScan,
        MARKER_LEN, PREFIX_LEN, REVERT_AFTER_UNCLEAN, SECTOR_LEN, SelectError, SlotId, SlotIo,
        WriteError, Writer, activate_slot, check_boot, confirm, image_fits, image_key_ok,
        running_unconfirmed,
    };
    use crate::board::BoardSpec;
    use crate::chip::boot::FAULT_CONSOLE_AFTER_PANICS;
    use crate::chip::flash::{self, OtaSlots, slot_erase, slot_program, slot_read, with_updater};
    #[cfg(feature = "handheld-ota")]
    pub use crate::pure::handheld_ota::controller::KeyFacts;
    #[cfg(feature = "handheld-ota")]
    use crate::pure::handheld_ota::trust::{SigOutcome, Trust, trust};
    use crate::pure::partition::Part;

    include!(concat!(env!("OUT_DIR"), "/ota_key.rs"));

    /// The key block is the marker, the key the policy uses, and a known flavour, at compile time.
    const _: () = {
        assert!(OTA_KEY_BLOCK_BYTES.len() == KEY_BLOCK_LEN);
        assert!(KEY_BLOCK_LEN == ota_image::KEY_BLOCK_LEN && MARKER_LEN == KEY_MARKER.len());
        let key = match OTA_KEY {
            Some(k) => k,
            None => [0; 32],
        };
        let mut i = 0;
        while i < KEY_MARKER.len() {
            assert!(OTA_KEY_BLOCK_BYTES[i] == KEY_MARKER[i], "key block marker");
            i += 1;
        }
        let mut i = 0;
        while i < 32 {
            assert!(
                OTA_KEY_BLOCK_BYTES[KEY_MARKER.len() + i] == key[i],
                "key block key differs from OTA_KEY"
            );
            i += 1;
        }
        assert!(OTA_KEY_BLOCK_BYTES[KEY_BLOCK_LEN - 1] == OTA_FLAVOUR);
        assert!(OTA_FLAVOUR == FLAVOUR_RELEASE || OTA_FLAVOUR == FLAVOUR_BENCH);
    };
    // The flavour follows the features of this crate, and another crate can turn on the bench
    // extension in `em-app` alone.
    const _: () = assert!(
        !em_app::EXT_PROBE || OTA_FLAVOUR == FLAVOUR_BENCH,
        "the bench extension is compiled in, but the image is not marked as a bench image: turn on \
         the feature `ext-probe` of fw-esp, not the one of em-app"
    );
    const _: () = assert!(REVERT_AFTER_UNCLEAN == FAULT_CONSOLE_AFTER_PANICS);

    /// Why an update was refused or failed.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum OtaError {
        /// No OTA layout: the table check failed, or the chip did not boot from an OTA slot.
        NoOtaLayout,
        /// Another session is open, an image is verified and waiting, or an image was activated
        /// in this run (reboot first).
        Busy,
        /// The image is empty or larger than the inactive slot.
        TooLarge,
        /// The flash failed.
        Flash(FlashFault),
        /// The image read back from the flash does not hash to the header's SHA-256.
        HashMismatch,
        /// `otadata` could not be read or written, or the slot is no longer the inactive one.
        Updater,
        /// OTA is refused on this node (its identity key is the OTA key).
        Refused,
        /// The package header was refused.
        Header(HeaderError),
        /// More body bytes than the image length.
        Overrun,
        /// The body ended before the image length.
        Incomplete,
        /// The body is not an ESP32-S3 app image.
        NotAppImage,
        /// The sector buffer is in use (a temporary condition; a caller answers 503).
        NoBuffer,
        /// The running image is not confirmed yet: the inactive slot holds the image a revert
        /// returns to, so it is not written until the running one has run well.
        Unconfirmed,
        /// The image's key block does not carry this build's OTA key and the release flavour
        /// (it would drop or change the key, or it is a bench image).
        ImageKey,
    }

    impl From<WriteError<FlashFault>> for OtaError {
        fn from(e: WriteError<FlashFault>) -> Self {
            match e {
                WriteError::Overrun => Self::Overrun,
                WriteError::Incomplete => Self::Incomplete,
                WriteError::NotAppImage => Self::NotAppImage,
                WriteError::Io(f) => Self::Flash(f),
            }
        }
    }

    impl From<HeaderError> for OtaError {
        fn from(e: HeaderError) -> Self {
            Self::Header(e)
        }
    }

    impl core::fmt::Display for OtaError {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            match self {
                Self::NoOtaLayout => f.write_str("no OTA partition layout"),
                Self::Busy => f.write_str("update in progress or waiting for a reboot"),
                Self::TooLarge => f.write_str("image too large"),
                Self::Flash(e) => write!(f, "flash error {e:?}"),
                Self::HashMismatch => f.write_str("image hash mismatch"),
                Self::Updater => f.write_str("boot selection failed"),
                Self::Refused => f.write_str("OTA disabled on this node"),
                Self::Header(e) => write!(f, "{e}"),
                Self::Overrun => f.write_str("body longer than the image"),
                Self::Incomplete => f.write_str("body shorter than the image"),
                Self::NotAppImage => f.write_str("not an app image"),
                Self::NoBuffer => f.write_str("no buffer, try again"),
                Self::Unconfirmed => f.write_str("running image not confirmed yet, try later"),
                Self::ImageKey => f.write_str("image key or flavour not accepted"),
            }
        }
    }

    /// A session or an unactivated [`Verified`] holds the slot.
    static BUSY: AtomicBool = AtomicBool::new(false);
    /// [`activate`] was called in this run: the selected slot is not written again before the
    /// reset, whatever the activation's outcome.
    static ACTIVATED: AtomicBool = AtomicBool::new(false);
    /// OTA refused for this run ([`check_identity`]).
    static REFUSED: AtomicBool = AtomicBool::new(false);
    /// The board and role names a package must carry, set by [`init`].
    static TARGET: Mutex<CriticalSectionRawMutex, Cell<Option<(&'static str, &'static str)>>> =
        Mutex::new(Cell::new(None));
    /// The sector buffer, until the first session takes it.
    static BUF_CELL: ConstStaticCell<[u8; SECTOR_LEN]> = ConstStaticCell::new([0; SECTOR_LEN]);
    /// The sector buffer between sessions.
    static BUF_POOL: Mutex<CriticalSectionRawMutex, Cell<Option<&'static mut [u8; SECTOR_LEN]>>> =
        Mutex::new(Cell::new(None));

    fn take_buf() -> Option<&'static mut [u8; SECTOR_LEN]> {
        BUF_POOL.lock(Cell::take).or_else(|| BUF_CELL.try_take())
    }

    fn give_buf(b: &'static mut [u8; SECTOR_LEN]) {
        BUF_POOL.lock(|p| p.set(Some(b)));
    }

    /// The role as `cargo xtask` names it: the role field of a package for this image.
    pub const fn role_name(kind: RoleKind) -> &'static str {
        ota_image::role_name(kind)
    }

    /// The packages this build accepts: signed by [`OTA_KEY`], or any (a dev build, no key).
    pub fn key_policy() -> KeyPolicy {
        match OTA_KEY {
            Some(k) => KeyPolicy::Release(k),
            None => KeyPolicy::DevUnsigned,
        }
    }

    /// The board and role packages must name (from [`init`]), for the handheld's Bluetooth
    /// update service.
    #[cfg(feature = "handheld-ota")]
    pub fn target() -> Option<(&'static str, &'static str)> {
        TARGET.lock(Cell::get)
    }

    /// Records the board and role packages must name, and logs the key policy. Call once at
    /// boot.
    pub fn init(spec: &BoardSpec, kind: RoleKind) {
        // Keeps the key block in the image (the linker drops unreferenced data).
        core::hint::black_box(&OTA_KEY_BLOCK);
        TARGET.lock(|t| t.set(Some((spec.board_name, role_name(kind)))));
        match OTA_KEY {
            Some(_) => info!("OTA: signed updates only"),
            None => warn!("OTA: unsigned updates accepted (dev build)"),
        }
        if OTA_FLAVOUR == FLAVOUR_BENCH {
            warn!("OTA: bench image (built with bench-only features)");
        }
    }

    /// Refuses OTA for this run if the node's identity public key is the OTA key: a node must
    /// never sign with the key that authorises firmware.
    pub fn check_identity(pub_key: &[u8; 32]) {
        if OTA_KEY.as_ref() == Some(pub_key) {
            REFUSED.store(true, Ordering::Relaxed);
            error!("OTA: the node identity key is the OTA key; OTA updates are refused");
        }
    }

    fn refused() -> bool {
        REFUSED.load(Ordering::Relaxed)
    }

    /// Whether an update could be taken now, checked before `start ota` opens a window (on the
    /// access point roles, before the reboot into the OTA mode): the OTA layout is present, OTA
    /// is not refused on this node, no image was activated in this run, and the running image is
    /// confirmed. [`OtaSession::begin`] checks the same again.
    ///
    /// # Errors
    ///
    /// [`OtaError::Refused`], [`OtaError::NoOtaLayout`], [`OtaError::Busy`] (activated),
    /// [`OtaError::Unconfirmed`], [`OtaError::Updater`] / [`OtaError::Flash`] (`otadata`
    /// unreadable).
    pub fn update_possible() -> Result<(), OtaError> {
        if refused() {
            return Err(OtaError::Refused);
        }
        let slots = flash::ota_slots().ok_or(OtaError::NoOtaLayout)?;
        if ACTIVATED.load(Ordering::Acquire) {
            return Err(OtaError::Busy);
        }
        let booted = slot_id(&slots, slots.booted);
        if with_otadata(|s| running_unconfirmed(s, booted))?.map_err(|e| {
            warn!("ota: otadata unreadable: {e:?}");
            OtaError::Updater
        })? {
            return Err(OtaError::Unconfirmed);
        }
        Ok(())
    }

    /// Checks a package header received with `content_len` bytes in all (header and body): the
    /// format, this board and role, the image length against the body and against the inactive
    /// slot (from the table, never the package), and the signature under [`key_policy`]. Nothing
    /// is erased; on `Ok` the caller begins a session with the header's image length.
    ///
    /// # Errors
    ///
    /// [`OtaError::Refused`], [`OtaError::NoOtaLayout`], or [`OtaError::Header`] (a
    /// `content_len` shorter than the header is a length mismatch).
    pub fn check_package_header(
        raw: &[u8; HEADER_LEN],
        content_len: u32,
    ) -> Result<OtaHeader, OtaError> {
        if refused() {
            return Err(OtaError::Refused);
        }
        let slots = flash::ota_slots().ok_or(OtaError::NoOtaLayout)?;
        let (board, role) = TARGET.lock(Cell::get).ok_or(OtaError::NoOtaLayout)?;
        // HEADER_LEN is 160.
        let body_len = content_len
            .checked_sub(HEADER_LEN as u32)
            .ok_or(HeaderError::LengthMismatch)?;
        let h = OtaHeader::parse(raw)?;
        ota_image::check_header(&h, board, role, body_len, slots.inactive.len)?;
        ota_image::check_signature(raw, &h, &key_policy())?;
        Ok(h)
    }

    /// Releases [`BUSY`] when dropped.
    #[derive(Debug)]
    struct Guard;

    impl Guard {
        fn take() -> Option<Self> {
            (!BUSY.swap(true, Ordering::Acquire)).then_some(Self)
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            BUSY.store(false, Ordering::Release);
        }
    }

    /// The inactive slot through the checked flash windows.
    struct Slot;

    #[cfg(not(feature = "ota-timing"))]
    impl SlotIo for Slot {
        type Error = FlashFault;
        fn erase(&mut self, off: u32) -> Result<(), FlashFault> {
            slot_erase(off)
        }
        fn program(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
            slot_program(off, data)
        }
        fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
            slot_read(off, buf)
        }
    }

    /// Bench feature `ota-timing`: the time the session's sector erases and programs take
    /// (each runs with interrupts off). One session at a time, so plain statics, reset by
    /// [`OtaSession::begin`].
    #[cfg(feature = "ota-timing")]
    pub mod timing {
        use core::sync::atomic::{AtomicU32, Ordering};

        use embassy_time::Instant;
        use log::info;

        /// An erase longer than this is logged at once.
        const SLOW_ERASE_US: u32 = 100_000;

        static ERASES: AtomicU32 = AtomicU32::new(0);
        static ERASE_US: AtomicU32 = AtomicU32::new(0);
        static ERASE_MAX_US: AtomicU32 = AtomicU32::new(0);
        static PROGRAMS: AtomicU32 = AtomicU32::new(0);
        static PROGRAM_US: AtomicU32 = AtomicU32::new(0);
        static PROGRAM_MAX_US: AtomicU32 = AtomicU32::new(0);

        /// The flash times so far in this session.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct FlashTimes {
            /// Sector erases.
            pub erases: u32,
            /// Total erase time, microseconds.
            pub erase_us: u32,
            /// Longest single erase, microseconds.
            pub erase_max_us: u32,
            /// Program calls (one per sector, each up to 16 page programs).
            pub programs: u32,
            /// Total program time, microseconds.
            pub program_us: u32,
            /// Longest single program call, microseconds.
            pub program_max_us: u32,
        }

        /// Clears the counters (a new session).
        pub(super) fn reset() {
            for a in [
                &ERASES,
                &ERASE_US,
                &ERASE_MAX_US,
                &PROGRAMS,
                &PROGRAM_US,
                &PROGRAM_MAX_US,
            ] {
                a.store(0, Ordering::Relaxed);
            }
        }

        /// The counters now.
        pub fn snapshot() -> FlashTimes {
            FlashTimes {
                erases: ERASES.load(Ordering::Relaxed),
                erase_us: ERASE_US.load(Ordering::Relaxed),
                erase_max_us: ERASE_MAX_US.load(Ordering::Relaxed),
                programs: PROGRAMS.load(Ordering::Relaxed),
                program_us: PROGRAM_US.load(Ordering::Relaxed),
                program_max_us: PROGRAM_MAX_US.load(Ordering::Relaxed),
            }
        }

        fn us_since(t0: Instant) -> u32 {
            u32::try_from(t0.elapsed().as_micros()).unwrap_or(u32::MAX)
        }

        /// Times `f`, an erase of the sector at `off`; logs it at once when slow.
        pub(super) fn erase<R>(off: u32, f: impl FnOnce() -> R) -> R {
            let t0 = Instant::now();
            let r = f();
            let us = us_since(t0);
            ERASES.fetch_add(1, Ordering::Relaxed);
            ERASE_US.fetch_add(us, Ordering::Relaxed);
            ERASE_MAX_US.fetch_max(us, Ordering::Relaxed);
            if us > SLOW_ERASE_US {
                info!(
                    "ota timing: slow erase at slot offset {off:#x}: {} ms",
                    us / 1000
                );
            }
            r
        }

        /// Times `f`, a program call.
        pub(super) fn program<R>(f: impl FnOnce() -> R) -> R {
            let t0 = Instant::now();
            let r = f();
            let us = us_since(t0);
            PROGRAMS.fetch_add(1, Ordering::Relaxed);
            PROGRAM_US.fetch_add(us, Ordering::Relaxed);
            PROGRAM_MAX_US.fetch_max(us, Ordering::Relaxed);
            r
        }
    }

    /// With `ota-timing`: the erases and programs are timed ([`timing`]).
    #[cfg(feature = "ota-timing")]
    impl SlotIo for Slot {
        type Error = FlashFault;
        fn erase(&mut self, off: u32) -> Result<(), FlashFault> {
            timing::erase(off, || slot_erase(off))
        }
        fn program(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
            timing::program(|| slot_program(off, data))
        }
        fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
            slot_read(off, buf)
        }
    }

    /// The key block marker, read at run time from the image's own key block. `black_box`
    /// makes the compiler treat the static's bytes as unknown, so it reads them from flash and
    /// never emits the marker as a second constant (a packaging tool would then find two blocks).
    /// It is the safe form of a volatile read; the const asserts above pin the bytes.
    fn image_marker() -> [u8; MARKER_LEN] {
        let block: &[u8; KEY_BLOCK_LEN] = core::hint::black_box(&OTA_KEY_BLOCK);
        let mut m = [0u8; MARKER_LEN];
        m.copy_from_slice(&block[..MARKER_LEN]);
        m
    }

    fn prefix_ok(first: &[u8; PREFIX_LEN]) -> bool {
        ota_image::check_app_prefix(first).is_ok()
    }

    /// `otadata` through `OtaUpdater`'s view.
    struct Sel<'a>(Ota<'a, 'static>);

    fn sub(s: SlotId) -> AppPartitionSubType {
        match s {
            SlotId::Ota0 => AppPartitionSubType::Ota0,
            SlotId::Ota1 => AppPartitionSubType::Ota1,
        }
    }

    impl BootSelect for Sel<'_> {
        type Error = PartError;

        fn selected(&mut self) -> Result<Option<SlotId>, PartError> {
            match self.0.current_app_partition()? {
                AppPartitionSubType::Factory => Ok(None),
                AppPartitionSubType::Ota0 => Ok(Some(SlotId::Ota0)),
                AppPartitionSubType::Ota1 => Ok(Some(SlotId::Ota1)),
                _ => Err(PartError::Invalid),
            }
        }

        fn select(&mut self, s: SlotId) -> Result<(), PartError> {
            self.0.set_current_app_partition(sub(s))
        }

        fn state(&mut self) -> Result<ImageState, PartError> {
            match self.0.current_ota_state() {
                Ok(s) => Ok(match s {
                    OtaImageState::New => ImageState::New,
                    OtaImageState::PendingVerify => ImageState::PendingVerify,
                    OtaImageState::Valid => ImageState::Valid,
                    OtaImageState::Invalid => ImageState::Invalid,
                    OtaImageState::Aborted => ImageState::Aborted,
                    OtaImageState::Undefined => ImageState::Undefined,
                }),
                // A blank otadata has no state.
                Err(PartError::InvalidState) => Ok(ImageState::Undefined),
                Err(e) => Err(e),
            }
        }

        fn set_state(&mut self, st: ImageState) -> Result<(), PartError> {
            self.0.set_current_ota_state(match st {
                ImageState::New => OtaImageState::New,
                ImageState::PendingVerify => OtaImageState::PendingVerify,
                ImageState::Valid => OtaImageState::Valid,
                ImageState::Invalid => OtaImageState::Invalid,
                ImageState::Aborted => OtaImageState::Aborted,
                ImageState::Undefined => OtaImageState::Undefined,
            })
        }
    }

    fn slot_id(slots: &OtaSlots, p: Part) -> SlotId {
        if p == slots.parts.ota0 {
            SlotId::Ota0
        } else {
            SlotId::Ota1
        }
    }

    /// Runs `f` on `otadata` (one critical section); an error if it cannot be opened (logged).
    fn with_otadata<R>(f: impl FnOnce(&mut Sel<'_>) -> R) -> Result<R, OtaError> {
        with_updater(|u| u.ota_data().map(|o| f(&mut Sel(o))))
            .map_err(OtaError::Flash)?
            .map_err(|e| {
                warn!("ota: otadata unreadable: {e:?}");
                OtaError::Updater
            })
    }

    /// One update being written into the inactive slot. It holds the session and the static
    /// sector buffer, so it is small (no heap needed). Dropping it (or [`OtaSession::abort`])
    /// before [`OtaSession::finish`] succeeded erases the slot's first sector if the session
    /// erased anything, and frees the session and the buffer.
    #[derive(Debug)]
    pub struct OtaSession {
        /// Always `Some` until the drop.
        writer: Option<Writer<'static>>,
        slot: Part,
        guard: Option<Guard>,
    }

    impl OtaSession {
        /// Starts a session for an image of `image_len` bytes (from a header that passed
        /// [`check_package_header`]). One at a time.
        ///
        /// # Errors
        ///
        /// [`OtaError::Refused`], [`OtaError::Busy`] (another session, a verified image waiting,
        /// or an activation in this run), [`OtaError::NoOtaLayout`], [`OtaError::TooLarge`]
        /// (empty, or larger than the inactive slot), [`OtaError::Unconfirmed`] (the running
        /// image is not confirmed yet), [`OtaError::Updater`] / [`OtaError::Flash`] (`otadata`
        /// unreadable), [`OtaError::NoBuffer`].
        pub fn begin(image_len: u32) -> Result<Self, OtaError> {
            if refused() {
                return Err(OtaError::Refused);
            }
            if ACTIVATED.load(Ordering::Acquire) {
                return Err(OtaError::Busy);
            }
            let slots = flash::ota_slots().ok_or(OtaError::NoOtaLayout)?;
            let guard = Guard::take().ok_or(OtaError::Busy)?;
            if !image_fits(image_len, slots.inactive.len) {
                return Err(OtaError::TooLarge);
            }
            let booted = slot_id(&slots, slots.booted);
            if with_otadata(|s| running_unconfirmed(s, booted))?.map_err(|e| {
                warn!("ota: otadata unreadable: {e:?}");
                OtaError::Updater
            })? {
                warn!("ota: the running image is not confirmed yet; update refused");
                return Err(OtaError::Unconfirmed);
            }
            let buf = take_buf().ok_or(OtaError::NoBuffer)?;
            let writer = match Writer::new(image_len, slots.inactive.len, prefix_ok, buf) {
                Ok(w) => w,
                Err(buf) => {
                    give_buf(buf);
                    return Err(OtaError::TooLarge);
                }
            };
            info!(
                "ota: writing {image_len} bytes into {}",
                slots.inactive.label
            );
            #[cfg(feature = "ota-timing")]
            timing::reset();
            Ok(Self {
                writer: Some(writer),
                slot: slots.inactive,
                guard: Some(guard),
            })
        }

        fn writer(&mut self) -> Result<&mut Writer<'static>, OtaError> {
            self.writer.as_mut().ok_or(OtaError::NoBuffer)
        }

        /// Takes the next body bytes; full sectors are erased and programmed as they fill.
        ///
        /// # Errors
        ///
        /// [`OtaError::Overrun`] (nothing taken), [`OtaError::NotAppImage`],
        /// [`OtaError::Flash`]. Abort the session after an error.
        pub fn write(&mut self, data: &[u8]) -> Result<(), OtaError> {
            Ok(self.writer()?.write(&mut Slot, data)?)
        }

        /// Body bytes taken so far.
        pub fn received(&self) -> u32 {
            self.writer.as_ref().map_or(0, Writer::received)
        }

        /// Whether the image's first bytes passed the app-image check, so
        /// `OtaSession::erase_ahead` (or, on the handheld, [`OtaSession::erase_next`]) may run.
        #[cfg(any(feature = "ota-erase-ahead", feature = "handheld-ota"))]
        pub fn prefix_checked(&self) -> bool {
            self.writer.as_ref().is_some_and(Writer::prefix_checked)
        }

        /// Erases every sector of the image's range not yet written or erased, one sector per
        /// critical section (as the writer does), waiting `gap` between sectors (zero: a plain
        /// yield to the executor) so the radio,
        /// its interrupts and the other tasks run. The body writes after it only program.
        /// Cancel-safe between sectors: dropping the future leaves the session consistent
        /// (sectors erased so far are skipped by later writes; an abort still clears the
        /// first sector). Returns the number of sectors erased.
        ///
        /// # Errors
        ///
        /// [`OtaError::NotAppImage`] before the prefix check passed (nothing erased),
        /// [`OtaError::Flash`]. Abort the session after an error.
        #[cfg(feature = "ota-erase-ahead")]
        pub async fn erase_ahead(&mut self, gap: embassy_time::Duration) -> Result<u32, OtaError> {
            let mut n = 0;
            while self.writer()?.erase_ahead_one(&mut Slot)? {
                n += 1;
                // A zero timer completes without yielding.
                if gap.as_ticks() == 0 {
                    embassy_futures::yield_now().await;
                } else {
                    embassy_time::Timer::after(gap).await;
                }
            }
            Ok(n)
        }

        /// Programs the rest; the verification state for [`OtaSession::verify_sector`].
        fn start_verify(&mut self) -> Result<(Sha256, KeyScan), OtaError> {
            self.writer()?.finish_write(&mut Slot)?;
            Ok((Sha256::new(), KeyScan::new(image_marker())))
        }

        /// Reads back the sector at `off` into the hash and the key scan.
        fn verify_sector(
            &mut self,
            off: u32,
            hasher: &mut Sha256,
            scan: &mut KeyScan,
        ) -> Result<(), OtaError> {
            let data = self.writer()?.read_back(&mut Slot, off)?;
            hasher.update(data);
            scan.feed(data);
            Ok(())
        }

        /// Compares the hash and checks the key block; the [`Verified`] on success.
        fn complete(
            &mut self,
            hasher: Sha256,
            scan: &KeyScan,
            sha256: &[u8; 32],
        ) -> Result<Verified, OtaError> {
            let got: [u8; 32] = hasher.finalize().into();
            if got != *sha256 {
                warn!("ota: image hash mismatch in {}", self.slot.label);
                return Err(OtaError::HashMismatch);
            }
            let fl = Flavours {
                own: OTA_FLAVOUR,
                release: FLAVOUR_RELEASE,
                bench: FLAVOUR_BENCH,
            };
            if !image_key_ok(scan.result(), OTA_KEY.as_ref(), fl) {
                warn!(
                    "ota: image key block refused ({:?})",
                    scan.result().map(|(_, f)| f)
                );
                return Err(OtaError::ImageKey);
            }
            info!(
                "ota: {} bytes verified in {}",
                self.writer()?.image_len(),
                self.slot.label
            );
            Ok(Verified {
                slot: self.slot,
                _guard: self.guard.take(),
            })
        }

        /// Programs the rest, reads exactly the image length back from the flash, compares its
        /// SHA-256 with `sha256` (the signed header's) and, on a build with an OTA key, checks
        /// the image's key block. Yields after each sector. The future holds only the session,
        /// the hash state and the key scan (a few hundred bytes): no need to box it.
        ///
        /// # Errors
        ///
        /// [`OtaError::Incomplete`], [`OtaError::Flash`], [`OtaError::HashMismatch`],
        /// [`OtaError::ImageKey`]; the slot's first sector is then erased.
        pub async fn finish(mut self, sha256: &[u8; 32]) -> Result<Verified, OtaError> {
            let (mut hasher, mut scan) = self.start_verify()?;
            let len = self.writer()?.image_len();
            for off in (0..len).step_by(SECTOR_LEN) {
                self.verify_sector(off, &mut hasher, &mut scan)?;
                embassy_futures::yield_now().await;
            }
            self.complete(hasher, &scan, sha256)
        }

        /// [`OtaSession::finish`] without a future: calls `each_sector` after each sector (to
        /// feed a watchdog or poll something; the caller blocks meanwhile, about 0.3 s per
        /// 440 KB).
        ///
        /// # Errors
        ///
        /// As [`OtaSession::finish`].
        pub fn finish_blocking(
            mut self,
            sha256: &[u8; 32],
            mut each_sector: impl FnMut(),
        ) -> Result<Verified, OtaError> {
            let (mut hasher, mut scan) = self.start_verify()?;
            let len = self.writer()?.image_len();
            for off in (0..len).step_by(SECTOR_LEN) {
                self.verify_sector(off, &mut hasher, &mut scan)?;
                each_sector();
            }
            self.complete(hasher, &scan, sha256)
        }

        /// Ends the session without activating: see the type's documentation.
        pub fn abort(self) {}

        /// The handheld's paced writer: erases the next sector of the image that is neither
        /// written nor erased yet, one critical section, so the caller can space it from the
        /// program that follows. `Ok(false)` when every sector of the image is erased or written.
        ///
        /// # Errors
        ///
        /// [`OtaError::NotAppImage`] before the image's first bytes passed the app-image check
        /// (nothing erased), [`OtaError::Flash`]. Abort the session after an error.
        #[cfg(feature = "handheld-ota")]
        pub fn erase_next(&mut self) -> Result<bool, OtaError> {
            Ok(self.writer()?.erase_ahead_one(&mut Slot)?)
        }

        /// The handheld's [`OtaSession::finish`]: programs the rest, reads the image back, and
        /// compares its SHA-256 with `sha256` (the header's), a hard check; but leaves the key
        /// block to the caller's decision rules instead of refusing it, and reports what the
        /// read-back found in [`KeyFacts`]. Yields after each sector.
        ///
        /// # Errors
        ///
        /// [`OtaError::Incomplete`], [`OtaError::Flash`], [`OtaError::HashMismatch`]; the slot's
        /// first sector is then erased.
        #[cfg(feature = "handheld-ota")]
        pub async fn finish_any(
            mut self,
            sha256: &[u8; 32],
        ) -> Result<(Verified, KeyFacts), OtaError> {
            let (mut hasher, mut scan) = self.start_verify()?;
            let len = self.writer()?.image_len();
            for off in (0..len).step_by(SECTOR_LEN) {
                self.verify_sector(off, &mut hasher, &mut scan)?;
                embassy_futures::yield_now().await;
            }
            let got: [u8; 32] = hasher.finalize().into();
            if got != *sha256 {
                warn!("ota: image hash mismatch in {}", self.slot.label);
                return Err(OtaError::HashMismatch);
            }
            let keys = match scan.result() {
                Ok((key, flavour)) => KeyFacts {
                    has_key: true,
                    same_key: OTA_KEY.as_ref() == Some(&key),
                    release_flavour: flavour == FLAVOUR_RELEASE,
                },
                Err(_) => KeyFacts::default(),
            };
            info!(
                "ota: {len} bytes verified in {} (key block: {}, ours: {}, release: {})",
                self.slot.label, keys.has_key, keys.same_key, keys.release_flavour
            );
            Ok((
                Verified {
                    slot: self.slot,
                    _guard: self.guard.take(),
                },
                keys,
            ))
        }
    }

    impl Drop for OtaSession {
        fn drop(&mut self) {
            let Some(w) = self.writer.take() else {
                return;
            };
            // A verified session gave its guard to `Verified`; the slot holds the good image.
            if self.guard.is_some() && w.touched() {
                if let Err(e) = slot_erase(0) {
                    warn!("ota: aborted, first sector not erased: {e:?}");
                } else {
                    info!("ota: aborted, {} first sector erased", self.slot.label);
                }
            }
            give_buf(w.into_buf());
        }
    }

    /// An image written and verified in the inactive slot, not yet activated. Only
    /// [`OtaSession::finish`] makes one; it keeps the slot busy until [`activate`] or a drop.
    #[derive(Debug)]
    pub struct Verified {
        slot: Part,
        _guard: Option<Guard>,
    }

    /// Points `otadata` at the verified slot with the state `New`: the next reset boots it. The
    /// slot must still be the inactive one, never the running one. From the call on, no session
    /// starts in this run, whatever the outcome. If `otadata` is left half written, the running
    /// slot is selected again (`Valid`).
    ///
    /// # Errors
    ///
    /// [`OtaError::NoOtaLayout`], [`OtaError::Updater`], [`OtaError::Flash`].
    pub fn activate(v: Verified) -> Result<(), OtaError> {
        ACTIVATED.store(true, Ordering::Release);
        let slots = flash::ota_slots().ok_or(OtaError::NoOtaLayout)?;
        if v.slot != slots.inactive || v.slot == slots.booted {
            return Err(OtaError::Updater);
        }
        let target = slot_id(&slots, v.slot);
        let booted = slot_id(&slots, slots.booted);
        let r: Result<(), ActivateError<PartError>> =
            with_otadata(|s| activate_slot(s, target, booted))?;
        if let Err(e) = r {
            error!(
                "ota: activating {} failed: {:?}; running slot reselected: {}",
                v.slot.label, e.cause, e.restored
            );
            return Err(OtaError::Updater);
        }
        info!(
            "ota: {} activated (new), boots at the next reset",
            v.slot.label
        );
        Ok(())
    }

    /// Marks the running image `Valid` if `otadata` selects it with the state `New` or
    /// `PendingVerify`. Does nothing for an image already confirmed, a USB-flashed one
    /// (`otadata` blank or `Undefined`), or when `otadata` selects the other slot (an update
    /// activated but not booted yet).
    ///
    /// # Errors
    ///
    /// [`OtaError::NoOtaLayout`], [`OtaError::Flash`], [`OtaError::Updater`].
    pub fn confirm_running() -> Result<(), OtaError> {
        let slots = flash::ota_slots().ok_or(OtaError::NoOtaLayout)?;
        let booted = slot_id(&slots, slots.booted);
        let done = with_otadata(|s| confirm(s, booted))?.map_err(|e| {
            error!("ota: confirming {} failed: {e:?}", slots.booted.label);
            OtaError::Updater
        })?;
        if done {
            info!("ota: {} confirmed (valid)", slots.booted.label);
        }
        Ok(())
    }

    /// The handheld's header check: as [`check_package_header`] (the format, this board and
    /// role, the lengths against the body and the inactive slot, all hard checks), but a package
    /// that is unsigned or signed by another key is not refused: its [`Trust`] says so, and the
    /// caller's decision rules take it from there. A header whose signature check fails for any
    /// other reason is refused.
    ///
    /// # Errors
    ///
    /// [`OtaError::Refused`], [`OtaError::NoOtaLayout`], [`OtaError::Header`].
    #[cfg(feature = "handheld-ota")]
    pub fn classify_header(
        raw: &[u8; HEADER_LEN],
        content_len: u32,
    ) -> Result<(OtaHeader, Trust), OtaError> {
        if refused() {
            return Err(OtaError::Refused);
        }
        let slots = flash::ota_slots().ok_or(OtaError::NoOtaLayout)?;
        let (board, role) = TARGET.lock(Cell::get).ok_or(OtaError::NoOtaLayout)?;
        // HEADER_LEN is 160.
        let body_len = content_len
            .checked_sub(HEADER_LEN as u32)
            .ok_or(HeaderError::LengthMismatch)?;
        let h = OtaHeader::parse(raw)?;
        ota_image::check_header(&h, board, role, body_len, slots.inactive.len)?;
        let policy = key_policy();
        let sig = ota_image::check_signature(raw, &h, &policy);
        let outcome = match sig {
            Ok(()) => SigOutcome::Accepted,
            Err(HeaderError::Unsigned) => SigOutcome::Unsigned,
            Err(HeaderError::BadSignature) => SigOutcome::BadSignature,
            Err(_) => SigOutcome::Other,
        };
        let has_key = matches!(policy, KeyPolicy::Release(_));
        let unsigned = h.flags & ota_image::FLAG_UNSIGNED != 0;
        match trust(has_key, unsigned, outcome) {
            Some(t) => Ok((h, t)),
            None => Err(OtaError::Header(
                sig.err().unwrap_or(HeaderError::BadSignature),
            )),
        }
    }

    /// Throws a staged, unactivated image away: erases its first sector (so it can never boot)
    /// and makes sure `otadata` selects the running slot. Frees the slot.
    #[cfg(feature = "handheld-ota")]
    pub fn discard_staged(v: Verified) {
        if let Err(e) = slot_erase(0) {
            warn!(
                "ota: staged image in {}: first sector not erased: {e:?}",
                v.slot.label
            );
        } else {
            info!("ota: staged image in {} discarded", v.slot.label);
        }
        if let Err(e) = select_running() {
            warn!("ota: running slot not reselected: {e:?}");
        }
        drop(v);
    }

    /// Undoes an activation in this run: selects the running slot again (`Valid`) and erases
    /// the other slot's first sector. No update starts again before the reset.
    ///
    /// # Errors
    ///
    /// [`OtaError::NoOtaLayout`], [`OtaError::Updater`], [`OtaError::Flash`]; the installed
    /// image may then still be selected.
    #[cfg(feature = "handheld-ota")]
    pub fn unstage_activated() -> Result<(), OtaError> {
        select_running()?;
        if let Err(e) = slot_erase(0) {
            warn!("ota: uninstalled image: first sector not erased: {e:?}");
        }
        info!("ota: installed update undone, the running slot stays selected");
        Ok(())
    }

    /// Selects the running slot (`Valid`) unless `otadata` already does.
    #[cfg(feature = "handheld-ota")]
    fn select_running() -> Result<(), OtaError> {
        let slots = flash::ota_slots().ok_or(OtaError::NoOtaLayout)?;
        let booted = slot_id(&slots, slots.booted);
        with_otadata(|s| match s.selected() {
            Ok(Some(sel)) if sel == booted => Ok(()),
            _ => super::select_slot(s, booted, ImageState::Valid).map_err(|_| ()),
        })?
        .map_err(|()| OtaError::Updater)
    }

    /// The boot check: logs the selected slot and its state, and reverts an unconfirmed image
    /// after `unclean_boots` ([`REVERT_AFTER_UNCLEAN`] or more) unclean boots in a row: the
    /// other slot is selected and marked `Valid`. Call after the flash is installed and before
    /// the fault-console decision; on [`BootCheck::Reverted`] reset at once.
    pub fn boot_check(unclean_boots: u8) -> BootCheck {
        let Some(slots) = flash::ota_slots() else {
            return BootCheck::Normal;
        };
        let booted = slot_id(&slots, slots.booted);
        let other = slot_id(&slots, slots.inactive);
        let r = match with_otadata(|s| check_boot(s, booted, other, unclean_boots)) {
            Ok(r) => r,
            Err(e) => {
                warn!("ota: boot check skipped: {e:?}");
                return BootCheck::Normal;
            }
        };
        match r {
            Ok(rep) => {
                info!(
                    "ota: booted {}, otadata selects {:?} ({:?})",
                    slots.booted.label, rep.selected, rep.state
                );
                if rep.selected.is_some_and(|s| s != booted) {
                    // At boot this means the bootloader fell back from the selected slot; later
                    // in a run it is an update activated but not booted yet.
                    warn!("ota: otadata selects the slot that is not running");
                }
                if rep.check == BootCheck::Reverted {
                    error!(
                        "ota: new image in {} failed {unclean_boots} boots; reverted to {}",
                        slots.booted.label, slots.inactive.label
                    );
                }
                rep.check
            }
            Err(SelectError::Io(e)) => {
                warn!("ota: otadata unreadable: {e:?}");
                BootCheck::Normal
            }
            Err(SelectError::Verify) => {
                error!("ota: revert did not read back");
                BootCheck::Normal
            }
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;
    use crate::pure::partition::{RAK3112_OTA, XIAO_ESP32S3_OTA};
    use sha2::{Digest, Sha256};
    use std::vec;
    use std::vec::Vec;

    /// A slot in RAM that checks the flash rules: erase before program, program only erased
    /// bytes, aligned, inside the slot.
    struct Ram {
        data: Vec<u8>,
        erased: Vec<bool>,
        erases: Vec<u32>,
        fail_at: Option<u32>,
    }

    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    enum Fault {
        Range,
        Misaligned,
        NotErased,
        Injected,
    }

    impl Ram {
        fn new(len: usize) -> Self {
            Self {
                data: vec![0xA5; len],
                erased: vec![false; len / SECTOR_LEN],
                erases: Vec::new(),
                fail_at: None,
            }
        }
    }

    impl SlotIo for Ram {
        type Error = Fault;
        fn erase(&mut self, off: u32) -> Result<(), Fault> {
            if self.fail_at == Some(off) {
                return Err(Fault::Injected);
            }
            let o = off as usize;
            if !o.is_multiple_of(SECTOR_LEN) {
                return Err(Fault::Misaligned);
            }
            if o + SECTOR_LEN > self.data.len() {
                return Err(Fault::Range);
            }
            self.data[o..o + SECTOR_LEN].fill(0xFF);
            self.erased[o / SECTOR_LEN] = true;
            self.erases.push(off);
            Ok(())
        }
        fn program(&mut self, off: u32, d: &[u8]) -> Result<(), Fault> {
            let o = off as usize;
            if !o.is_multiple_of(PROG_ALIGN) || !d.len().is_multiple_of(PROG_ALIGN) {
                return Err(Fault::Misaligned);
            }
            if o + d.len() > self.data.len() {
                return Err(Fault::Range);
            }
            if !self.erased[o / SECTOR_LEN] || (o + d.len() - 1) / SECTOR_LEN != o / SECTOR_LEN {
                return Err(Fault::NotErased);
            }
            self.data[o..o + d.len()].copy_from_slice(d);
            Ok(())
        }
        fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), Fault> {
            let o = off as usize;
            if o + buf.len() > self.data.len() {
                return Err(Fault::Range);
            }
            buf.copy_from_slice(&self.data[o..o + buf.len()]);
            Ok(())
        }
    }

    fn app_prefix(first: &[u8; PREFIX_LEN]) -> bool {
        first[0] == 0xE9 && first[12] == 9 && first[13] == 0
    }

    fn image(len: usize) -> Vec<u8> {
        let mut v: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
        if len >= PREFIX_LEN {
            v[0] = 0xE9;
            v[12] = 9;
            v[13] = 0;
        }
        v
    }

    fn writer<'b>(len: usize, slot: usize, buf: &'b mut [u8; SECTOR_LEN]) -> Writer<'b> {
        Writer::new(len as u32, slot as u32, app_prefix, buf).unwrap()
    }

    /// Writes `img` in `chunk`-byte pieces, finishes, and hashes the read-back.
    fn write_all(io: &mut Ram, img: &[u8], chunk: usize) -> Result<[u8; 32], WriteError<Fault>> {
        let mut buf = [0u8; SECTOR_LEN];
        let mut w = writer(img.len(), io.data.len(), &mut buf);
        for c in img.chunks(chunk) {
            w.write(io, c)?;
        }
        w.finish_write(io)?;
        let mut h = Sha256::new();
        let mut n = 0;
        for off in (0..w.image_len()).step_by(SECTOR_LEN) {
            let b = w.read_back(io, off)?;
            n += b.len();
            h.update(b);
        }
        assert_eq!(n, img.len(), "exactly image_len bytes are hashed");
        Ok(h.finalize().into())
    }

    #[test]
    fn inactive_slot_is_the_other_one() {
        let o = XIAO_ESP32S3_OTA;
        assert_eq!(inactive_slot(&o, o.ota0.offset), Some((o.ota0, o.ota1)));
        assert_eq!(inactive_slot(&o, o.ota1.offset), Some((o.ota1, o.ota0)));
        let r = RAK3112_OTA;
        assert_eq!(inactive_slot(&r, 0x7E_0000), Some((r.ota1, r.ota0)));
    }

    #[test]
    fn inactive_slot_refuses_unknown_or_equal() {
        let o = XIAO_ESP32S3_OTA;
        // A factory app, the table, an unmapped page.
        for off in [0, 0x8000, 0x2_0000, 0x3A_0000] {
            assert_eq!(inactive_slot(&o, off), None, "{off:#x}");
        }
        let same = OtaParts {
            ota1: Part {
                label: "ota_1",
                ..o.ota0
            },
            ..o
        };
        assert_eq!(inactive_slot(&same, o.ota0.offset), None);
    }

    #[test]
    fn writes_and_reads_back_every_length() {
        for len in [
            16,
            17,
            100,
            SECTOR_LEN - 1,
            SECTOR_LEN,
            SECTOR_LEN + 1,
            3 * SECTOR_LEN + 5,
        ] {
            for chunk in [1, 7, 256, 1460, SECTOR_LEN, 10_000] {
                let mut io = Ram::new(8 * SECTOR_LEN);
                let img = image(len);
                let got = write_all(&mut io, &img, chunk).unwrap();
                assert_eq!(got, <[u8; 32]>::from(Sha256::digest(&img)), "len {len}");
                assert_eq!(&io.data[..len], &img[..]);
                // Padding inside the last sector is erased flash; later sectors untouched.
                let end = len.next_multiple_of(SECTOR_LEN);
                assert!(io.data[len..end].iter().all(|&b| b == 0xFF));
                assert!(io.data[end..].iter().all(|&b| b == 0xA5));
                assert_eq!(io.erases.len(), len.div_ceil(SECTOR_LEN));
            }
        }
    }

    #[test]
    fn a_reused_buffer_starts_clean() {
        // The static buffer goes from session to session: stale bytes must never reach the
        // padding of a later image.
        let mut buf = [0x5A; SECTOR_LEN];
        let mut io = Ram::new(2 * SECTOR_LEN);
        let img = image(100);
        let mut w = writer(img.len(), io.data.len(), &mut buf);
        w.write(&mut io, &img).unwrap();
        w.finish_write(&mut io).unwrap();
        assert!(io.data[100..SECTOR_LEN].iter().all(|&b| b == 0xFF));
        // Back to the pool after a read-back left image bytes in it, then a second session.
        let _ = w.read_back(&mut io, 0).unwrap();
        let buf = w.into_buf();
        let mut io = Ram::new(2 * SECTOR_LEN);
        let mut w = Writer::new(20, io.data.len() as u32, app_prefix, buf).unwrap();
        w.write(&mut io, &img[..20]).unwrap();
        w.finish_write(&mut io).unwrap();
        assert!(io.data[20..SECTOR_LEN].iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn image_filling_the_slot_exactly() {
        let mut io = Ram::new(4 * SECTOR_LEN);
        let img = image(4 * SECTOR_LEN);
        assert!(write_all(&mut io, &img, 1000).is_ok());
        assert!(!image_fits(
            4 * SECTOR_LEN as u32 + 1,
            4 * SECTOR_LEN as u32
        ));
    }

    #[test]
    fn empty_or_too_large_image_is_refused_and_the_buffer_returned() {
        assert!(!image_fits(0, 0x1000));
        assert!(!image_fits(0x1001, 0x1000));
        assert!(!image_fits(u32::MAX, 0x1B_C000));
        assert!(image_fits(1, 0x1000));
        let mut buf = [7u8; SECTOR_LEN];
        let back = Writer::new(0x1001, 0x1000, app_prefix, &mut buf).unwrap_err();
        assert_eq!(back[0], 7);
    }

    #[test]
    fn bytes_past_the_image_length_are_refused_whole() {
        let mut io = Ram::new(4 * SECTOR_LEN);
        let img = image(100);
        let mut buf = [0u8; SECTOR_LEN];
        let mut w = writer(100, io.data.len(), &mut buf);
        w.write(&mut io, &img[..90]).unwrap();
        assert_eq!(w.write(&mut io, &[0; 11]), Err(WriteError::Overrun));
        assert_eq!(w.received(), 90);
        w.write(&mut io, &img[90..]).unwrap();
        assert_eq!(w.write(&mut io, &[0]), Err(WriteError::Overrun));
        // A huge length cannot wrap the counter.
        assert_eq!(
            w.write(&mut io, &vec![0; SECTOR_LEN]),
            Err(WriteError::Overrun)
        );
        w.finish_write(&mut io).unwrap();
    }

    #[test]
    fn short_body_is_incomplete() {
        let mut io = Ram::new(4 * SECTOR_LEN);
        let img = image(5000);
        let mut buf = [0u8; SECTOR_LEN];
        let mut w = writer(5000, io.data.len(), &mut buf);
        w.write(&mut io, &img[..4999]).unwrap();
        assert_eq!(w.finish_write(&mut io), Err(WriteError::Incomplete));
    }

    #[test]
    fn not_an_app_image_is_refused_before_any_erase() {
        for chunk in [1, 16, SECTOR_LEN, 3 * SECTOR_LEN] {
            let mut io = Ram::new(4 * SECTOR_LEN);
            let mut img = image(3 * SECTOR_LEN);
            img[0] = 0xEA;
            let mut buf = [0u8; SECTOR_LEN];
            let mut w = writer(img.len(), io.data.len(), &mut buf);
            let r = img.chunks(chunk).try_for_each(|c| w.write(&mut io, c));
            assert_eq!(r, Err(WriteError::NotAppImage), "chunk {chunk}");
            assert!(io.erases.is_empty());
            assert!(!w.touched());
        }
        // An image shorter than the prefix never reaches the flash either.
        let mut io = Ram::new(SECTOR_LEN);
        let mut buf = [0u8; SECTOR_LEN];
        let mut w = writer(8, SECTOR_LEN, &mut buf);
        w.write(&mut io, &[0xE9; 8]).unwrap();
        assert_eq!(w.finish_write(&mut io), Err(WriteError::NotAppImage));
        assert!(io.erases.is_empty());
    }

    /// Writes `img` in `chunk`-byte pieces, erasing ahead as soon as the prefix check passed
    /// and `ahead_after` body bytes are in (at most `ahead_max` sectors); then finishes and
    /// checks the read-back. Every sector of the image must be erased exactly once.
    fn write_erasing_ahead(
        img: &[u8],
        slot: usize,
        chunk: usize,
        ahead_after: usize,
        ahead_max: usize,
    ) -> Ram {
        let mut io = Ram::new(slot);
        let mut buf = [0u8; SECTOR_LEN];
        let mut w = writer(img.len(), slot, &mut buf);
        let mut done = false;
        for c in img.chunks(chunk) {
            w.write(&mut io, c).unwrap();
            if !done && w.prefix_checked() && w.received() as usize >= ahead_after {
                done = true;
                let mut n = 0;
                while n < ahead_max && w.erase_ahead_one(&mut io).unwrap() {
                    n += 1;
                }
            }
        }
        w.finish_write(&mut io).unwrap();
        let mut back = Vec::new();
        for off in (0..w.image_len()).step_by(SECTOR_LEN) {
            back.extend_from_slice(w.read_back(&mut io, off).unwrap());
        }
        assert_eq!(back, img);
        let mut erased = io.erases.clone();
        erased.sort_unstable();
        let want: Vec<u32> = (0..img.len().div_ceil(SECTOR_LEN))
            .map(|i| (i * SECTOR_LEN) as u32)
            .collect();
        assert_eq!(erased, want, "each image sector erased exactly once");
        io
    }

    #[test]
    fn erase_ahead_then_program_only() {
        for len in [
            PREFIX_LEN,
            SECTOR_LEN - 1,
            SECTOR_LEN,
            SECTOR_LEN + 1,
            5 * SECTOR_LEN + 100,
        ] {
            for chunk in [1, 16, 700, SECTOR_LEN, 3 * SECTOR_LEN] {
                let img = image(len);
                let io = write_erasing_ahead(&img, 8 * SECTOR_LEN, chunk, 0, usize::MAX);
                // All erases came first, in order, before any sector was programmed.
                let mut sorted = io.erases.clone();
                sorted.sort_unstable();
                assert_eq!(io.erases, sorted, "len {len} chunk {chunk}");
            }
        }
    }

    #[test]
    fn erase_ahead_mid_stream_and_partial() {
        let img = image(6 * SECTOR_LEN + 7);
        // After two sectors were written the usual way.
        write_erasing_ahead(&img, 8 * SECTOR_LEN, 512, 2 * SECTOR_LEN + 5, usize::MAX);
        // Only some sectors ahead; the writer erases the rest itself.
        for max in [0, 1, 3] {
            write_erasing_ahead(&img, 8 * SECTOR_LEN, 512, 0, max);
        }
        // An image that fills the slot exactly.
        write_erasing_ahead(&image(4 * SECTOR_LEN), 4 * SECTOR_LEN, 1000, 0, usize::MAX);
    }

    #[test]
    fn erase_ahead_reports_the_end() {
        let mut io = Ram::new(4 * SECTOR_LEN);
        let img = image(2 * SECTOR_LEN);
        let mut buf = [0u8; SECTOR_LEN];
        let mut w = writer(img.len(), io.data.len(), &mut buf);
        w.write(&mut io, &img[..PREFIX_LEN]).unwrap();
        assert_eq!(w.erase_ahead_one(&mut io), Ok(true));
        assert_eq!(w.erase_ahead_one(&mut io), Ok(true));
        // Nothing past the image's last sector, however often it is asked.
        assert_eq!(w.erase_ahead_one(&mut io), Ok(false));
        assert_eq!(w.erase_ahead_one(&mut io), Ok(false));
        assert_eq!(io.erases, [0, SECTOR_LEN as u32]);
        assert!(w.touched());
    }

    #[test]
    fn erase_ahead_never_before_the_prefix_check() {
        let mut io = Ram::new(4 * SECTOR_LEN);
        let mut buf = [0u8; SECTOR_LEN];
        let mut w = writer(3 * SECTOR_LEN, io.data.len(), &mut buf);
        // Nothing written yet, then less than the prefix.
        assert_eq!(w.erase_ahead_one(&mut io), Err(WriteError::NotAppImage));
        w.write(&mut io, &image(PREFIX_LEN)[..PREFIX_LEN - 1])
            .unwrap();
        assert!(!w.prefix_checked());
        assert_eq!(w.erase_ahead_one(&mut io), Err(WriteError::NotAppImage));
        assert!(io.erases.is_empty());
        assert!(!w.touched());
        // A prefix that fails the check.
        let mut buf = [0u8; SECTOR_LEN];
        let mut w = writer(3 * SECTOR_LEN, io.data.len(), &mut buf);
        let mut bad = image(PREFIX_LEN);
        bad[0] = 0xEA;
        assert_eq!(w.write(&mut io, &bad), Err(WriteError::NotAppImage));
        assert_eq!(w.erase_ahead_one(&mut io), Err(WriteError::NotAppImage));
        assert!(io.erases.is_empty());
        assert!(!w.touched());
    }

    #[test]
    fn erase_ahead_fault_marks_the_slot_touched() {
        let mut io = Ram::new(4 * SECTOR_LEN);
        io.fail_at = Some(2 * SECTOR_LEN as u32);
        let img = image(3 * SECTOR_LEN);
        let mut buf = [0u8; SECTOR_LEN];
        let mut w = writer(img.len(), io.data.len(), &mut buf);
        w.write(&mut io, &img[..100]).unwrap();
        assert_eq!(w.erase_ahead_one(&mut io), Ok(true));
        assert_eq!(w.erase_ahead_one(&mut io), Ok(true));
        assert_eq!(
            w.erase_ahead_one(&mut io),
            Err(WriteError::Io(Fault::Injected))
        );
        // The session's abort then clears the first sector.
        assert!(w.touched());
        // A fault on the very first erase ahead also counts as touched.
        let mut io = Ram::new(4 * SECTOR_LEN);
        io.fail_at = Some(0);
        let mut buf = [0u8; SECTOR_LEN];
        let mut w = writer(img.len(), io.data.len(), &mut buf);
        w.write(&mut io, &img[..PREFIX_LEN]).unwrap();
        assert_eq!(
            w.erase_ahead_one(&mut io),
            Err(WriteError::Io(Fault::Injected))
        );
        assert!(w.touched());
    }

    #[test]
    fn flash_fault_is_reported() {
        let mut io = Ram::new(4 * SECTOR_LEN);
        io.fail_at = Some(SECTOR_LEN as u32);
        let img = image(3 * SECTOR_LEN);
        assert_eq!(
            write_all(&mut io, &img, 512),
            Err(WriteError::Io(Fault::Injected))
        );
    }

    #[test]
    fn corrupted_flash_changes_the_hash() {
        let mut io = Ram::new(4 * SECTOR_LEN);
        let img = image(2 * SECTOR_LEN + 9);
        let mut buf = [0u8; SECTOR_LEN];
        let mut w = writer(img.len(), io.data.len(), &mut buf);
        w.write(&mut io, &img).unwrap();
        w.finish_write(&mut io).unwrap();
        io.data[SECTOR_LEN + 3] ^= 1;
        let mut h = Sha256::new();
        for off in (0..img.len() as u32).step_by(SECTOR_LEN) {
            h.update(w.read_back(&mut io, off).unwrap());
        }
        assert_ne!(
            <[u8; 32]>::from(h.finalize()),
            <[u8; 32]>::from(Sha256::digest(&img))
        );
        // Reading past the image gives nothing.
        assert!(
            w.read_back(&mut io, 3 * SECTOR_LEN as u32)
                .unwrap()
                .is_empty()
        );
    }

    // --- key scan ---

    const MARKER: [u8; 8] = *b"EMOTAPK1";

    /// The slice rules of `ota_image::find_key_block` (without its flavour check).
    fn reference(img: &[u8]) -> Result<([u8; 32], u8), KeyScanError> {
        let hits: Vec<usize> = img
            .windows(8)
            .enumerate()
            .filter(|(_, w)| *w == MARKER)
            .map(|(i, _)| i)
            .collect();
        match hits.as_slice() {
            [] => Err(KeyScanError::Missing),
            [i] => {
                let b = img
                    .get(*i..*i + KEY_BLOCK_LEN)
                    .ok_or(KeyScanError::Truncated)?;
                let mut k = [0u8; 32];
                k.copy_from_slice(&b[8..40]);
                Ok((k, b[40]))
            }
            _ => Err(KeyScanError::Multiple),
        }
    }

    fn scan(img: &[u8], chunks: &[usize]) -> Result<([u8; 32], u8), KeyScanError> {
        let mut s = KeyScan::new(MARKER);
        let mut rest = img;
        let mut i = 0;
        while !rest.is_empty() {
            let n = chunks[i % chunks.len()].min(rest.len());
            s.feed(&rest[..n]);
            rest = &rest[n..];
            i += 1;
        }
        s.result()
    }

    fn block(key: u8, flavour: u8) -> Vec<u8> {
        let mut b = MARKER.to_vec();
        b.extend([key; 32]);
        b.push(flavour);
        b
    }

    /// A small deterministic generator for the test data.
    fn lcg(seed: &mut u64) -> u64 {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *seed >> 33
    }

    #[test]
    fn key_scan_matches_the_slice_rules_for_any_split() {
        let mut seed = 1u64;
        for case in 0..400 {
            let len = 50 + (lcg(&mut seed) % 600) as usize;
            let mut img: Vec<u8> = (0..len).map(|_| lcg(&mut seed) as u8 & 0x3F).collect();
            // 0, 1 or 2 blocks, some at the very end (truncated).
            for _ in 0..(case % 3) {
                let at = (lcg(&mut seed) as usize) % img.len();
                let b = block(lcg(&mut seed) as u8, (lcg(&mut seed) % 2) as u8);
                let end = (at + b.len()).min(img.len());
                img[at..end].copy_from_slice(&b[..end - at]);
            }
            let want = reference(&img);
            for chunks in [
                vec![1],
                vec![3, 5],
                vec![7],
                vec![8],
                vec![9, 1, 40],
                vec![4096],
            ] {
                assert_eq!(scan(&img, &chunks), want, "case {case} chunks {chunks:?}");
            }
        }
    }

    #[test]
    fn key_scan_edges() {
        assert_eq!(scan(&[0u8; 100], &[10]), Err(KeyScanError::Missing));
        let mut img = vec![0u8; 20];
        img.extend(block(9, 0));
        assert_eq!(scan(&img, &[1]), Ok(([9; 32], 0)));
        img.pop();
        assert_eq!(scan(&img, &[6]), Err(KeyScanError::Truncated));
        let mut two = block(1, 0);
        two.extend(block(1, 0));
        assert_eq!(scan(&two, &[4096]), Err(KeyScanError::Multiple));
        // A marker split at every position across two pieces.
        let mut img = vec![0u8; 10];
        img.extend(block(3, 1));
        img.extend([0u8; 10]);
        for cut in 0..img.len() {
            let mut s = KeyScan::new(MARKER);
            s.feed(&img[..cut]);
            s.feed(&img[cut..]);
            assert_eq!(s.result(), Ok(([3; 32], 1)), "cut {cut}");
        }
    }

    const RELEASE: Flavours = Flavours {
        own: 0,
        release: 0,
        bench: 1,
    };
    const BENCH: Flavours = Flavours { own: 1, ..RELEASE };

    #[test]
    fn image_key_policy() {
        let k = [5u8; 32];
        // A dev build takes any image.
        for fl in [RELEASE, BENCH] {
            assert!(image_key_ok(Err(KeyScanError::Missing), None, fl));
            assert!(image_key_ok(Ok(([0; 32], 1)), None, fl));
        }
        // A release build: its own key, release flavour, exactly one block.
        assert!(image_key_ok(Ok((k, 0)), Some(&k), RELEASE));
        assert!(!image_key_ok(Ok((k, 1)), Some(&k), RELEASE), "bench image");
        // A bench build also takes bench images, with the same key rules.
        assert!(image_key_ok(Ok((k, 0)), Some(&k), BENCH));
        assert!(image_key_ok(Ok((k, 1)), Some(&k), BENCH));
        for fl in [RELEASE, BENCH] {
            assert!(!image_key_ok(Ok((k, 2)), Some(&k), fl), "unknown flavour");
            assert!(
                !image_key_ok(Ok((k, 0xFF)), Some(&k), fl),
                "unknown flavour"
            );
            assert!(!image_key_ok(Ok(([0; 32], 0)), Some(&k), fl), "dev image");
            assert!(
                !image_key_ok(Ok(([0; 32], 1)), Some(&k), fl),
                "dev bench image"
            );
            assert!(!image_key_ok(Ok(([6; 32], 1)), Some(&k), fl), "other key");
            for e in [
                KeyScanError::Missing,
                KeyScanError::Multiple,
                KeyScanError::Truncated,
            ] {
                assert!(!image_key_ok(Err(e), Some(&k), fl), "{e:?}");
            }
        }
    }

    // --- otadata ---

    /// `otadata` in RAM with injectable faults.
    #[derive(Debug, Clone)]
    struct Otadata {
        sel: Option<SlotId>,
        state: ImageState,
        /// Fail the n-th call to `select` / `set_state` (0-based; counted across calls).
        fail_select: Option<usize>,
        fail_state: Option<usize>,
        selects: usize,
        states: usize,
        /// `set_state` "succeeds" but writes nothing (a lost write).
        lose_state: bool,
    }

    impl Otadata {
        fn new(sel: Option<SlotId>, state: ImageState) -> Self {
            Self {
                sel,
                state,
                fail_select: None,
                fail_state: None,
                selects: 0,
                states: 0,
                lose_state: false,
            }
        }
    }

    impl BootSelect for Otadata {
        type Error = &'static str;
        fn selected(&mut self) -> Result<Option<SlotId>, &'static str> {
            Ok(self.sel)
        }
        fn select(&mut self, s: SlotId) -> Result<(), &'static str> {
            let n = self.selects;
            self.selects += 1;
            if self.fail_select == Some(n) {
                return Err("select");
            }
            if self.sel != Some(s) {
                // A new entry keeps whatever state that otadata sector held: model it as stale
                // Valid.
                self.sel = Some(s);
                self.state = ImageState::Valid;
            }
            Ok(())
        }
        fn state(&mut self) -> Result<ImageState, &'static str> {
            Ok(if self.sel.is_none() {
                ImageState::Undefined
            } else {
                self.state
            })
        }
        fn set_state(&mut self, st: ImageState) -> Result<(), &'static str> {
            let n = self.states;
            self.states += 1;
            if self.fail_state == Some(n) {
                return Err("state");
            }
            if self.sel.is_none() {
                return Err("blank");
            }
            if !self.lose_state {
                self.state = st;
            }
            Ok(())
        }
    }

    use SlotId::{Ota0, Ota1};

    #[test]
    fn activate_selects_the_target_new() {
        for booted in [Ota0, Ota1] {
            let target = if booted == Ota0 { Ota1 } else { Ota0 };
            let mut o = Otadata::new(Some(booted), ImageState::Valid);
            assert_eq!(activate_slot(&mut o, target, booted), Ok(()));
            assert_eq!((o.sel, o.state), (Some(target), ImageState::New));
        }
    }

    #[test]
    fn activate_from_blank_otadata_selects_ota_0_first() {
        let mut o = Otadata::new(None, ImageState::Undefined);
        assert_eq!(activate_slot(&mut o, Ota1, Ota0), Ok(()));
        assert_eq!((o.sel, o.state), (Some(Ota1), ImageState::New));
        assert_eq!(o.selects, 2);
    }

    #[test]
    fn partial_activation_reselects_the_running_slot() {
        // The slot is selected but its state write fails: it would boot with a stale Valid.
        let mut o = Otadata::new(Some(Ota0), ImageState::Valid);
        o.fail_state = Some(0);
        let e = activate_slot(&mut o, Ota1, Ota0).unwrap_err();
        assert_eq!(e.cause, SelectError::Io("state"));
        assert!(e.restored);
        assert_eq!((o.sel, o.state), (Some(Ota0), ImageState::Valid));
        // The state write is lost without an error: caught by the read-back.
        let mut o = Otadata::new(Some(Ota0), ImageState::Valid);
        o.lose_state = true;
        let e = activate_slot(&mut o, Ota1, Ota0).unwrap_err();
        assert_eq!(e.cause, SelectError::Verify);
        assert_eq!(o.sel, Some(Ota0));
        // The select itself fails: nothing changed, reselecting the running slot is a no-op.
        let mut o = Otadata::new(Some(Ota0), ImageState::Valid);
        o.fail_select = Some(0);
        let e = activate_slot(&mut o, Ota1, Ota0).unwrap_err();
        assert_eq!(e.cause, SelectError::Io("select"));
        assert!(e.restored);
        assert_eq!((o.sel, o.state), (Some(Ota0), ImageState::Valid));
        // The restore fails too: reported, not hidden.
        let mut o = Otadata::new(Some(Ota0), ImageState::Valid);
        o.fail_state = Some(0);
        o.fail_select = Some(1);
        let e = activate_slot(&mut o, Ota1, Ota0).unwrap_err();
        assert!(!e.restored);
    }

    #[test]
    fn unconfirmed_running_image_blocks_updates() {
        for st in [ImageState::New, ImageState::PendingVerify] {
            let mut o = Otadata::new(Some(Ota1), st);
            assert_eq!(running_unconfirmed(&mut o, Ota1), Ok(true));
            // Selected but not running (the bootloader fell back): the running one is fine.
            assert_eq!(running_unconfirmed(&mut o, Ota0), Ok(false));
        }
        for st in [
            ImageState::Valid,
            ImageState::Undefined,
            ImageState::Invalid,
            ImageState::Aborted,
        ] {
            let mut o = Otadata::new(Some(Ota0), st);
            assert_eq!(running_unconfirmed(&mut o, Ota0), Ok(false), "{st:?}");
        }
        let mut blank = Otadata::new(None, ImageState::New);
        assert_eq!(running_unconfirmed(&mut blank, Ota0), Ok(false));
    }

    #[test]
    fn confirm_marks_only_the_running_unconfirmed_image() {
        let mut o = Otadata::new(Some(Ota1), ImageState::New);
        assert_eq!(confirm(&mut o, Ota1), Ok(true));
        assert_eq!(o.state, ImageState::Valid);
        assert_eq!(confirm(&mut o, Ota1), Ok(false));
        // An activated update waiting for the reset is left alone.
        let mut o = Otadata::new(Some(Ota1), ImageState::New);
        assert_eq!(confirm(&mut o, Ota0), Ok(false));
        assert_eq!(o.state, ImageState::New);
    }

    #[test]
    fn boot_check_reverts_after_two_unclean_boots() {
        let mut o = Otadata::new(Some(Ota1), ImageState::New);
        let r = check_boot(&mut o, Ota1, Ota0, 1).unwrap();
        assert_eq!(r.check, BootCheck::Normal);
        let r = check_boot(&mut o, Ota1, Ota0, 2).unwrap();
        assert_eq!(r.check, BootCheck::Reverted);
        assert_eq!((o.sel, o.state), (Some(Ota0), ImageState::Valid));
        // A failed revert is an error, never a silent "normal".
        let mut o = Otadata::new(Some(Ota1), ImageState::New);
        o.fail_state = Some(0);
        assert_eq!(
            check_boot(&mut o, Ota1, Ota0, 2),
            Err(SelectError::Io("state"))
        );
    }

    /// Starts an image that crashes at every start, as `boot.rs` does it, until the count reaches
    /// `limit`. Returns the counts the image in `ota_1` saw, those the one in `ota_0` saw, and
    /// `otadata`.
    fn crash_loop(state: ImageState, limit: u8) -> (Vec<u8>, Vec<u8>, Otadata) {
        use crate::pure::esp_reset::{ESP32S3_CLASSES, code, reason_bit};
        use crate::pure::panic_mark::{PanicMark, PanicSource};

        let mut o = Otadata::new(Some(Ota1), state);
        let (mut new, mut old) = (Vec::new(), Vec::new());
        let mut marker = None;
        for _ in 0..20 {
            let booted = o.sel.unwrap();
            let other = if booted == Ota0 { Ota1 } else { Ota0 };
            let previous = marker.and_then(PanicMark::decode);
            let reason = reason_bit(code::CPU_SW);
            let unclean = PanicMark::carried_for(ESP32S3_CLASSES, reason, previous);
            if booted == Ota1 { &mut new } else { &mut old }.push(unclean);
            let report = check_boot(&mut o, booted, other, unclean).unwrap();
            if report.check == BootCheck::Reverted {
                // Our own restart: it clears the marker.
                marker = None;
                continue;
            }
            if unclean >= limit {
                break;
            }
            marker = Some(PanicMark::next(PanicSource::Other, unclean).encode());
        }
        (new, old, o)
    }

    #[test]
    fn a_crash_loop_reverts_a_pending_update_and_else_reaches_the_extension_limits() {
        // The limits of an image with an extension.
        let limit = embermesh::extension::crash::FAULT_CONSOLE_AT;
        // A pending update goes back at two, before its extension's limits, and the old image
        // counts from zero, with all its steps ahead.
        for st in [ImageState::New, ImageState::PendingVerify] {
            let (new, old, o) = crash_loop(st, limit);
            assert_eq!(new, [0, 1, 2], "{st:?}");
            assert_eq!(old, [0, 1, 2, 3, 4, 5], "{st:?}");
            assert_eq!((o.sel, o.state), (Some(Ota0), ImageState::Valid));
        }
        // Nothing to go back to: the count goes on to the fault console.
        for st in [ImageState::Valid, ImageState::Undefined] {
            let (new, old, o) = crash_loop(st, limit);
            assert_eq!(new, [0, 1, 2, 3, 4, 5], "{st:?}");
            assert!(old.is_empty());
            assert_eq!((o.sel, o.selects), (Some(Ota1), 0));
        }
    }

    #[test]
    fn boot_reverts_only_an_unconfirmed_running_image_after_two_unclean_boots() {
        use ImageState::*;
        for st in [New, PendingVerify] {
            assert_eq!(boot_action(st, true, 0), BootAction::Keep);
            assert_eq!(boot_action(st, true, 1), BootAction::Keep);
            assert_eq!(boot_action(st, true, 2), BootAction::Revert);
            assert_eq!(boot_action(st, true, u8::MAX), BootAction::Revert);
            // The bootloader already fell back, or an update is waiting: never revert.
            assert_eq!(boot_action(st, false, 5), BootAction::Keep);
        }
        for st in [Valid, Invalid, Aborted, Undefined] {
            assert_eq!(boot_action(st, true, 9), BootAction::Keep, "{st:?}");
        }
    }
}
