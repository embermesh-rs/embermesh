//! Wake signals for the mesh loop.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use em_radio::{RadioEvent, RadioWake};
use embassy_sync::signal::Signal;
use embassy_time::Instant;
use embermesh::role::MeshEvent;
use meshcore::time::MillisClock;

use crate::Cs;

/// Accumulating wake bits for the mesh task. Raised from any context.
pub struct MeshSignals {
    bits: AtomicU32,
    sig: Signal<Cs, ()>,
}

impl MeshSignals {
    /// No events pending.
    pub const fn new() -> Self {
        Self {
            bits: AtomicU32::new(0),
            sig: Signal::new(),
        }
    }

    /// Adds `ev` to the pending set and wakes the mesh task (`fetch_or` + signal).
    pub fn raise(&self, ev: MeshEvent) {
        self.bits.fetch_or(ev.bits(), Ordering::AcqRel);
        self.sig.signal(());
    }

    /// Takes every pending event without blocking (`swap(0)`).
    pub fn take(&self) -> MeshEvent {
        MeshEvent::from_bits(self.bits.swap(0, Ordering::AcqRel))
    }

    /// Waits until an event is pending, then takes them all.
    pub async fn wait(&self) -> MeshEvent {
        loop {
            let ev = self.take();
            if !ev.is_empty() {
                return ev;
            }
            // A signal left over from events `take` already collected only costs one more
            // pass; a `raise` after the `take` above leaves the signal set, so none is lost.
            self.sig.wait().await;
        }
    }
}

impl Default for MeshSignals {
    fn default() -> Self {
        Self::new()
    }
}

/// The mesh task's signals; the radio service and the links raise events here.
pub static MESH: MeshSignals = MeshSignals::new();

/// The TX LED level: true while the radio transmits.
pub static TX_LED: AtomicBool = AtomicBool::new(false);

/// Signalled whenever [`TX_LED`] changes, so an LED task can await instead of polling.
pub static TX_LED_CHANGED: Signal<Cs, ()> = Signal::new();

/// Transmissions started since boot (wrapping): a board task that must see every transmission,
/// even one that started and ended before it ran (the T-Beam 1W's fan), compares it with the
/// count it last saw. Read it (acquire) before [`TX_LED`]: the radio stores the level before it
/// counts.
pub static TX_STARTS: AtomicU32 = AtomicU32::new(0);

/// Signalled with [`TX_LED_CHANGED`], for a second waiter (a board's fan task; one waiter).
pub static TX_BOARD_CHANGED: Signal<Cs, ()> = Signal::new();

impl RadioWake for MeshSignals {
    /// `RX` raises `LORA_RX`; `TX_START` lights [`TX_LED`] (no mesh event); `TX_DONE` clears
    /// it and raises `TX_DONE`. When both arrive together the transmission is over, so the LED
    /// ends off.
    fn wake(&self, ev: RadioEvent) {
        if ev.contains(RadioEvent::RX) {
            self.raise(MeshEvent::LORA_RX);
        }
        if ev.contains(RadioEvent::TX_START) {
            #[cfg(feature = "usb-trace")]
            crate::trace::line(format_args!("RADIO tx start"));
            // The level before the count, both released: a reader that sees the new count
            // (acquire) sees the level too, or a later one.
            TX_LED.store(true, Ordering::Release);
            TX_STARTS.fetch_add(1, Ordering::Release);
            TX_LED_CHANGED.signal(());
            TX_BOARD_CHANGED.signal(());
        }
        if ev.contains(RadioEvent::TX_DONE) {
            #[cfg(feature = "usb-trace")]
            crate::trace::line(format_args!("RADIO tx done"));
            TX_LED.store(false, Ordering::Release);
            TX_LED_CHANGED.signal(());
            TX_BOARD_CHANGED.signal(());
            self.raise(MeshEvent::TX_DONE);
        }
    }
}

/// When the find-me alert ends, the embassy ms clock as a `u32` (bit 0 set); 0 = none.
pub static FIND_UNTIL: AtomicU32 = AtomicU32::new(0);

/// Signalled when [`FIND_UNTIL`] changes, for the LED task (one waiter).
pub static FIND_LED: Signal<Cs, ()> = Signal::new();

/// Signalled when [`FIND_UNTIL`] changes, for the UI task (one waiter).
pub static FIND_UI: Signal<Cs, ()> = Signal::new();

/// Stores `until` in [`FIND_UNTIL`] and signals [`FIND_LED`] and [`FIND_UI`], only when it
/// changed.
pub fn publish_find(until: u32) {
    if FIND_UNTIL.swap(until, Ordering::AcqRel) != until {
        FIND_LED.signal(());
        FIND_UI.signal(());
    }
}

/// Milliseconds left of the find-me alert at `now_ms`, wrap-safe; 0 when off or expired.
pub fn find_left_ms(now_ms: u32) -> u32 {
    let until = FIND_UNTIL.load(Ordering::Acquire);
    if until == 0 {
        return 0;
    }
    // The wrapping difference read as signed: positive while `until` is ahead of `now_ms`.
    let left = until.wrapping_sub(now_ms).cast_signed();
    u32::try_from(left).unwrap_or(0)
}

/// The mock time driver is global: host tests that move or depend on it take this lock.
#[cfg(test)]
pub(crate) static CLOCK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Milliseconds from the embassy time driver, wrapping at 2^32.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EmbassyMillis;

impl MillisClock for EmbassyMillis {
    fn millis(&self) -> u32 {
        // Truncation is the wrapping millisecond clock the mesh uses.
        Instant::now().as_millis() as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embassy_futures::block_on;
    use embassy_futures::select::{Either, select};
    use embassy_time::{Duration, MockDriver};
    use std::sync::Mutex;

    /// `FIND_UNTIL` and its signals are global: tests that touch them take this lock.
    static FIND: Mutex<()> = Mutex::new(());

    #[test]
    fn publish_find_signals_only_on_change() {
        let _g = FIND.lock().unwrap_or_else(|e| e.into_inner());
        publish_find(0);
        FIND_LED.reset();
        FIND_UI.reset();
        publish_find(0);
        assert!(!FIND_LED.signaled() && !FIND_UI.signaled());
        publish_find(5001);
        assert!(FIND_LED.signaled() && FIND_UI.signaled());
        assert_eq!(FIND_UNTIL.load(Ordering::Relaxed), 5001);
        FIND_LED.reset();
        FIND_UI.reset();
        publish_find(5001);
        assert!(!FIND_LED.signaled() && !FIND_UI.signaled());
        publish_find(0);
        assert!(FIND_LED.signaled() && FIND_UI.signaled());
        FIND_LED.reset();
        FIND_UI.reset();
    }

    #[test]
    fn find_left_ms_is_wrap_safe() {
        let _g = FIND.lock().unwrap_or_else(|e| e.into_inner());
        publish_find(0);
        assert_eq!(find_left_ms(123), 0);
        publish_find(1001);
        assert_eq!(find_left_ms(1), 1000);
        assert_eq!(find_left_ms(1001), 0);
        assert_eq!(find_left_ms(2000), 0);
        // Across the u32 wrap: until is 1001 past the wrap, now is 500 before it.
        assert_eq!(find_left_ms(u32::MAX - 499), 1501);
        // Just expired across the wrap.
        publish_find(11);
        assert_eq!(find_left_ms(20), 0);
        publish_find(0);
        FIND_LED.reset();
        FIND_UI.reset();
    }

    /// `TX_LED` is global: tests that touch it take this lock.
    static LED: Mutex<()> = Mutex::new(());

    #[test]
    fn raise_accumulates_and_take_clears() {
        let s = MeshSignals::new();
        assert!(s.take().is_empty());
        s.raise(MeshEvent::LORA_RX);
        s.raise(MeshEvent::LINK_RX);
        let ev = s.take();
        assert!(ev.contains(MeshEvent::LORA_RX) && ev.contains(MeshEvent::LINK_RX));
        assert!(!ev.contains(MeshEvent::TX_DONE));
        assert!(s.take().is_empty());
    }

    #[test]
    fn wait_returns_pending_events_at_once() {
        let s = MeshSignals::new();
        s.raise(MeshEvent::TX_DONE);
        s.raise(MeshEvent::role(1));
        let ev = block_on(s.wait());
        assert!(ev.contains(MeshEvent::TX_DONE) && ev.contains(MeshEvent::role(1)));
        assert!(s.take().is_empty());
    }

    #[test]
    fn wait_skips_a_stale_signal() {
        let s = MeshSignals::new();
        s.raise(MeshEvent::LORA_RX);
        // The events are taken by hand; the signal stays set.
        assert!(!s.take().is_empty());
        // Nothing pending: wait must not return an empty set. It stays pending until a raise.
        let r = block_on(async {
            select(s.wait(), async {
                for _ in 0..20 {
                    embassy_futures::yield_now().await;
                }
                s.raise(MeshEvent::LINK_RX);
                for _ in 0..20 {
                    embassy_futures::yield_now().await;
                }
            })
            .await
        });
        match r {
            Either::First(ev) => assert!(ev.contains(MeshEvent::LINK_RX)),
            Either::Second(()) => panic!("wait did not wake on a raise"),
        }
    }

    #[test]
    fn wait_wakes_on_raise_from_another_thread() {
        static S: MeshSignals = MeshSignals::new();
        let t = std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            S.raise(MeshEvent::GPS);
        });
        let ev = block_on(S.wait());
        t.join().unwrap();
        assert!(ev.contains(MeshEvent::GPS));
    }

    #[test]
    fn radio_events_map_to_mesh_events_and_led() {
        let _g = LED.lock().unwrap_or_else(|e| e.into_inner());
        let s = MeshSignals::new();
        TX_LED.store(false, Ordering::Relaxed);
        s.wake(RadioEvent::RX);
        assert_eq!(s.take(), MeshEvent::LORA_RX);
        // TX_START lights the LED, counts the transmission, signals the board's waiter and
        // wakes nobody.
        TX_LED_CHANGED.reset();
        TX_BOARD_CHANGED.reset();
        let starts = TX_STARTS.load(Ordering::Relaxed);
        s.wake(RadioEvent::TX_START);
        assert!(TX_LED_CHANGED.signaled());
        assert!(TX_BOARD_CHANGED.signaled());
        assert_eq!(TX_STARTS.load(Ordering::Relaxed), starts.wrapping_add(1));
        assert!(TX_LED.load(Ordering::Relaxed));
        assert!(s.take().is_empty());
        TX_BOARD_CHANGED.reset();
        s.wake(RadioEvent::TX_DONE);
        assert!(TX_BOARD_CHANGED.signaled());
        assert_eq!(TX_STARTS.load(Ordering::Relaxed), starts.wrapping_add(1));
        assert!(!TX_LED.load(Ordering::Relaxed));
        assert_eq!(s.take(), MeshEvent::TX_DONE);
        // Both at once: the LED ends off.
        s.wake(RadioEvent::TX_START | RadioEvent::TX_DONE | RadioEvent::RX);
        assert!(!TX_LED.load(Ordering::Relaxed));
        assert_eq!(s.take(), MeshEvent::LORA_RX | MeshEvent::TX_DONE);
        s.wake(RadioEvent::empty());
        assert!(s.take().is_empty());
    }

    #[test]
    fn embassy_millis_follows_the_time_driver() {
        let _g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let d = MockDriver::get();
        let before = EmbassyMillis.millis();
        d.advance(Duration::from_millis(1234));
        assert_eq!(EmbassyMillis.millis().wrapping_sub(before), 1234);
    }
}
