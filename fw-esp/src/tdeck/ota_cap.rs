//! The capability the update controller (`crate::handheld::ota`) asks for before it installs,
//! discards or uninstalls an update, opens the web upload window, or changes the update
//! settings: [`UiCap`].
//!
//! Only code in `crate::tdeck` (the UI task and its bridge) can take one, and only once per run.
//! It is neither `Send` nor `Sync`, so it stays on the main thread where the UI runs: it cannot
//! be put in a static or moved to the network thread, and the web page's handlers, the URL
//! fetcher and the Bluetooth code (outside `crate::tdeck`) can never hold one. A decision made
//! on the device is therefore the only way an update is installed.

use core::marker::PhantomData;
use core::sync::atomic::{AtomicBool, Ordering};

/// Proof that the caller is the on-device UI (see the module docs). Not `Clone`, not `Send`,
/// not `Sync`.
#[derive(Debug)]
pub struct UiCap {
    /// Keeps the type `!Send` and `!Sync`, and unconstructible outside this module.
    _not_send: PhantomData<*const ()>,
}

/// A capability was handed out in this run.
static TAKEN: AtomicBool = AtomicBool::new(false);

impl UiCap {
    /// The run's one capability, for the UI task; `None` once it was taken.
    pub(in crate::tdeck) fn take() -> Option<Self> {
        (!TAKEN.swap(true, Ordering::AcqRel)).then_some(Self {
            _not_send: PhantomData,
        })
    }
}
