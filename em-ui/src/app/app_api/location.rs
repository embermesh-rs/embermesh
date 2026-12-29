//! `location.get()`: where the device is, as an app with the permission `location` sees it.
//!
//! The reply is a map: `on` (the receiver is switched on), `fix` (its last solution is a satellite
//! fix), `sats`, and `lat`, `lon` (millionths of a degree) and `age` (whole seconds since that
//! position was measured). The last three are all there or all `nil`.
//!
//! - **The receiver is off:** nothing but `on = false`, `fix = false` and `sats = 0`. Whoever
//!   switches the GPS off does not expect an app to read the last place, though the receiver keeps
//!   it.
//! - **On, no fix yet:** the last position and its age, until a new fix replaces it. Nothing before
//!   the first one.
//! - **No receiver:** [`Status::NotFound`], `nil, "not found"` in the app.
//!
//! The position is exact. It is read from the status the UI already has. The node rebuilds that
//! about once a second, and at once when the receiver is switched on or off or its module is found
//! or lost, so a switch-off shows in the next exchange of the node with the UI, not at the next
//! period. "On" is the receiver's switch as the status holds it, so `gps once` on the console counts
//! as on, as does the switch in Settings. Whether the app may ask at all was decided before a byte of
//! the request was read.
//!
//! The time of the position is a wrapping clock of 32 bits in milliseconds, as the UI's. A position
//! that is newer than the clock the app was served with, by at most [`NEWER_MS`], has age 0.
//! Any other difference is an age: up to 49.7 days minus that minute, after which it wraps and
//! reads as a younger one.

use em_appkit::call::Status;
use em_appkit::value::{Value, Writer};

use super::No;
use crate::model::NodeStatus;

/// How much newer than the clock the position may be and still have age 0, ms. The status is a
/// little older than the call, so the position is never newer by much; anything else is old.
const NEWER_MS: u32 = 60_000;

/// Writes the reply of `location.get` at `now_ms`, the clock the UI was served with.
pub(super) fn write(w: &mut Writer<'_>, s: &NodeStatus, now_ms: u64) -> Result<(), No> {
    let g = s.gps.as_ref().ok_or(Status::NotFound)?;
    let on = g.found && g.on;
    // A solution of a receiver that has been switched off says nothing about now.
    let place = on.then_some(g.position_e6.zip(g.pos_at_ms)).flatten();
    let (lat, lon, age) = match place {
        Some(((lat, lon), at)) => {
            let ms = (now_ms as u32).wrapping_sub(at);
            // Newer than now, by less than a minute: as old as now.
            let ms = if ms > u32::MAX - NEWER_MS { 0 } else { ms };
            (
                Value::Int(lat.into()),
                Value::Int(lon.into()),
                Value::Int((ms / 1000).into()),
            )
        }
        None => (Value::Nil, Value::Nil, Value::Nil),
    };
    let entries = [
        ("on", Value::Bool(on)),
        ("fix", Value::Bool(on && g.fix)),
        ("sats", Value::Int(if on { g.sats } else { 0 }.into())),
        ("lat", lat),
        ("lon", lon),
        ("age", age),
    ];
    w.value(Value::Map(entries.len() as u8))?;
    for (key, value) in entries {
        w.key(key.as_bytes())?;
        w.value(value)?;
    }
    Ok(())
}
