//! T-Deck UI: node contract, retained widgets, screens, font tables, dirty-rect planner and a
//! PNG simulator. `no_std` + `alloc`; std only under `cfg(test)` and the `sim` / `fontgen` features.
#![no_std]

extern crate alloc;
#[cfg(any(test, feature = "sim", feature = "fontgen"))]
extern crate std;

pub mod app;
pub mod canvas;
pub mod dirty;
pub mod font;
#[cfg(feature = "fontgen")]
pub mod fontgen;
pub mod format;
pub mod geom;
pub mod input;
pub mod model;
pub mod paint;
pub mod screens;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
#[cfg(test)]
mod tests;
pub mod text;
pub mod theme;
#[cfg(test)]
mod touch_tests;
pub mod widgets;

pub use app::Ui;
pub use canvas::Canvas;
pub use dirty::{DirtyList, StripPlan};
pub use geom::Rect;
pub use input::{InputEvent, Key, TouchPhase};

/// Pixels per DMA strip the firmware renders at a time (7680 bytes of RGB565).
pub const STRIP_PIXELS: usize = 3840;
