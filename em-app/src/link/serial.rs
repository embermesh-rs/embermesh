//! Transport-agnostic wired link over a byte stream with no line control: a UART
//! behind a USB bridge. It drives the same [`UsbDemux`] and [`UsbSink`] as the USB task and drains
//! [`UsbShared::tx`] and the log ring to the stream.
//!
//! There is no DTR: nothing says that the host closed the port, so the traffic itself
//! changes the session between an app's frames and typed text ([`UsbDemux::without_dtr`]).
//! There is no NAK either: Companion and Raw modes stop reading while the queues lack room, and the
//! driver's own ring then takes the bytes (and loses any beyond it).

use core::sync::atomic::{AtomicU32, Ordering};

use embassy_futures::join::join;
use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Instant, Timer};
use embedded_io_async::{Read, Write};
use embermesh::role::MeshEvent;
use zeroize::Zeroize;

use super::usb::{
    UsbShared, UsbSink, log_routed, raises_on_drain, rx_frames_have_room, rx_has_room,
};
use super::usb_demux::{UsbDemux, UsbMode};
use crate::log::LogRing;
use crate::signals::MESH;

/// Bytes per read and per write.
const CHUNK: usize = 64;
/// How often an idle writer looks at the log ring (it has no wake).
const LOG_POLL_MS: u64 = 20;

/// Read errors seen (framing, overrun): each drops its chunk.
static READ_ERRORS: AtomicU32 = AtomicU32::new(0);
/// Write errors seen: each drops its chunk.
static WRITE_ERRORS: AtomicU32 = AtomicU32::new(0);

/// Read errors counted since boot.
pub fn read_errors() -> u32 {
    READ_ERRORS.load(Ordering::Relaxed)
}

/// Write errors counted since boot.
pub fn write_errors() -> u32 {
    WRITE_ERRORS.load(Ordering::Relaxed)
}

fn now_ms() -> u32 {
    // Truncation is the wrapping millisecond stamp the demux compares.
    Instant::now().as_millis() as u32
}

/// Runs a wired link over a byte stream with no line control: feeds received bytes to a
/// [`UsbDemux`] in `mode` through [`UsbSink`], drains `shared.tx` to `tx`, and drains `log` to
/// `tx` when [`log_routed`] allows (Console: always; Companion: only with `usb-log` and a text
/// session; Raw: never). Never returns.
///
/// An `R::read` error counts and drops the chunk; the demux's frame timeout resynchronises. A
/// `W::write` error drops that chunk. Companion and Raw modes stop reading while the queue they
/// feed lacks room for a full chunk.
///
/// `APPS`: the image has a Companion mode. An image that never passes it says `false` and carries
/// no frame decoder; Companion mode then acts as Console mode.
pub async fn serial_run<const APPS: bool, R, W>(
    rx: R,
    tx: W,
    mode: UsbMode,
    shared: &'static UsbShared,
    log: &'static LogRing,
) -> !
where
    R: Read,
    W: Write,
{
    let (never, _) = join(
        read_task::<APPS, _>(rx, mode, shared),
        write_task(tx, mode, shared, log),
    )
    .await;
    never
}

async fn read_task<const APPS: bool, R: Read>(
    mut rx: R,
    mode: UsbMode,
    shared: &'static UsbShared,
) -> ! {
    let mut demux = UsbDemux::without_dtr(mode);
    let mut sink = UsbSink(shared);
    // The session is open from boot; Console mode's quiet window applies only now.
    demux.on_dtr_rise(now_ms());
    let mut buf = [0u8; CHUNK];
    loop {
        match mode {
            UsbMode::Raw => {
                while !rx_has_room(shared) {
                    shared.rx_drained.wait().await;
                }
            }
            UsbMode::Companion if APPS => {
                while !rx_frames_have_room(shared) {
                    shared.rx_drained.wait().await;
                }
            }
            UsbMode::Console | UsbMode::Companion => {}
        }
        match rx.read(&mut buf).await {
            Ok(n) if APPS => demux.push(now_ms(), &buf[..n.min(CHUNK)], &mut sink),
            Ok(n) => demux.push_console(now_ms(), &buf[..n.min(CHUNK)], &mut sink),
            Err(_) => {
                READ_ERRORS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

async fn write_task<W: Write>(mut tx: W, mode: UsbMode, shared: &UsbShared, log: &LogRing) -> ! {
    let usb_log = cfg!(feature = "usb-log");
    let mut buf = [0u8; CHUNK];
    loop {
        let routed = log_routed(
            mode,
            usb_log,
            shared.link_up.load(Ordering::Acquire),
            shared.text.load(Ordering::Acquire),
        );
        let n = match shared.tx.try_read(&mut buf) {
            Ok(n) if n > 0 => n,
            _ => match if routed { log.drain(&mut buf) } else { 0 } {
                0 if routed => {
                    // Nothing to send now; wake for new bytes or to look at the ring.
                    match select(
                        shared.tx.read(&mut buf),
                        Timer::after(Duration::from_millis(LOG_POLL_MS)),
                    )
                    .await
                    {
                        Either::First(n) => n,
                        Either::Second(()) => continue,
                    }
                }
                0 => shared.tx.read(&mut buf).await,
                n => n,
            },
        };
        let sent = tx.write_all(&buf[..n]).await;
        // Console replies can echo secrets (a password, a key): do not leave the bytes around.
        buf[..n].zeroize();
        match sent {
            Ok(()) => {
                // Best effort: a failed flush loses nothing the next write would not retry.
                let _ = tx.flush().await;
                // Room appeared in the TX pipe: a role holding back output may go on.
                if raises_on_drain(mode) {
                    MESH.raise(MeshEvent::LINK_RX);
                }
            }
            Err(_) => {
                WRITE_ERRORS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use core::cell::{Cell, RefCell};
    use core::future::{Future, poll_fn};
    use core::task::Poll;
    use std::boxed::Box;
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::vec::Vec;

    use embassy_futures::block_on;
    use embassy_futures::yield_now;
    use embassy_time::MockDriver;
    use embedded_io_async::{ErrorKind, ErrorType};
    use embermesh::link::{CompanionLink, Console};

    use super::*;
    use crate::link::usb::{UsbConsole, UsbLink};
    use crate::link::usb_demux::DemuxSink;
    use crate::signals::CLOCK_LOCK;

    type Script = Rc<RefCell<VecDeque<Result<Vec<u8>, ErrorKind>>>>;

    /// A byte source fed by the test; a read with nothing queued stays pending.
    struct MockRx {
        script: Script,
        consumed: Rc<Cell<usize>>,
    }

    impl ErrorType for MockRx {
        type Error = ErrorKind;
    }

    impl Read for MockRx {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
            poll_fn(|cx| {
                let next = self.script.borrow_mut().pop_front();
                match next {
                    Some(Ok(mut chunk)) => {
                        // A chunk larger than the buffer is split, like a driver ring would.
                        let n = chunk.len().min(buf.len());
                        buf[..n].copy_from_slice(&chunk[..n]);
                        if n < chunk.len() {
                            self.script.borrow_mut().push_front(Ok(chunk.split_off(n)));
                        }
                        self.consumed.set(self.consumed.get() + n);
                        Poll::Ready(Ok(n))
                    }
                    Some(Err(e)) => Poll::Ready(Err(e)),
                    None => {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    }
                }
            })
            .await
        }
    }

    /// A byte sink that takes at most 5 bytes per call and can fail the next call.
    struct MockTx {
        out: Rc<RefCell<Vec<u8>>>,
        fail_next: Rc<Cell<bool>>,
    }

    impl ErrorType for MockTx {
        type Error = ErrorKind;
    }

    impl Write for MockTx {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
            if self.fail_next.replace(false) {
                return Err(ErrorKind::Other);
            }
            let n = buf.len().min(5);
            self.out.borrow_mut().extend_from_slice(&buf[..n]);
            Ok(n)
        }

        async fn flush(&mut self) -> Result<(), ErrorKind> {
            Ok(())
        }
    }

    struct Rig {
        shared: &'static UsbShared,
        log: &'static LogRing,
        script: Script,
        consumed: Rc<Cell<usize>>,
        out: Rc<RefCell<Vec<u8>>>,
        fail_next: Rc<Cell<bool>>,
        _g: std::sync::MutexGuard<'static, ()>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                shared: Box::leak(Box::new(UsbShared::new())),
                log: Box::leak(Box::new(LogRing::new())),
                script: Rc::default(),
                consumed: Rc::default(),
                out: Rc::default(),
                fail_next: Rc::default(),
                _g: CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner()),
            }
        }

        fn feed(&self, bytes: &[u8]) {
            self.script.borrow_mut().push_back(Ok(bytes.to_vec()));
        }

        fn run<T>(&self, mode: UsbMode, scenario: impl Future<Output = T>) -> T {
            let run = serial_run::<true, _, _>(
                MockRx {
                    script: self.script.clone(),
                    consumed: self.consumed.clone(),
                },
                MockTx {
                    out: self.out.clone(),
                    fail_next: self.fail_next.clone(),
                },
                mode,
                self.shared,
                self.log,
            );
            match block_on(select(run, scenario)) {
                Either::First(never) => never,
                Either::Second(t) => t,
            }
        }

        fn written(&self) -> Vec<u8> {
            self.out.borrow().clone()
        }
    }

    async fn settle() {
        for _ in 0..200 {
            yield_now().await;
        }
    }

    fn frame(payload: &[u8]) -> Vec<u8> {
        let mut f = std::vec![b'<', payload.len() as u8, 0];
        f.extend_from_slice(payload);
        f
    }

    #[test]
    fn frames_split_across_reads() {
        let r = Rig::new();
        let f = frame(&[0x16, 1, 2, 3, 4]);
        for part in [&f[..1], &f[1..2], &f[2..4], &f[4..7], &f[7..]] {
            r.feed(part);
        }
        let mut link = UsbLink(r.shared);
        r.run(UsbMode::Companion, settle());
        assert_eq!(link.try_recv().as_deref(), Some(&[0x16u8, 1, 2, 3, 4][..]));
        assert_eq!(link.try_recv(), None);
        assert!(link.is_connected());
    }

    #[test]
    fn twenty_frame_burst() {
        let r = Rig::new();
        let mut all = Vec::new();
        for i in 0..20u8 {
            all.extend(frame(&[0x10 + i, i, i, i, i]));
        }
        // 160 bytes in one feed: the mock hands them out in 64-byte reads.
        r.feed(&all);
        let mut link = UsbLink(r.shared);
        r.run(UsbMode::Companion, settle());
        for i in 0..20u8 {
            assert_eq!(
                link.try_recv().as_deref(),
                Some(&[0x10 + i, i, i, i, i][..]),
                "frame {i}"
            );
        }
        assert_eq!(link.try_recv(), None);
    }

    #[test]
    fn full_ring_holds_the_line_until_the_app_drains() {
        let r = Rig::new();
        // Three 100-byte frames: 303 of 512 bytes used, below the room the reader needs.
        let mut sink = UsbSink(r.shared);
        for i in 0..3u8 {
            sink.frame(&[i; 100]);
        }
        assert!(!rx_frames_have_room(r.shared));
        r.feed(&frame(&[0x42, 9]));
        let mut link = UsbLink(r.shared);
        r.run(UsbMode::Companion, async {
            settle().await;
            assert_eq!(r.consumed.get(), 0, "reader must not read into a full ring");
            for i in 0..3u8 {
                assert_eq!(link.try_recv().as_deref(), Some(&[i; 100][..]));
            }
            settle().await;
        });
        assert_eq!(r.consumed.get(), 5);
        assert_eq!(link.try_recv().as_deref(), Some(&[0x42u8, 9][..]));
    }

    #[test]
    fn console_interleaves_replies_and_log_and_honours_the_quiet_window() {
        let r = Rig::new();
        let mut con = UsbConsole(r.shared);
        r.feed(b"early\r"); // inside the 50 ms quiet window: discarded
        r.run(UsbMode::Console, async {
            settle().await;
            let mut b = [0u8; 16];
            assert_eq!(con.read(&mut b), 0, "boot window discards input");
            MockDriver::get().advance(Duration::from_millis(100));
            r.feed(b"ver\r");
            con.write(b"reply 1\r\n");
            r.log.push_line(b"[001.000] INFO t: log one\r\n");
            settle().await;
            // A later log line is found by the poll timer.
            r.log.push_line(b"[002.000] INFO t: log two\r\n");
            con.write(b"reply 2\r\n");
            MockDriver::get().advance(Duration::from_millis(LOG_POLL_MS));
            settle().await;
            let n = con.read(&mut b);
            assert_eq!(&b[..n], b"ver\r");
        });
        let out = r.written();
        let text = core::str::from_utf8(&out).unwrap();
        assert!(
            text.starts_with("reply 1\r\n[001.000] INFO t: log one\r\n"),
            "{text}"
        );
        assert!(text.contains("reply 2\r\n"), "{text}");
        assert!(text.ends_with("[002.000] INFO t: log two\r\n"), "{text}");
        assert!(r.log.is_empty());
    }

    #[test]
    fn raw_mode_passes_bytes_untouched_and_never_writes_log() {
        let r = Rig::new();
        let mut con = UsbConsole(r.shared);
        r.log
            .push_line(b"[001.000] INFO t: must stay in the ring\r\n");
        r.feed(&[0xC0, 0x00, 0xDB, b'<', 0xFF, 0xC0]);
        con.write(&[0xC0, 0x01, 0xC0]);
        let mut got = Vec::new();
        r.run(UsbMode::Raw, async {
            settle().await;
            MockDriver::get().advance(Duration::from_millis(5 * LOG_POLL_MS));
            settle().await;
            let mut b = [0u8; 16];
            let n = con.read(&mut b);
            got.extend_from_slice(&b[..n]);
        });
        assert_eq!(got, [0xC0, 0x00, 0xDB, b'<', 0xFF, 0xC0]);
        assert_eq!(r.written(), [0xC0, 0x01, 0xC0]);
        assert!(!r.log.is_empty(), "the log ring is not drained in Raw mode");
    }

    #[test]
    fn read_error_drops_the_chunk_and_the_stream_goes_on() {
        let r = Rig::new();
        let before = read_errors();
        r.script.borrow_mut().push_back(Err(ErrorKind::InvalidData));
        r.feed(&frame(&[0x16, 7]));
        let mut link = UsbLink(r.shared);
        r.run(UsbMode::Companion, settle());
        assert!(read_errors() > before);
        assert_eq!(link.try_recv().as_deref(), Some(&[0x16u8, 7][..]));
    }

    #[test]
    fn write_error_drops_that_chunk_only() {
        let r = Rig::new();
        let before = write_errors();
        let mut con = UsbConsole(r.shared);
        r.fail_next.set(true);
        r.run(UsbMode::Raw, async {
            con.write(b"lost");
            settle().await;
            con.write(b"kept bytes");
            settle().await;
        });
        assert!(write_errors() > before);
        assert_eq!(r.written(), b"kept bytes");
    }
}
