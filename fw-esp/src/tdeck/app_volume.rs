//! The volume of apps on the T-Deck: [`crate::pure::app_volume`] with the sound driver
//! ([`super::sound`]), the file `/tdeck_snd` in the internal flash, and the setting on the screen.
//!
//! The file is read at boot ([`load`]). The mesh loop writes it, as it does the firmware's other small
//! files ([`take_file`], [`file_written`]). It is not in `prefs.json`, which other firmware reads too.

use core::cell::RefCell;
use core::sync::atomic::{AtomicU32, Ordering};

use em_app::MESH;
use em_app::mesh_task::PLATFORM_FILE_MAX;
use em_ui::model::{Reason, SetError, SetOutcome, SettingId, SettingState, SettingValue};
use em_ui::setting::{VOLUME_HELD, VOLUME_LOST};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embermesh::role::MeshEvent;
use embermesh::storage::{Storage, StoreError};
use log::warn;

use super::app_shelf;
use super::sound::{self, Level};
use crate::pure::app_volume::{Busy, FILE, Volume};

const PATH: &str = "/tdeck_snd";

/// Shared by the UI task and the mesh loop.
static VOLUME: Mutex<CriticalSectionRawMutex, RefCell<Volume>> =
    Mutex::new(RefCell::new(Volume::new()));

/// Runs `f` on the volume, and gives the driver the level after it.
fn change<T>(f: impl FnOnce(&mut Volume) -> T) -> T {
    let (r, level) = VOLUME.lock(|v| {
        let mut v = v.borrow_mut();
        let r = f(&mut v);
        (r, v.level())
    });
    if sound::level() != level {
        sound::set_level(level);
    }
    r
}

/// Reads the file at boot. One that is missing or not exactly right is the default level.
pub async fn load<S: Storage>(s: &mut S) {
    // One byte more than it has, so that a longer file shows.
    let mut buf = [0; FILE + 1];
    let len = match app_shelf::read(s, PATH, &mut buf).await {
        Ok(n) => n,
        Err(StoreError::NotFound) => 0,
        Err(e) => {
            warn!("sound: the volume is unreadable: {e}");
            0
        }
    };
    change(|v| *v = Volume::load(&buf[..len.min(buf.len())]));
}

/// The mesh loop takes the file if it has to be written (see `MeshHooks::take_platform_file`).
pub fn take_file(buf: &mut [u8; PLATFORM_FILE_MAX]) -> Option<(&'static str, usize)> {
    let file = VOLUME.lock(|v| v.borrow_mut().take_file())?;
    buf[..FILE].copy_from_slice(&file);
    Some((PATH, FILE))
}

/// The mesh loop's write result.
pub fn file_written(ok: bool) {
    change(|v| v.written(ok));
    app_shelf::nudge();
}

/// A factory reset. Call it on the mesh loop's task, before the flash is erased.
pub fn forget() {
    change(Volume::forget);
}

/// The setting on the screen; `None` on a board without a loudspeaker.
pub(super) fn setting() -> Option<SettingState> {
    if !sound::is_there() {
        return None;
    }
    let mut desc = SettingId::AppVolume.base_desc();
    if sound::is_broken() {
        desc.supported = false;
        desc.reason = "Sound is not available now.";
    }
    let level = VOLUME.lock(|v| v.borrow().level());
    Some(SettingState {
        desc,
        value: SettingValue::Int(level as i32),
        pending: None,
    })
}

/// The user has confirmed a level: it is heard at once, and saved.
pub(super) fn set(value: &SettingValue) -> Result<(), SetError> {
    let SettingValue::Int(n) = value else {
        return Err(SetError::Unavailable);
    };
    let level = u8::try_from(*n).ok().and_then(Level::from_number);
    let level = level.ok_or(SetError::Unavailable)?;
    change(|v| v.set(level)).map_err(|Busy| SetError::Busy)?;
    if level != Level::Off {
        sound::sample();
    }
    // One that is saved already has its result.
    app_shelf::nudge();
    MESH.raise(MeshEvent::TIMER);
    Ok(())
}

/// Whether [`take_result`] has something, or [`rev`] moved since the last call.
pub(super) fn has_news() -> bool {
    static SEEN: AtomicU32 = AtomicU32::new(0);
    let rev = rev();
    let moved = SEEN.swap(rev, Ordering::Relaxed) != rev;
    moved || VOLUME.lock(|v| v.borrow().has_result())
}

/// Whether the level of the last [`set`] was saved, once.
pub(super) fn take_result() -> Option<Result<SetOutcome, SetError>> {
    let (ok, holds) = VOLUME.lock(|v| {
        let mut v = v.borrow_mut();
        Some((v.take_result()?, v.holds_unsaved()))
    })?;
    let refused = |why| Err(SetError::Refused(Reason::from_str_lossy(why)));
    Some(match (ok, holds) {
        (true, _) => Ok(SetOutcome::Applied),
        (false, true) => refused(VOLUME_HELD),
        (false, false) => refused(VOLUME_LOST),
    })
}

/// Moves up whenever [`setting`] may have changed.
pub(super) fn rev() -> u32 {
    let rev = VOLUME.lock(|v| v.borrow().rev());
    // Neither of the two ever goes back to false.
    rev.wrapping_add(sound::is_there().into())
        .wrapping_add(sound::is_broken().into())
}
