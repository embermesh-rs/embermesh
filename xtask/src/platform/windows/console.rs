//! The end of the console session: the window is closed.
//!
//! Only that is relied on. A logoff or a shutdown has events of its own, but Windows may end an
//! interactive console program without sending them; they are handled the same way if they come.

use std::io;
use std::sync::OnceLock;

use windows_sys::Win32::System::Console::{
    CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
};
use windows_sys::core::BOOL;

/// What [`handler`] runs.
static CLEANUP: OnceLock<fn()> = OnceLock::new();

/// Runs the cleanup for the events after which Windows ends the process, on the thread Windows
/// made for the event: the process ends when this returns. Ctrl-C and Ctrl-Break are left to the
/// handlers that were there before.
unsafe extern "system" fn handler(event: u32) -> BOOL {
    if !matches!(
        event,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        return 0;
    }
    if let Some(cleanup) = CLEANUP.get() {
        cleanup();
    }
    1
}

/// Runs `cleanup` when the console window is closed, before the process ends. Windows asks the newest handler
/// first, so this goes after any other handler that takes these events.
///
/// # Errors
///
/// Windows does not take the handler, or there is one already.
pub fn on_session_end(cleanup: fn()) -> io::Result<()> {
    CLEANUP
        .set(cleanup)
        .map_err(|_| io::Error::from(io::ErrorKind::AlreadyExists))?;
    // SAFETY: `handler` has the type Windows calls, and lives as long as the process.
    if unsafe { SetConsoleCtrlHandler(Some(handler), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};

    #[test]
    fn the_cleanup_has_run_when_the_handler_returns() {
        static RUNS: AtomicU32 = AtomicU32::new(0);
        on_session_end(|| {
            RUNS.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        assert!(on_session_end(|| ()).is_err(), "only once");
        // SAFETY: the handler takes any event number and touches nothing but the statics.
        let send = |event| unsafe { handler(event) };
        for (n, event) in [CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT]
            .into_iter()
            .enumerate()
        {
            assert_eq!(send(event), 1, "taken, so no older handler runs");
            assert_eq!(RUNS.load(Ordering::SeqCst), n as u32 + 1);
        }
        // The Ctrl-C handler takes these.
        assert_eq!((send(CTRL_C_EVENT), send(CTRL_BREAK_EVENT)), (0, 0));
        assert_eq!(RUNS.load(Ordering::SeqCst), 3);
    }
}
