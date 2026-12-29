//! T-Deck UI, the "COARSE UI": a home of six tiles (Chats, Contacts, Apps / Radio, Storage,
//! Settings, whose hotkeys spell C-O-A-R-S-E) over a strip of recent traffic with quick reply,
//! plus the node contract, retained widgets, screens, font tables, the boot splash logo, a
//! dirty-rect planner and a PNG simulator. `no_std` + `alloc`; std only under `cfg(test)` and the
//! `sim` / `fontgen` / `logogen` features.
#![no_std]

extern crate alloc;
#[cfg(any(test, feature = "sim", feature = "fontgen", feature = "logogen"))]
extern crate std;

pub mod app;
#[cfg(test)]
mod app_page_tests;
#[cfg(test)]
mod apps_tests;
pub mod canvas;
pub mod dirty;
#[cfg(test)]
mod files_tests;
pub mod font;
#[cfg(feature = "fontgen")]
pub mod fontgen;
pub mod format;
pub mod geom;
pub mod input;
pub mod logo;
#[cfg(feature = "logogen")]
pub mod logogen;
pub mod model;
#[cfg(test)]
mod msgdetail_tests;
pub mod paint;
#[cfg(test)]
mod polish_tests;
pub mod presets;
pub mod qr;
pub mod screens;
#[cfg(all(test, feature = "apps"))]
mod sendpage_tests;
pub mod setting;
#[cfg(test)]
mod settings_tests;
#[cfg(test)]
mod shade_tests;
#[cfg(all(test, feature = "apps"))]
mod shelf_back_tests;
#[cfg(all(test, feature = "apps"))]
mod shelf_tests;
#[cfg(any(test, feature = "shot"))]
pub mod shot;
#[cfg(test)]
mod shot_tests;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
#[cfg(any(test, feature = "sim"))]
pub mod sim_app;
#[cfg(any(test, feature = "sim"))]
pub mod sim_fw;
#[cfg(all(feature = "apps", any(test, feature = "sim")))]
pub mod sim_send;
#[cfg(all(feature = "apps", any(test, feature = "sim")))]
pub mod sim_shelf;
#[cfg(test)]
mod storage_tests;
#[cfg(test)]
mod tests;
pub mod text;
pub mod theme;
#[cfg(test)]
mod touch_tests;
pub mod tz;
#[cfg(test)]
mod tz_ui_tests;
pub mod update;
pub mod update_node;
#[cfg(test)]
mod update_tests;
pub mod widgets;

pub use app::Ui;
pub use canvas::Canvas;
pub use dirty::{DirtyList, StripPlan};
pub use geom::Rect;
pub use input::{InputEvent, Key, TouchPhase};

/// Pixels per DMA strip the firmware renders at a time (7680 bytes of RGB565).
pub const STRIP_PIXELS: usize = 3840;
