//! TEST ONLY (feature `hang-test`, never in a shipped image): a repeater console that wedges the
//! mesh loop on `hang` (the 30 s watchdog then resets the chip) or panics on `panic`, to prove
//! the boot-loop detection on hardware (D93).

use embermesh::link::Console;

use crate::pure::test_cmd::{TestCmd, TestCmdScanner};

/// Wraps the real console and acts on the test commands; every byte still passes through.
pub struct HangConsole<C> {
    inner: C,
    scan: TestCmdScanner,
}

impl<C: Console> HangConsole<C> {
    /// Wraps `inner`.
    pub const fn new(inner: C) -> Self {
        Self {
            inner,
            scan: TestCmdScanner::new(),
        }
    }
}

impl<C: Console> Console for HangConsole<C> {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let n = self.inner.read(buf);
        for &b in &buf[..n] {
            match self.scan.feed(b) {
                // Runs inside the mesh loop: it never beats again, and the USB task (same
                // executor) stops too.
                Some(TestCmd::Hang) => loop {
                    core::hint::spin_loop();
                },
                Some(TestCmd::Panic) => panic!("hang-test: deliberate panic"),
                None => {}
            }
        }
        n
    }

    fn write(&mut self, data: &[u8]) {
        self.inner.write(data);
    }
}
