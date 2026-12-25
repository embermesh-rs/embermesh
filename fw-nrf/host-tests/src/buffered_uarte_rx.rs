//! The receive path of the vendored nRF54L buffered UART driver
//! (`vendor/embassy-nrf/src/buffered_uarte/v2.rs`, patches 2 and 4 in its PATCHES.md) against a
//! model of the UARTE.
//!
//! The watch logic (`rx_watch.rs`) and the ring buffer are the real code. The receive half of the
//! interrupt handler and `fill_buf` are transcribed, because the driver builds for a chip only:
//! keep [`Sim::interrupt`] and [`Sim::poll_reader`] in step with it. The UARTE is a model. Its
//! frame timeout anomaly follows the description in Zephyr's `uart_nrfx_uarte.c` and was confirmed
//! on an nRF54L15, as were two more points: START resets a frame timeout that is already counting,
//! and a transfer that a STOP ends empty reports an RX.AMOUNT of 0.
//!
//! Not modelled:
//! - The time a STOP takes: DMA.RX.END follows it at once here, and after about 440 to 530 us on the
//!   chip. Bytes that arrive in that time can be lost or changed there, which no test here shows,
//!   and the watch can then stop a transfer that a frame timeout is already stopping.
//! - The order of the waker registration and the look at the ring in `fill_buf`: the reader's poll
//!   is one step, which the interrupt handler never splits.
//!
//! One tick is one bit time. A byte takes ten.

use std::collections::VecDeque;
use std::vec;
use std::vec::Vec;

use embassy_hal_internal::atomic_ring_buffer::RingBuffer;

use crate::rx_watch::{FRAME_TIMEOUT_BITS, RxWatch, Step, next_transfer, window_us};

const RING: usize = 1024;
const DISCARD: usize = 64;
const BYTE: u64 = 10;
const TIMEOUT: u64 = FRAME_TIMEOUT_BITS as u64;
/// The BAUDRATE register value at which one bit takes 1 us, one tick here.
const BAUDRATE: u32 = 1 << 28;
/// Longest wait for the last byte of a burst: two windows from the last transfer start, and slack.
const SETTLE: u64 = 100;

#[derive(Clone, Copy)]
struct Setup {
    /// The driver carries the fix.
    watch: bool,
    /// Ticks from DMA.RX.END to the interrupt handler, which clears RXDRDY first.
    latency: u64,
    /// Ticks from there to the handler's START.
    clear_to_start: u64,
    /// A frame timeout already counting goes on across a START. Not so on the nRF54L15, where START
    /// resets it; `true` only shows what depends on that.
    counter_survives_start: bool,
    /// The reader is also polled this often, as when a select loop drops and recreates its future.
    repoll: Option<u64>,
}

const FIXED: Setup = Setup {
    watch: true,
    latency: 1,
    clear_to_start: 0,
    counter_survives_start: false,
    repoll: None,
};

struct Sim {
    setup: Setup,
    now: u64,
    // The line.
    queue: VecDeque<(u64, u8)>,
    current: Option<(u64, u8)>,
    line_free: u64,
    // The UARTE.
    fifo: VecDeque<u8>,
    ptr: *mut u8,
    maxcnt: usize,
    amount: usize,
    amount_register: usize,
    running: bool,
    stopped: bool,
    rxdrdy: bool,
    end: Option<u64>,
    timeout: Option<u64>,
    /// End of the byte that will not start the frame timeout counter.
    missed_byte: Option<u64>,
    /// The last byte came in after DMA.RX.END and before the handler cleared RXDRDY, and START
    /// resets its frame timeout. The driver cannot see such a byte: its RXDRDY looks like one of
    /// the ended transfer.
    unseen_byte: bool,
    // The driver.
    ring: RingBuffer,
    _memory: Vec<u8>,
    discard: Vec<u8>,
    /// When the running interrupt handler gets to START, and whether it then wakes the reader.
    handler: Option<(u64, bool)>,
    discarding: bool,
    dropped: usize,
    transfer: u32,
    watch: RxWatch,
    woken: bool,
    timer: Option<u64>,
    // The application.
    reading: bool,
    sent: Vec<u8>,
    received: Vec<u8>,
    timer_polls: usize,
    software_stops: usize,
}

impl Sim {
    fn new(setup: Setup, offset: usize) -> Self {
        let mut memory = vec![0; RING];
        let ring = RingBuffer::new();
        // SAFETY: `memory` lives as long as `ring` and is only accessed through it.
        unsafe { ring.init(memory.as_mut_ptr(), RING) };
        // SAFETY: the only reader and writer; moves the empty ring to `offset`.
        unsafe {
            ring.writer().push_done(offset);
            ring.reader().pop_done(offset);
        }
        let mut sim = Self {
            setup,
            now: 0,
            queue: VecDeque::new(),
            current: None,
            line_free: 0,
            fifo: VecDeque::new(),
            ptr: core::ptr::null_mut(),
            maxcnt: 0,
            amount: 0,
            amount_register: 0,
            running: false,
            stopped: false,
            rxdrdy: false,
            end: None,
            timeout: None,
            missed_byte: None,
            unseen_byte: false,
            ring,
            _memory: memory,
            discard: vec![0; DISCARD],
            handler: None,
            discarding: false,
            dropped: 0,
            transfer: 0,
            watch: RxWatch::new(),
            woken: true,
            timer: None,
            reading: true,
            sent: Vec::new(),
            received: Vec::new(),
            timer_polls: 0,
            software_stops: 0,
        };
        sim.set_up_transfer(false);
        sim.start();
        sim
    }

    /// Queues `n` bytes back to back, `gap` ticks after the last queued one.
    fn send(&mut self, n: usize, gap: u64) {
        let mut at = self.line_free.max(self.now + 1) + gap;
        for _ in 0..n {
            // Not a multiple of the ring size, so that a byte from the wrong lap shows.
            let byte = (self.sent.len() % 251) as u8;
            self.sent.push(byte);
            self.queue.push_back((at, byte));
            at += BYTE;
        }
        self.line_free = at;
    }

    /// Runs until `extra` ticks after the last queued byte.
    fn settle(&mut self, extra: u64) {
        let until = self.line_free.max(self.now) + extra;
        while self.now < until {
            self.tick();
        }
    }

    fn tick(&mut self) {
        self.now += 1;
        let now = self.now;
        if let Some((end, byte)) = self.current
            && end == now
        {
            self.current = None;
            self.receive(byte);
        }
        if self.timeout == Some(now) {
            self.timeout = None;
            self.stop();
        }
        if self.end.is_some_and(|at| at + self.setup.latency <= now) {
            self.interrupt();
        }
        if let Some((at, wake)) = self.handler
            && at <= now
        {
            self.handler = None;
            self.start();
            self.woken |= wake;
        }
        let timer = self.timer.is_some_and(|at| at <= now);
        if timer {
            self.timer = None;
            self.timer_polls += 1;
        }
        let repoll = self.setup.repoll.is_some_and(|n| now.is_multiple_of(n));
        if self.reading && self.handler.is_none() && (self.woken || timer || repoll) {
            self.woken = false;
            self.poll_reader();
        }
        if let Some(&(at, byte)) = self.queue.front()
            && at <= now
        {
            assert!(self.current.is_none());
            self.queue.pop_front();
            self.current = Some((now + BYTE, byte));
        }
    }

    // --- The UARTE.

    fn receive(&mut self, byte: u8) {
        assert!(self.fifo.len() < 4, "hardware overrun");
        self.fifo.push_back(byte);
        self.rxdrdy = true;
        self.unseen_byte = false;
        if self.missed_byte.take() != Some(self.now) {
            self.timeout = Some(self.now + TIMEOUT);
        }
        self.move_fifo();
    }

    fn move_fifo(&mut self) {
        while self.running
            && let Some(byte) = self.fifo.pop_front()
        {
            // SAFETY: `ptr` has room for `maxcnt` bytes (`set_up_transfer`) and `amount < maxcnt`.
            unsafe { self.ptr.add(self.amount).write(byte) };
            self.amount += 1;
            if self.amount == self.maxcnt {
                self.finish();
            }
        }
    }

    fn finish(&mut self) {
        self.running = false;
        self.amount_register = self.amount;
        self.end = Some(self.now);
    }

    fn stop(&mut self) {
        if self.running {
            self.finish();
            self.stopped = true;
        }
    }

    fn start(&mut self) {
        // The anomaly: no STOP since the last START, and a byte is being received now.
        if !self.stopped
            && let Some((end, _)) = self.current
        {
            self.missed_byte = Some(end);
        }
        if !self.setup.counter_survives_start {
            self.timeout = None;
        }
        self.stopped = false;
        self.running = true;
        self.amount = 0;
        self.move_fifo();
    }

    // --- The driver.

    /// The receive half of `on_interrupt`, up to START.
    fn interrupt(&mut self) {
        self.end = None;
        self.rxdrdy = false;
        self.unseen_byte = !self.setup.counter_survives_start && !self.fifo.is_empty();
        let n = self.amount_register;
        let ended_by_maxcnt = n == self.maxcnt;
        if self.discarding {
            self.dropped += n;
        } else {
            // SAFETY: the only writer.
            unsafe { self.ring.writer().push_done(n) };
        }
        let wake = !self.discarding || ended_by_maxcnt;
        self.set_up_transfer(ended_by_maxcnt);
        self.handler = Some((self.now + self.setup.clear_to_start, wake));
    }

    fn set_up_transfer(&mut self, ended_by_maxcnt: bool) {
        // SAFETY: the only writer.
        let (ptr, len) = unsafe { self.ring.writer().push_buf() };
        self.discarding = len == 0;
        (self.ptr, self.maxcnt) = if len == 0 {
            (self.discard.as_mut_ptr(), DISCARD)
        } else {
            (ptr, len.min(RING / 2))
        };
        self.transfer = next_transfer(self.transfer, ended_by_maxcnt);
    }

    /// `fill_buf` and `consume`, until the ring is empty.
    fn poll_reader(&mut self) {
        loop {
            // SAFETY: the only reader; `ptr..ptr + n` holds bytes the DMA has written.
            let n = unsafe {
                let mut rx = self.ring.reader();
                let (ptr, n) = rx.pop_buf();
                self.received
                    .extend_from_slice(core::slice::from_raw_parts(ptr, n));
                rx.pop_done(n);
                n
            };
            if n == 0 {
                break;
            }
        }
        if !self.setup.watch || self.end.is_some() {
            return;
        }
        // One tick (1 us here) more, as in the driver.
        let window = window_us(BAUDRATE) + 1;
        match self
            .watch
            .step(self.transfer, self.rxdrdy, self.now, window)
        {
            Step::Idle => {}
            Step::Wait(at) => self.timer = Some(at),
            Step::ClearAndWait(at) => {
                self.rxdrdy = false;
                self.timer = Some(at);
            }
            Step::Stop => {
                assert_ne!(self.amount, 0, "STOP on an empty transfer");
                self.software_stops += 1;
                self.stop();
            }
        }
    }

    /// As [`Self::assert_all_received`], except for a byte the driver cannot see.
    fn assert_all_seen_received(&self, context: core::fmt::Arguments<'_>) {
        if self.unseen_byte {
            assert!(self.sent.starts_with(&self.received), "{context}");
        } else {
            self.assert_all_received(context);
        }
    }

    fn assert_all_received(&self, context: core::fmt::Arguments<'_>) {
        assert!(
            self.received == self.sent,
            "{context}: received {} of {}",
            self.received.len(),
            self.sent.len()
        );
        assert_eq!(self.dropped, 0, "{context}");
    }
}

/// A 15-byte line that ends `k` bytes past the ring's end, for every `k`.
fn held_after_line(setup: Setup) -> Vec<usize> {
    (0..RING)
        .filter(|&end| {
            let mut sim = Sim::new(setup, (end + RING - 15) % RING);
            sim.send(15, 50);
            sim.settle(100_000);
            sim.received != sim.sent
        })
        .collect()
}

#[test]
fn without_the_watch_a_line_stalls_one_byte_past_a_full_transfer() {
    let setup = Setup {
        watch: false,
        ..FIXED
    };
    assert_eq!(held_after_line(setup), [1]);
}

#[test]
fn the_byte_after_a_stall_releases_it_without_the_watch() {
    let setup = Setup {
        watch: false,
        ..FIXED
    };
    let mut sim = Sim::new(setup, RING - 14);
    sim.send(15, 50);
    sim.settle(100_000);
    assert_eq!(sim.received.len(), 14);
    sim.send(1, 50);
    sim.settle(SETTLE);
    sim.assert_all_received(format_args!("one more byte"));
}

#[test]
fn a_line_arrives_wherever_it_ends() {
    for latency in 1..BYTE {
        let setup = Setup { latency, ..FIXED };
        for offset in 0..RING {
            for k in [0, 1, 2, 3, 4, 5, 7, 10, 14] {
                let mut sim = Sim::new(setup, offset);
                sim.send(15 + k, 50);
                sim.settle(SETTLE);
                sim.assert_all_received(format_args!("latency {latency}, {offset} + 15 + {k}"));
            }
        }
    }
}

#[test]
fn bursts_around_half_the_ring_arrive() {
    for offset in 0..RING {
        for n in (511..=515).chain(1023..=1027) {
            let mut sim = Sim::new(FIXED, offset);
            sim.send(n, 50);
            sim.settle(SETTLE);
            sim.assert_all_received(format_args!("{n} bytes from {offset}"));
        }
    }
}

/// The remaining hole on the nRF54L15: with a handler more than one byte late, a single last byte
/// completes before RXDRDY is cleared, and waits for the next byte.
#[test]
fn a_last_byte_before_a_late_clear_is_held() {
    for latency in BYTE + 1..=2 * BYTE {
        let setup = Setup { latency, ..FIXED };
        let mut sim = Sim::new(setup, RING - 14);
        sim.send(15, 50);
        sim.settle(100_000);
        assert_eq!(sim.received.len(), 14, "latency {latency}");
        sim.send(1, 50);
        sim.settle(SETTLE);
        sim.assert_all_received(format_args!("latency {latency}, one more byte"));
    }
}

/// On a chip where a counter started before START goes on, a handler up to two bytes late would
/// hold nothing back. Later than that, the frame timeout may expire before START.
#[test]
fn a_late_interrupt_is_covered_if_the_counter_survives_start() {
    for latency in 1..2 * BYTE {
        let setup = Setup {
            latency,
            counter_survives_start: true,
            ..FIXED
        };
        for n in 1..=530 {
            let mut sim = Sim::new(setup, RING - 14);
            sim.send(n, 50);
            sim.settle(SETTLE);
            sim.assert_all_received(format_args!("latency {latency}, {n} bytes"));
        }
    }
}

/// A byte that completes after the handler cleared RXDRDY and before START still shows, even if
/// START resets the frame timeout.
#[test]
fn a_byte_between_the_clear_and_start_is_seen() {
    for latency in 1..BYTE {
        for clear_to_start in BYTE - latency..=BYTE {
            let setup = Setup {
                latency,
                clear_to_start,
                ..FIXED
            };
            for n in 15..=18 {
                let mut sim = Sim::new(setup, RING - 14);
                sim.send(n, 50);
                sim.settle(SETTLE);
                sim.assert_all_received(format_args!(
                    "latency {latency}, then {clear_to_start}, {n} bytes"
                ));
            }
        }
    }
}

/// After a STOP the next transfer is not watched. In this model, a single byte that completes
/// between that STOP and START is then held until the next byte, because START resets the frame
/// timeout. On the chip, where the STOP takes much longer, such bytes were lost or changed; none was
/// seen held.
#[test]
fn a_byte_between_a_stop_and_start_depends_on_the_counter() {
    for counter_survives_start in [false, true] {
        let setup = Setup {
            clear_to_start: 4,
            counter_survives_start,
            ..FIXED
        };
        let held: Vec<u64> = (0..=SETTLE)
            .filter(|&gap| {
                let mut sim = Sim::new(setup, 0);
                sim.send(5, 50);
                sim.send(1, gap);
                sim.settle(SETTLE);
                let held = sim.received != sim.sent;
                sim.send(1, 50);
                sim.settle(SETTLE);
                sim.assert_all_received(format_args!("gap {gap}, one more byte"));
                held
            })
            .collect();
        // The STOP comes 16 ticks after the first burst, the clear at 17 and START at 21.
        let expected: &[u64] = if counter_survives_start {
            &[]
        } else {
            &[7, 8, 9, 10, 11]
        };
        assert_eq!(held, expected);
    }
}

#[test]
fn continuous_input_is_unchanged() {
    for latency in [1, 5, 9, 12, 25] {
        for offset in [0, 1, 511, 777] {
            let setup = Setup { latency, ..FIXED };
            let mut sim = Sim::new(setup, offset);
            sim.send(50_000, 50);
            sim.settle(0);
            assert_eq!(sim.software_stops, 0);
            sim.settle(SETTLE);
            sim.assert_all_seen_received(format_args!("latency {latency}, offset {offset}"));
            assert_eq!(sim.dropped, 0);
        }
    }
}

#[test]
fn a_new_burst_may_start_anywhere_in_the_windows() {
    let mut unseen = 0;
    for counter_survives_start in [false, true] {
        let setup = Setup {
            counter_survives_start,
            ..FIXED
        };
        // The first burst ends at, or one or two bytes past, a full transfer.
        for first in 14..=16 {
            for gap in 0..=SETTLE {
                for second in [1, 2, 3, 5, 14, 511, 512, 513, 514, 600] {
                    let mut sim = Sim::new(setup, RING - 14);
                    sim.send(first, 50);
                    sim.send(second, gap);
                    sim.settle(SETTLE);
                    sim.assert_all_seen_received(format_args!("{first}, gap {gap}, {second}"));
                    unseen += usize::from(sim.unseen_byte);
                }
            }
        }
    }
    // A single byte that ends in the one tick between a STOP and START: once after the software STOP
    // (15 bytes) and once after the frame timeout's (16 bytes).
    assert_eq!(unseen, 2);
}

#[test]
fn random_bursts_arrive_while_the_reader_future_is_recreated() {
    for repoll in [None, Some(1), Some(7), Some(31), Some(33)] {
        let mut sim = Sim::new(Setup { repoll, ..FIXED }, 7);
        let mut x = 1u32;
        for i in 0..5_000 {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            sim.send(1 + (x >> 16) as usize % 60, u64::from(x >> 8) % 300);
            if i % 10 == 0 {
                sim.settle(SETTLE);
                sim.assert_all_seen_received(format_args!("repoll {repoll:?}, burst {i}"));
            }
        }
        assert!(sim.software_stops > 0);
    }
}

#[test]
fn a_full_ring_drops_and_recovers() {
    // Ends of the overflow around the ends of the 64-byte discard transfers.
    for over in (0..=5).chain(60..=70).chain(126..=131) {
        for offset in [0, 1, 500, 1023] {
            let mut sim = Sim::new(FIXED, offset);
            sim.reading = false;
            sim.send(RING + over, 50);
            sim.settle(1_000);
            sim.reading = true;
            sim.woken = true;
            sim.settle(SETTLE);
            assert_eq!(sim.received[..], sim.sent[..RING]);
            assert_eq!(sim.dropped, over, "over {over}, offset {offset}");

            // A discard transfer may still be running: it ends with the next burst at the latest.
            sim.send(20, 50);
            sim.settle(SETTLE);
            sim.send(20, 50);
            sim.settle(SETTLE);
            assert_eq!(sim.received.len() + sim.dropped, sim.sent.len());
            assert_eq!(
                sim.received[sim.received.len() - 20..],
                sim.sent[RING + over + 20..]
            );
        }
    }
}

/// The reader comes back while bytes still go to the discard area, and waits on the empty ring
/// when that transfer ends by MAXCNT: it has to notice the watch of the next one.
#[test]
fn a_waiting_reader_learns_of_a_watch_after_a_full_discard_transfer() {
    for resume in 0..64 {
        for n in 60..=70 {
            let mut sim = Sim::new(FIXED, 0);
            sim.reading = false;
            sim.send(RING, 50);
            sim.settle(200);
            sim.send(n, 0);
            while sim.now < sim.line_free - (n as u64) * BYTE + resume * BYTE {
                sim.tick();
            }
            sim.reading = true;
            sim.woken = true;
            sim.settle(SETTLE);
            assert_eq!(
                sim.received.len() + sim.dropped,
                sim.sent.len(),
                "{resume}, {n}"
            );
        }
    }
}

#[test]
fn an_idle_line_wakes_nobody() {
    // (bytes from 14 before the ring's end, timer wakes)
    for (n, wakes) in [(5, 0), (13, 0), (14, 1), (15, 2), (16, 2)] {
        let mut sim = Sim::new(FIXED, RING - 14);
        sim.send(n, 50);
        sim.settle(1_000_000);
        sim.assert_all_received(format_args!("{n} bytes"));
        assert_eq!(sim.timer_polls, wakes, "{n} bytes");
        assert_eq!(sim.timer, None);
    }
}

#[test]
fn the_window_follows_the_baud_rate() {
    // BAUDRATE values of the nRF54L15: 1200, 115200 and 1M baud.
    assert_eq!(window_us(0x0004_f000), 26_547);
    assert_eq!(window_us(0x01d6_0000), 279);
    assert_eq!(window_us(0x1000_0000), 32);
    // An unset register must not divide by zero.
    assert!(window_us(0) > 0);
}

#[test]
fn a_watch_belongs_to_one_transfer() {
    let watched = next_transfer(0, true);
    let mut watch = RxWatch::new();
    assert_eq!(watch.step(watched, true, 0, 32), Step::Wait(32));
    assert_eq!(watch.step(watched, true, 32, 32), Step::ClearAndWait(64));
    // The transfer ended: the old deadline is void, and the new transfer gets its own windows.
    let next = next_transfer(watched, true);
    assert_ne!(next, watched);
    assert_eq!(watch.step(next, false, 64, 32), Step::Wait(96));
    assert_eq!(watch.step(next, false, 96, 32), Step::Idle);
    assert_eq!(watch.step(next, true, 500, 32), Step::Idle);
    // One that ended by the frame timeout is followed by an unwatched one.
    let last = next_transfer(next, false);
    assert_eq!(watch.step(last, true, 600, 32), Step::Idle);
    // The count wraps without touching the mark.
    assert_eq!(next_transfer(u32::MAX, false), 0);
    assert_eq!(next_transfer(u32::MAX, true), 1);
}
