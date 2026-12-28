//! EmberMesh application composition: the mesh loop around [`embermesh::role::Driver`], wake
//! signals, USB and BLE companion links, the littlefs2 storage router, the bond store, RNG and
//! clock adapters and the logger.
//!
//! Chip-agnostic and host-testable. The firmware crate (`fw-nrf`) supplies the drivers.
//!
//! Platform-independent firmware layer: core, USB, BLE and storage.
//!
//! # Features
//!
//! - `usb`: CDC ACM link (`embassy-usb`); `usb-log` also routes logs to a companion text session.
//! - `ble`: NUS GATT peripheral (`trouble-host`).
//! - `bridge`: the repeater bridge channels and ports, the RS-232 transport task and the ESP-NOW
//!   frame helpers.
//! - `rtt-log`: RTT log sink (dev only).
//! - `frame-hexdump`: dump frames to the log, redacting secret-bearing opcodes (off).
//! - `ui`: the on-device chat UI bridge (`ui_bridge`) over the companion's UI tap; needs a heap.
//! - `sd`: the microSD card side of the UI bridge (`ui_bridge::sd`) for the firmware storage task.
//! - `ext-probe`: the bench extension that tries every hook (`ext_probe`); never shipped.
//! - `lfs-cache`: a two-block read cache under littlefs and fewer scans of the volume, for boards with RAM to spare; needs a heap.

#![no_std]
#![deny(unsafe_code)]

#[cfg(test)]
extern crate std;

/// Serialises the tests that touch the GPS guard's statics (the shared guard and the retained
/// clock's copy of its state), which the test harness would otherwise run in parallel.
#[cfg(test)]
pub(crate) static TEST_STATICS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Takes [`TEST_STATICS`], whether or not a test that held it panicked.
#[cfg(test)]
pub(crate) fn lock_statics() -> std::sync::MutexGuard<'static, ()> {
    TEST_STATICS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
// The UI bridge keeps its history on the heap, the storage read cache its blocks.
#[cfg(any(test, feature = "ui", feature = "lfs-cache"))]
extern crate alloc;

// Dependencies the skeleton does not call yet (later modules use them).
use rand_core as _;

pub mod ble;
#[cfg(feature = "bridge")]
pub mod bridge;
pub mod clock;
#[cfg(any(test, feature = "ext-probe"))]
pub mod ext_probe;
pub mod fault;
pub mod gps;
pub mod link;
pub mod log;
pub mod mesh_task;
pub mod port_radio;
pub mod radio_ctl;
pub mod rng;
pub mod signals;
pub mod storage;
#[cfg(feature = "usb-trace")]
pub mod trace;
#[cfg(any(test, feature = "ui"))]
pub mod ui_bridge;
pub mod uplink;

/// Whether the bench extension of the feature `ext-probe` is compiled in. The firmware checks that
/// such an image is marked as a bench image.
pub const EXT_PROBE: bool = cfg!(feature = "ext-probe");

pub use clock::RetainedSink;
pub use link::MultiLink;
pub use log::LogRing;
pub use mesh_task::{MeshHooks, MeshIo, boot_role, early_boot, run_mesh};
pub use port_radio::{PortRadio, install_port};
pub use radio_ctl::RadioCtlAdapter;
pub use rng::{
    CryptoHwRng, EntropyFault, EntropySource, HwRng, RngCell, TestedRng, entropy_fault,
    set_fault_hook,
};
pub use signals::{
    EmbassyMillis, FIND_LED, FIND_UI, FIND_UNTIL, MESH, MeshSignals, TX_BOARD_CHANGED, TX_LED,
    TX_LED_CHANGED, TX_STARTS, find_left_ms, publish_find,
};
pub use storage::{LfsStore, StoreReport};

/// The raw mutex for state that only thread-mode code touches: the flash bridge, the RNG cell and
/// the radio port. On the Cortex-M devices it is `ThreadModeRawMutex`, which asserts thread mode.
/// Host builds have no thread mode, and embassy-sync offers `ThreadModeRawMutex` only on Cortex-M
/// (not on the ESP32-S3's Xtensa core), so everywhere else it is a critical-section mutex.
#[cfg(all(target_os = "none", target_arch = "arm"))]
pub type ThreadMode = embassy_sync::blocking_mutex::raw::ThreadModeRawMutex;
/// See the Cortex-M definition.
#[cfg(not(all(target_os = "none", target_arch = "arm")))]
pub type ThreadMode = embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;

/// The raw mutex of state shared with interrupts and other executors.
pub type Cs = embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
