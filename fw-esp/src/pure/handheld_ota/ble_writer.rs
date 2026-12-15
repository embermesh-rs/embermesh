//! The Bluetooth upload's writer steps (the writer task runs them): a CHECK or a BEGIN taken from
//! the [`Port`], then the session's image from the ring into the update, until the session ends.
//! The hardware is behind [`Hw`]: the port's lock with the ring, the header check, the update
//! controller's session and the notifications.
//!
//! The order the steps keep:
//!
//! - A BEGIN gets its ring before the update starts: a heap with no room refuses the start
//!   ([`Reason::Busy`]) and counts as no failed session. A start the update refuses frees the
//!   ring again; a link that went while the update started ends that session at once
//!   ([`Reason::LinkLost`]).
//! - Each pump first sends the once-a-second STATE when it is due, then ends a session the user
//!   cancelled on the device, then one the port ended (a violation, the link, a limit), and only
//!   then writes what the ring holds; a write that fails ends the session with its reason. The
//!   whole image written and taken, the update finishes (read back and checked).
//! - Every end frees the ring, reads again whether an update could be taken, and notifies.

use core::future::Future;

use super::ble::{Job, JobKind, PeerKey, Port};
use super::controller::PackageInfo;
use super::json::Reason;

/// How often STATE is notified while a session runs, ms.
pub const TICK_MS: u64 = 1000;

/// What the writer needs of the device.
pub trait Hw {
    /// A running update session.
    type Up;

    /// Milliseconds since boot.
    fn now_ms(&self) -> u64;
    /// Runs `f` on the port and the ring (when there is one), under the port's lock.
    fn with_port<R>(&self, f: impl FnOnce(&mut Port, Option<&mut [u8]>) -> R) -> R;
    /// Allocates the session's ring; `false` when the heap has no room.
    fn alloc_ring(&self) -> bool;
    /// Frees the ring.
    fn free_ring(&self);
    /// Checks `job`'s header (nothing is written).
    ///
    /// # Errors
    ///
    /// Why the package would be refused.
    fn check(&self, job: &Job) -> Result<PackageInfo, Reason>;
    /// Starts the update for `job`, from the bond `peer`: the gate, the header, the flash.
    ///
    /// # Errors
    ///
    /// Why it was refused (nothing started).
    fn begin(&self, job: &Job, peer: PeerKey) -> Result<Self::Up, Reason>;
    /// The session's id.
    fn id(&self, up: &Self::Up) -> u32;
    /// The session's image length.
    fn image_len(&self, up: &Self::Up) -> u32;
    /// Whether the session may go on (not cancelled on the device).
    fn may_continue(&self, up: &Self::Up) -> bool;
    /// Writes image bytes.
    fn write(&self, up: &mut Self::Up, b: &[u8]) -> impl Future<Output = Result<(), Reason>>;
    /// Finishes the session (read back and checked; the image then waits for the user).
    fn finish(&self, up: Self::Up) -> impl Future<Output = Result<(), Reason>>;
    /// Ends the session as failed with `r`.
    fn abort(&self, up: Self::Up, r: Reason);
    /// Reads again whether an update could be taken.
    fn refresh_possible(&self);
    /// A STATUS notification is due; `tick` for the periodic STATE.
    fn notify(&self, tick: bool);
}

/// The writer's own state: the running session and when STATE was last ticked.
#[derive(Debug)]
pub struct Writer<U> {
    up: Option<U>,
    last_tick: u64,
}

impl<U> Default for Writer<U> {
    fn default() -> Self {
        Self::new()
    }
}

impl<U> Writer<U> {
    /// No session.
    pub const fn new() -> Self {
        Self {
            up: None,
            last_tick: 0,
        }
    }

    /// Whether a session runs.
    pub const fn running(&self) -> bool {
        self.up.is_some()
    }

    /// Does `job` (a CHECK or a BEGIN), and tells the link.
    pub fn job<H: Hw<Up = U>>(&mut self, hw: &H, job: &Job) {
        match job.kind {
            JobKind::Check => {
                let v = hw.check(job);
                hw.with_port(|p, _| p.check_done(job, v));
            }
            JobKind::Begin => {
                if let Err(why) = self.begin(hw, job) {
                    hw.with_port(|p, _| p.begin_refused(job, why));
                }
            }
        }
        hw.notify(false);
    }

    fn begin<H: Hw<Up = U>>(&mut self, hw: &H, job: &Job) -> Result<(), Reason> {
        // A link without a stored bond: the gate refuses it.
        let peer = job.peer.ok_or(Reason::NotBonded)?;
        if self.up.is_some() {
            return Err(Reason::Busy);
        }
        // The ring first: a full heap is no failed session.
        if !hw.alloc_ring() {
            return Err(Reason::Busy);
        }
        let up = match hw.begin(job, peer) {
            Ok(up) => up,
            Err(r) => {
                hw.free_ring();
                return Err(r);
            }
        };
        let (id, len, now) = (hw.id(&up), hw.image_len(&up), hw.now_ms());
        if hw.with_port(|p, _| p.begin_done(job, id, len, now)) {
            self.up = Some(up);
            self.last_tick = now;
        } else {
            // The link went meanwhile: nobody is told.
            hw.abort(up, Reason::LinkLost);
            hw.free_ring();
        }
        Ok(())
    }

    /// Moves what the ring holds into the update, and ends the session when it must (see the
    /// module docs for the order). `buf` is the bounce buffer the flash writes come from.
    pub async fn pump<H: Hw<Up = U>>(&mut self, hw: &H, buf: &mut [u8]) {
        loop {
            let Some(up) = self.up.as_mut() else {
                return;
            };
            let now = hw.now_ms();
            if now.saturating_sub(self.last_tick) >= TICK_MS {
                self.last_tick = now;
                hw.notify(true);
            }
            if !hw.may_continue(up) {
                self.end(hw, Reason::Cancelled);
                return;
            }
            let (abort, n, complete) = hw.with_port(|port, ring| {
                if let Some(r) = port.tick(now) {
                    return (Some(r), 0, false);
                }
                let n = ring.map_or(0, |r| port.take(r, buf));
                let complete = port
                    .session()
                    .is_some_and(|s| s.taken == s.image_len && s.received == s.image_len);
                (None, n, complete)
            });
            if let Some(r) = abort {
                self.end(hw, r);
                return;
            }
            if n > 0 {
                if let Err(r) = hw.write(up, &buf[..n]).await {
                    self.end(hw, r);
                    return;
                }
                hw.notify(false);
                continue;
            }
            if complete && let Some(up) = self.up.take() {
                // A failed finish has ended the session with its reason.
                let _ = hw.finish(up).await;
                end_session(hw);
            }
            return;
        }
    }

    /// Ends the running session as failed with `r`.
    fn end<H: Hw<Up = U>>(&mut self, hw: &H, r: Reason) {
        if let Some(up) = self.up.take() {
            hw.abort(up, r);
        }
        end_session(hw);
    }
}

/// The session ended: the port forgets it, the ring goes, whether an update could be taken is
/// read again, and the link is told.
pub fn end_session<H: Hw>(hw: &H) {
    hw.with_port(|p, _| p.session_ended());
    hw.free_ring();
    hw.refresh_possible();
    hw.notify(false);
}

#[cfg(test)]
mod tests {
    use super::super::ble::{HEADER_LEN, Notice, RING_LEN};
    use super::super::trust::Trust;
    use super::*;
    use core::cell::{Cell, RefCell};
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};
    use heapless::String;
    use std::vec::Vec;

    const A: u32 = 4;
    const PEER: PeerKey = [1, 2, 3, 4, 5, 6, 0xc0];

    /// What the fake device saw.
    #[derive(Debug, Default)]
    struct Fake {
        port: RefCell<Port>,
        ring: RefCell<Option<Vec<u8>>>,
        now: Cell<u64>,
        heap_full: Cell<bool>,
        refuse: Cell<Option<Reason>>,
        cancelled: Cell<bool>,
        write_fails: Cell<Option<Reason>>,
        /// Image bytes written.
        written: RefCell<Vec<u8>>,
        begun: Cell<u32>,
        aborted: RefCell<Vec<Reason>>,
        finished: Cell<u32>,
        refreshed: Cell<u32>,
        notified: Cell<u32>,
        ticks: Cell<u32>,
        /// The link goes while the update starts.
        link_goes: Cell<bool>,
    }

    /// The fake session: its id and length.
    #[derive(Debug)]
    struct Up(u32, u32);

    impl Hw for Fake {
        type Up = Up;

        fn now_ms(&self) -> u64 {
            self.now.get()
        }

        fn with_port<R>(&self, f: impl FnOnce(&mut Port, Option<&mut [u8]>) -> R) -> R {
            let mut ring = self.ring.borrow_mut();
            f(&mut self.port.borrow_mut(), ring.as_deref_mut())
        }

        fn alloc_ring(&self) -> bool {
            if self.heap_full.get() {
                return false;
            }
            *self.ring.borrow_mut() = Some(std::vec![0; RING_LEN]);
            true
        }

        fn free_ring(&self) {
            *self.ring.borrow_mut() = None;
        }

        fn check(&self, _job: &Job) -> Result<PackageInfo, Reason> {
            self.refuse.get().map_or_else(|| Ok(info()), Err)
        }

        fn begin(&self, _job: &Job, peer: PeerKey) -> Result<Up, Reason> {
            assert_eq!(peer, PEER);
            assert!(self.ring.borrow().is_some(), "the ring comes first");
            if let Some(r) = self.refuse.get() {
                return Err(r);
            }
            self.begun.set(self.begun.get() + 1);
            if self.link_goes.get() {
                self.port.borrow_mut().link_down(A);
            }
            Ok(Up(9, 3000))
        }

        fn id(&self, up: &Up) -> u32 {
            up.0
        }

        fn image_len(&self, up: &Up) -> u32 {
            up.1
        }

        fn may_continue(&self, _up: &Up) -> bool {
            !self.cancelled.get()
        }

        async fn write(&self, _up: &mut Up, b: &[u8]) -> Result<(), Reason> {
            if let Some(r) = self.write_fails.get() {
                return Err(r);
            }
            self.written.borrow_mut().extend_from_slice(b);
            Ok(())
        }

        async fn finish(&self, _up: Up) -> Result<(), Reason> {
            self.finished.set(self.finished.get() + 1);
            Ok(())
        }

        fn abort(&self, _up: Up, r: Reason) {
            self.aborted.borrow_mut().push(r);
        }

        fn refresh_possible(&self) {
            self.refreshed.set(self.refreshed.get() + 1);
        }

        fn notify(&self, tick: bool) {
            if tick {
                self.ticks.set(self.ticks.get() + 1);
            } else {
                self.notified.set(self.notified.get() + 1);
            }
        }
    }

    fn info() -> PackageInfo {
        PackageInfo {
            version: String::try_from("1.19.0.9").unwrap(),
            trust: Trust::Signed,
            image_len: 3000,
            sha256: [3; 32],
            newer: None,
        }
    }

    /// Runs a future that never waits (the fake's writes are immediate).
    fn run<F: Future>(f: F) -> F::Output {
        let mut f = pin!(f);
        let mut cx = Context::from_waker(Waker::noop());
        match f.as_mut().poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("the fake never waits"),
        }
    }

    /// A job of `kind` from link A, taken off the port.
    fn job(hw: &Fake, kind: JobKind, peer: Option<PeerKey>) -> Job {
        hw.with_port(|p, _| {
            let h = [7u8; HEADER_LEN];
            p.header_put(A, 0, &h).unwrap();
            assert_eq!(p.request(A, peer, kind, 3160, 0), Ok(true));
            p.take_job().unwrap()
        })
    }

    /// A writer with session 9 (3000 bytes) running on link A.
    fn running(hw: &Fake) -> Writer<Up> {
        let mut w = Writer::new();
        let j = job(hw, JobKind::Begin, Some(PEER));
        w.job(hw, &j);
        assert!(w.running());
        w
    }

    /// Sends `n` image bytes from link A at the port's offset.
    fn send(hw: &Fake, n: usize) {
        hw.with_port(|p, ring| {
            let at = p.session().unwrap().received;
            let ring = ring.unwrap();
            let b: Vec<u8> = (0..n).map(|i| (at as usize + i) as u8).collect();
            for c in b.chunks(200) {
                let off = p.session().unwrap().received;
                p.data(A, off, c, 240, ring, 0);
            }
        });
    }

    #[test]
    fn a_check_answers_the_link() {
        let hw = Fake::default();
        let mut w = Writer::new();
        let j = job(&hw, JobKind::Check, Some(PEER));
        w.job(&hw, &j);
        assert_eq!(
            hw.with_port(|p, _| p.take_notice(A)),
            Some(Notice::Check(Ok(info())))
        );
        assert!(!w.running());
        assert!(hw.ring.borrow().is_none(), "a CHECK takes no ring");
        assert_eq!(hw.notified.get(), 1);
    }

    #[test]
    fn a_full_heap_refuses_the_start_before_the_update_sees_it() {
        let hw = Fake::default();
        hw.heap_full.set(true);
        let mut w = Writer::new();
        let j = job(&hw, JobKind::Begin, Some(PEER));
        w.job(&hw, &j);
        assert!(!w.running());
        assert_eq!(hw.begun.get(), 0, "the update never started");
        assert!(hw.aborted.borrow().is_empty(), "no failed session");
        assert_eq!(
            hw.with_port(|p, _| p.take_notice(A)),
            Some(Notice::Refused(Reason::Busy))
        );
    }

    #[test]
    fn a_refused_start_frees_the_ring() {
        let hw = Fake::default();
        hw.refuse.set(Some(Reason::NotTrusted));
        let mut w = Writer::new();
        let j = job(&hw, JobKind::Begin, Some(PEER));
        w.job(&hw, &j);
        assert!(!w.running());
        assert!(hw.ring.borrow().is_none());
        assert_eq!(
            hw.with_port(|p, _| p.take_notice(A)),
            Some(Notice::Refused(Reason::NotTrusted))
        );
        // A link with no stored bond never reaches the update.
        let hw = Fake::default();
        let j = job(&hw, JobKind::Begin, None);
        Writer::new().job(&hw, &j);
        assert_eq!(hw.begun.get(), 0);
        assert!(hw.ring.borrow().is_none());
        assert_eq!(
            hw.with_port(|p, _| p.take_notice(A)),
            Some(Notice::Refused(Reason::NotBonded))
        );
        // Nor does a second start while one runs.
        let hw = Fake::default();
        let mut w = running(&hw);
        let j = hw.with_port(|p, _| {
            p.link_down(A);
            p.header_put(A + 1, 0, &[1; HEADER_LEN]).unwrap();
            p.request(A + 1, Some(PEER), JobKind::Begin, 3160, 0)
                .unwrap();
            p.take_job().unwrap()
        });
        w.job(&hw, &j);
        assert_eq!(hw.begun.get(), 1);
        assert_eq!(
            hw.with_port(|p, _| p.take_notice(A + 1)),
            Some(Notice::Refused(Reason::Busy))
        );
    }

    #[test]
    fn a_link_lost_during_the_start_ends_that_session() {
        let hw = Fake::default();
        hw.link_goes.set(true);
        let mut w = Writer::new();
        let j = job(&hw, JobKind::Begin, Some(PEER));
        w.job(&hw, &j);
        assert!(!w.running());
        assert_eq!(hw.begun.get(), 1);
        assert_eq!(hw.aborted.borrow().as_slice(), &[Reason::LinkLost]);
        assert!(hw.ring.borrow().is_none());
        assert!(hw.with_port(|p, _| p.session().is_none()));
    }

    #[test]
    fn the_image_goes_through_and_the_session_ends() {
        let hw = Fake::default();
        let mut w = running(&hw);
        let mut buf = [0u8; 1024];
        send(&hw, 3000);
        run(w.pump(&hw, &mut buf));
        assert_eq!(hw.written.borrow().len(), 3000);
        assert_eq!(hw.written.borrow()[2999], (2999 % 256) as u8);
        assert_eq!(hw.finished.get(), 1);
        assert!(!w.running());
        assert!(hw.ring.borrow().is_none(), "the end frees the ring");
        assert!(hw.with_port(|p, _| p.session().is_none()));
        assert_eq!(hw.refreshed.get(), 1);
        assert!(hw.aborted.borrow().is_empty());
    }

    #[test]
    fn a_port_end_comes_before_the_bytes_and_a_write_error_ends_it() {
        // The port ended the session (a violation): nothing more is written.
        let hw = Fake::default();
        let mut w = running(&hw);
        let mut buf = [0u8; 1024];
        send(&hw, 500);
        hw.with_port(|p, _| p.abort(Reason::Protocol));
        run(w.pump(&hw, &mut buf));
        assert!(hw.written.borrow().is_empty());
        assert_eq!(hw.aborted.borrow().as_slice(), &[Reason::Protocol]);
        assert!(!w.running() && hw.ring.borrow().is_none());
        // A stall at the limit.
        let hw = Fake::default();
        let mut w = running(&hw);
        hw.now.set(super::super::ble::STALL_MS);
        run(w.pump(&hw, &mut buf));
        assert_eq!(hw.aborted.borrow().as_slice(), &[Reason::Timeout]);
        // A write that fails ends the session with its reason.
        let hw = Fake::default();
        let mut w = running(&hw);
        send(&hw, 500);
        hw.write_fails.set(Some(Reason::Flash));
        run(w.pump(&hw, &mut buf));
        assert_eq!(hw.aborted.borrow().as_slice(), &[Reason::Flash]);
        assert!(!w.running() && hw.ring.borrow().is_none());
        assert_eq!(hw.finished.get(), 0);
    }

    #[test]
    fn a_cancel_on_the_device_ends_the_session_at_once() {
        let hw = Fake::default();
        let mut w = running(&hw);
        let mut buf = [0u8; 1024];
        send(&hw, 500);
        hw.cancelled.set(true);
        run(w.pump(&hw, &mut buf));
        assert!(hw.written.borrow().is_empty(), "before the bytes");
        assert_eq!(hw.aborted.borrow().as_slice(), &[Reason::Cancelled]);
        assert!(!w.running() && hw.ring.borrow().is_none());
    }

    #[test]
    fn state_ticks_once_a_second_while_receiving() {
        let hw = Fake::default();
        let mut w = running(&hw);
        let mut buf = [0u8; 1024];
        run(w.pump(&hw, &mut buf));
        assert_eq!(hw.ticks.get(), 0);
        hw.now.set(999);
        run(w.pump(&hw, &mut buf));
        assert_eq!(hw.ticks.get(), 0);
        hw.now.set(1000);
        run(w.pump(&hw, &mut buf));
        run(w.pump(&hw, &mut buf));
        assert_eq!(hw.ticks.get(), 1);
        hw.now.set(2100);
        send(&hw, 100);
        run(w.pump(&hw, &mut buf));
        assert_eq!(hw.ticks.get(), 2);
        // No session: no tick.
        let mut idle: Writer<Up> = Writer::new();
        hw.now.set(9000);
        run(idle.pump(&hw, &mut buf));
        assert_eq!(hw.ticks.get(), 2);
    }

    #[test]
    fn ending_a_session_frees_the_ring() {
        let hw = Fake::default();
        let _w = running(&hw);
        assert!(hw.ring.borrow().is_some());
        end_session(&hw);
        assert!(hw.ring.borrow().is_none());
        assert!(hw.with_port(|p, _| p.session().is_none()));
        assert_eq!(hw.refreshed.get(), 1);
    }
}
