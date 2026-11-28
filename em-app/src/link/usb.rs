//! USB CDC ACM link: shared state, the companion link and console handles, and the USB task
//! (P4-DESIGN section 6).

use core::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use embassy_sync::channel::Channel;
use embassy_sync::pipe::Pipe;
use embassy_sync::signal::Signal;
use embermesh::link::{CompanionLink, Console, Frame, LinkBusy, LinkEvent};
use embermesh::role::MeshEvent;
use meshcore::consts::MAX_FRAME_SIZE;

use super::usb_demux::{DemuxSink, UsbMode};
use crate::Cs;
use crate::signals::MESH;

/// Bytes of framing in front of a payload sent to the host: `'>' lenLo lenHi`.
const FRAME_HEADER: usize = 3;
/// Free TX space below which the link reports busy: one maximum frame plus framing.
const BUSY_BELOW: usize = MAX_FRAME_SIZE + FRAME_HEADER;

/// Capacity of the console input pipe: one maximum escaped KISS frame (about 514 bytes) plus one
/// full-speed packet, rounded up. Raw mode never drops (see [`rx_has_room`]); other modes drop
/// what does not fit.
pub const CONSOLE_RX_LEN: usize = 1024;
/// Full speed bulk packet size.
const RX_PACKET: usize = 64;

/// Capacity of the received-frame ring, the size of ZephCore's USB RX ring. Each frame is held
/// as one length byte and its payload, so small requests (an export is a few bytes) cost a few
/// bytes each: about 14 export frames or 2 full ones, in 512 bytes where the former
/// `Channel<Frame, 4>` held 4 frames of 180 bytes whatever their size.
pub const RX_FRAMES_LEN: usize = 512;
/// Free space the USB task needs in the frame ring before it reads one more packet. One packet
/// can finish a held-over frame (a length byte and up to `MAX_FRAME_SIZE`) and carry whole
/// frames in what is left of its 64 bytes, so this much room means nothing is ever dropped:
/// the host is NAKed (back-pressure) instead.
const RX_FRAMES_GATE: usize = 1 + MAX_FRAME_SIZE + RX_PACKET;

/// Whether the frame ring can take one more full USB packet's worth of frames (see
/// [`RX_FRAMES_GATE`]).
pub fn rx_frames_have_room(shared: &UsbShared) -> bool {
    shared.rx_frames.free_capacity() >= RX_FRAMES_GATE
}

/// Whether `console_rx` can take one more full USB packet. In Raw mode the USB task reads the
/// OUT endpoint only while this holds, so the host is NAKed (back-pressure) instead of bytes
/// being dropped.
pub fn rx_has_room(shared: &UsbShared) -> bool {
    shared.console_rx.free_capacity() >= RX_PACKET
}

/// Writes as much of `data` as fits and returns the count. `Pipe::try_write` stops at the end
/// of its ring buffer, so one call can take only part of what has room; this goes on until the
/// data is in or the pipe is full.
fn write_all_that_fits<const N: usize>(pipe: &Pipe<Cs, N>, data: &[u8]) -> usize {
    let mut done = 0;
    while done < data.len() {
        match pipe.try_write(&data[done..]) {
            Ok(n) if n > 0 => done += n,
            _ => break,
        }
    }
    done
}

/// Reads up to `buf.len()` bytes; `Pipe::try_read` stops at the ring end, so this goes on. The
/// caller checked that they are all there.
fn read_exact<const N: usize>(pipe: &Pipe<Cs, N>, buf: &mut [u8]) -> usize {
    let mut done = 0;
    while done < buf.len() {
        match pipe.try_read(&mut buf[done..]) {
            Ok(n) if n > 0 => done += n,
            _ => break,
        }
    }
    done
}

/// State shared between the USB task and the mesh task.
pub struct UsbShared {
    /// Frames received from the host, each a length byte then its payload. One producer (the USB
    /// task) and one consumer ([`UsbLink::try_recv`]).
    pub rx_frames: Pipe<Cs, RX_FRAMES_LEN>,
    /// Consumer side: payload length plus one of a frame whose length byte was read but whose
    /// payload was not whole yet (0 = none). The producer writes a frame in up to two pieces at
    /// the ring end, so the consumer can run between them.
    rx_pending: AtomicU16,
    /// Bytes to send to the host (frames and console output).
    pub tx: Pipe<Cs, 2048>,
    /// Console bytes received from the host.
    pub console_rx: Pipe<Cs, CONSOLE_RX_LEN>,
    /// Raised when the console consumer drained input or the queues were purged (wakes a Raw
    /// mode reader waiting for room).
    pub rx_drained: Signal<Cs, ()>,
    /// Session events (text sessions too).
    pub events: Channel<Cs, LinkEvent, 4>,
    /// A session is open (binary or text); see [`text`](Self::text).
    pub link_up: AtomicBool,
    /// The open session is a text session; the companion link then reports not connected.
    pub text: AtomicBool,
}

impl UsbShared {
    /// Empty shared state.
    pub const fn new() -> Self {
        Self {
            rx_frames: Pipe::new(),
            rx_pending: AtomicU16::new(0),
            tx: Pipe::new(),
            console_rx: Pipe::new(),
            rx_drained: Signal::new(),
            events: Channel::new(),
            link_up: AtomicBool::new(false),
            text: AtomicBool::new(false),
        }
    }

    /// Drops everything queued for or from the host (DTR dropped: the session is over).
    pub fn purge(&self) {
        self.tx.clear();
        self.console_rx.clear();
        self.rx_frames.clear();
        self.rx_pending.store(0, Ordering::Release);
        self.rx_drained.signal(());
    }
}

impl Default for UsbShared {
    fn default() -> Self {
        Self::new()
    }
}

/// The USB port's shared state.
pub static USB: UsbShared = UsbShared::new();

/// The companion link over USB. A send is atomic (needs free space of at least len + 3, single
/// producer); an empty frame is accepted and writes nothing; busy means connected with fewer
/// than 179 bytes free.
#[derive(Clone, Copy)]
pub struct UsbLink(pub &'static UsbShared);

impl CompanionLink for UsbLink {
    fn is_connected(&self) -> bool {
        self.0.link_up.load(Ordering::Acquire) && !self.0.text.load(Ordering::Acquire)
    }

    fn is_write_busy(&self) -> bool {
        self.is_connected() && self.0.tx.free_capacity() < BUSY_BELOW
    }

    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        // ZephCore writes nothing for length 0; there is nothing to wait for, so it is not busy.
        if frame.is_empty() {
            return Ok(());
        }
        if frame.len() > MAX_FRAME_SIZE {
            // Unreachable for a `Frame`. Dropping beats a caller retrying for ever.
            log::warn!("usb tx: frame of {} bytes dropped", frame.len());
            return Ok(());
        }
        let total = frame.len() + FRAME_HEADER;
        if self.0.tx.free_capacity() < total {
            return Err(LinkBusy);
        }
        // One write, so the frame cannot tear: this is the only producer of frames, and the
        // free space cannot shrink under it (the USB task only drains).
        let mut buf = [0u8; BUSY_BELOW];
        buf[0] = b'>';
        // The length is at most 176, so it fits the low byte.
        buf[1] = frame.len() as u8;
        buf[2] = 0;
        buf[FRAME_HEADER..total].copy_from_slice(frame);
        // The ring buffer may take it in two pieces at its end; the space check above makes
        // both succeed.
        if write_all_that_fits(&self.0.tx, &buf[..total]) == total {
            crate::log::frame_log(frame[0], frame.len());
            Ok(())
        } else {
            Err(LinkBusy)
        }
    }

    fn try_recv(&mut self) -> Option<Frame> {
        let q = &self.0.rx_frames;
        let mut want = self.0.rx_pending.load(Ordering::Acquire);
        if want == 0 {
            let mut len = [0u8; 1];
            if read_exact(q, &mut len) == 0 {
                return None;
            }
            want = u16::from(len[0]) + 1;
            self.0.rx_pending.store(want, Ordering::Release);
        }
        let len = usize::from(want - 1);
        if RX_FRAMES_LEN - q.free_capacity() < len {
            // The producer is between the two pieces of a write: it raises LINK_RX when whole.
            return None;
        }
        let mut buf = [0u8; MAX_FRAME_SIZE];
        let body = buf.get_mut(..len)?;
        read_exact(q, body);
        self.0.rx_pending.store(0, Ordering::Release);
        // Room appeared: a USB task holding the host back may read again.
        self.0.rx_drained.signal(());
        Frame::from_slice(body).ok()
    }

    fn take_event(&mut self) -> Option<LinkEvent> {
        self.0.events.try_receive().ok()
    }
}

/// The console over USB: reads `console_rx`, writes into `tx` (dropping what does not fit).
#[derive(Clone, Copy)]
pub struct UsbConsole(pub &'static UsbShared);

impl Console for UsbConsole {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        // One `try_read` stops at the end of the ring buffer; go on until `buf` is full or the
        // pipe is empty.
        let mut done = 0;
        while done < buf.len() {
            match self.0.console_rx.try_read(&mut buf[done..]) {
                Ok(n) if n > 0 => done += n,
                _ => break,
            }
        }
        if done > 0 {
            self.0.rx_drained.signal(());
        }
        done
    }

    fn write(&mut self, data: &[u8]) {
        // Best effort: what does not fit is dropped.
        write_all_that_fits(&self.0.tx, data);
    }

    /// Free bytes in the TX pipe: what `write` takes now without dropping.
    fn write_room(&self) -> usize {
        self.0.tx.free_capacity()
    }
}

/// Connects a [`UsbDemux`](super::usb_demux::UsbDemux) to [`UsbShared`]: queues frames and
/// console bytes, publishes the session state and wakes the mesh task.
#[derive(Clone, Copy)]
pub struct UsbSink<'a>(pub &'a UsbShared);

impl DemuxSink for UsbSink<'_> {
    fn frame(&mut self, f: &[u8]) {
        let Ok(len) = u8::try_from(f.len()) else {
            return;
        };
        if f.len() > MAX_FRAME_SIZE {
            return;
        }
        if let Some(&op) = f.first() {
            crate::log::frame_log(op, f.len());
        }
        // Companion mode never gets here without room (the USB task NAKs the host first, see
        // `rx_frames_have_room`); the other modes drop with a warning like ZephCore.
        let q = &self.0.rx_frames;
        if q.free_capacity() > f.len() {
            let mut buf = [0u8; MAX_FRAME_SIZE + 1];
            buf[0] = len;
            buf[1..=f.len()].copy_from_slice(f);
            // The ring takes it in two pieces at its end; the space check makes both succeed.
            write_all_that_fits(q, &buf[..=f.len()]);
            MESH.raise(MeshEvent::LINK_RX);
        } else {
            log::warn!("usb_rx: recv queue full, frame dropped");
        }
    }

    fn console(&mut self, b: u8) -> bool {
        if write_all_that_fits(&self.0.console_rx, &[b]) == 1 {
            MESH.raise(MeshEvent::LINK_RX);
            true
        } else {
            false
        }
    }

    fn text_out(&mut self, s: &[u8]) {
        write_all_that_fits(&self.0.tx, s);
    }

    fn session(&mut self, ev: LinkEvent, text: bool) {
        match ev {
            LinkEvent::Connected => {
                self.0.text.store(text, Ordering::Release);
                self.0.link_up.store(true, Ordering::Release);
            }
            LinkEvent::Disconnected => {
                self.0.link_up.store(false, Ordering::Release);
                self.0.text.store(false, Ordering::Release);
            }
        }
        // A full queue loses the event, but the aggregate link derives its edges from
        // `is_connected` and so recovers on the next poll.
        let _ = self.0.events.try_send(ev);
        MESH.raise(MeshEvent::LINK_RX);
    }
}

/// Whether the log ring drains to USB now. Console mode (servers): always, once the port is
/// open. Companion mode: never, unless `usb_log` and a text session is open (decision 80).
pub const fn log_routed(mode: UsbMode, usb_log: bool, link_up: bool, text: bool) -> bool {
    match mode {
        UsbMode::Console => true,
        UsbMode::Companion => usb_log && link_up && text,
        // A raw byte stream carries nothing but the role's own bytes.
        UsbMode::Raw => false,
    }
}

/// A host opens a port at this rate and closes it to ask for the bootloader.
const TOUCH_BAUD: u32 = 1200;

/// Whether a line-coding or DTR change at `baud` is the 1200-baud touch. It is in every mode,
/// Raw included: the UF2 reset must stay reachable on a modem whose port carries no text.
pub const fn touch_enters_uf2(_mode: UsbMode, baud: u32) -> bool {
    baud == TOUCH_BAUD
}

/// Whether the USB task raises `LINK_RX` after it drains queued bytes to the host: in Raw mode
/// the role waits for room in `tx` (back-pressure), so it needs to know when room appeared.
pub const fn raises_on_drain(mode: UsbMode) -> bool {
    matches!(mode, UsbMode::Raw)
}

/// USB identity strings and ids.
#[derive(Clone, Copy, Debug)]
pub struct UsbCfg {
    /// Vendor id.
    pub vid: u16,
    /// Product id.
    pub pid: u16,
    /// Manufacturer string.
    pub manufacturer: &'static str,
    /// Product string.
    pub product: &'static str,
    /// Serial number string.
    pub serial: &'static str,
}

/// Runs the USB device: CDC ACM, DTR handling, the 1200-baud touch (calls `to_uf2`), the demux
/// and the log drain. Never returns.
///
/// Call it once: it takes the descriptor buffers from statics.
#[cfg(feature = "usb")]
pub async fn usb_run<D: embassy_usb::driver::Driver<'static>>(
    driver: D,
    cfg: UsbCfg,
    mode: UsbMode,
    shared: &'static UsbShared,
    log: &'static crate::log::LogRing,
    to_uf2: fn() -> !,
) -> ! {
    task::run(driver, cfg, mode, shared, log, to_uf2).await
}

#[cfg(feature = "usb")]
mod task {
    use core::sync::atomic::{AtomicBool, Ordering};

    use embassy_futures::join::join3;
    use embassy_futures::select::{Either, select};
    use embassy_sync::blocking_mutex::raw::NoopRawMutex;
    use embassy_sync::signal::Signal;
    use embassy_time::{Duration, Instant, Timer};
    use embassy_usb::class::cdc_acm::{CdcAcmClass, ControlChanged, Receiver, Sender, State};
    use embassy_usb::driver::Driver;
    use static_cell::StaticCell;
    use zeroize::Zeroize;

    use embermesh::role::MeshEvent;

    use super::{
        UsbCfg, UsbShared, UsbSink, log_routed, raises_on_drain, rx_frames_have_room, rx_has_room,
        touch_enters_uf2,
    };
    use crate::link::usb_demux::{CONSOLE_QUIET_MS, UsbDemux, UsbMode};
    use crate::log::LogRing;
    use crate::signals::MESH;

    /// Full speed bulk packet size.
    const PACKET: usize = 64;
    /// Bytes per write: one below the packet size, so no zero-length packet is ever needed.
    const CHUNK: usize = PACKET - 1;
    /// How often an idle writer looks at the log ring (it has no wake).
    const LOG_POLL_MS: u64 = 20;
    /// ZephCore waits this long for the host to let go of the port before it reboots into UF2.
    const UF2_DELAY_MS: u64 = 100;

    /// DTR as seen by the writer.
    struct Dtr {
        on: AtomicBool,
        changed: Signal<NoopRawMutex, ()>,
    }

    impl Dtr {
        const fn new() -> Self {
            Self {
                on: AtomicBool::new(false),
                changed: Signal::new(),
            }
        }

        fn set(&self, on: bool) {
            self.on.store(on, Ordering::Release);
            self.changed.signal(());
        }

        fn is_on(&self) -> bool {
            self.on.load(Ordering::Acquire)
        }

        async fn wait_on(&self) {
            while !self.is_on() {
                self.changed.wait().await;
            }
        }

        async fn wait_off(&self) {
            while self.is_on() {
                self.changed.wait().await;
            }
        }
    }

    fn now_ms() -> u32 {
        // Truncation is the wrapping millisecond stamp the demux compares.
        Instant::now().as_millis() as u32
    }

    pub(super) async fn run<D: Driver<'static>>(
        driver: D,
        cfg: UsbCfg,
        mode: UsbMode,
        shared: &'static UsbShared,
        log: &'static LogRing,
        to_uf2: fn() -> !,
    ) -> ! {
        static CONFIG_DESC: StaticCell<[u8; 256]> = StaticCell::new();
        static BOS_DESC: StaticCell<[u8; 64]> = StaticCell::new();
        static CONTROL_BUF: StaticCell<[u8; 64]> = StaticCell::new();
        static MSOS_DESC: StaticCell<[u8; 0]> = StaticCell::new();
        static CDC_STATE: StaticCell<State<'static>> = StaticCell::new();

        let mut ucfg = embassy_usb::Config::new(cfg.vid, cfg.pid);
        ucfg.manufacturer = Some(cfg.manufacturer);
        ucfg.product = Some(cfg.product);
        ucfg.serial_number = Some(cfg.serial);
        ucfg.max_power = 100;
        ucfg.max_packet_size_0 = PACKET as u8;

        let mut builder = embassy_usb::Builder::new(
            driver,
            ucfg,
            CONFIG_DESC.init([0; 256]),
            BOS_DESC.init([0; 64]),
            MSOS_DESC.init([]),
            CONTROL_BUF.init([0; 64]),
        );
        let cdc = CdcAcmClass::new(&mut builder, CDC_STATE.init(State::new()), PACKET as u16);
        // Debug images: a second interface that streams the trace (`crate::trace`).
        #[cfg(feature = "usb-trace")]
        let trace = {
            static TRACE_STATE: StaticCell<State<'static>> = StaticCell::new();
            CdcAcmClass::new(&mut builder, TRACE_STATE.init(State::new()), PACKET as u16)
        };
        let mut device = builder.build();
        let (tx, rx, control) = cdc.split_with_control();
        let dtr = Dtr::new();
        let link = join3(
            device.run(),
            write_task(tx, &dtr, mode, shared, log),
            read_task(rx, control, &dtr, mode, shared, to_uf2),
        );
        #[cfg(feature = "usb-trace")]
        let ((never, _, _), _) = embassy_futures::join::join(link, trace_task(trace)).await;
        #[cfg(not(feature = "usb-trace"))]
        let (never, _, _) = link.await;
        never
    }

    /// Streams the trace pipe to the second interface while a host holds it open. With no host
    /// the pipe fills and new lines are counted as lost.
    #[cfg(feature = "usb-trace")]
    async fn trace_task<'d, D: Driver<'d>>(mut class: CdcAcmClass<'d, D>) -> ! {
        let mut buf = [0u8; CHUNK];
        loop {
            class.wait_connection().await;
            loop {
                let n = crate::trace::PIPE.read(&mut buf).await;
                if class.write_packet(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    }

    /// Sends queued frames and console bytes, then (when routed) the log ring.
    async fn write_task<'d, D: Driver<'d>>(
        mut tx: Sender<'d, D>,
        dtr: &Dtr,
        mode: UsbMode,
        shared: &UsbShared,
        log: &LogRing,
    ) -> ! {
        let usb_log = cfg!(feature = "usb-log");
        let mut buf = [0u8; CHUNK];
        loop {
            tx.wait_connection().await;
            dtr.wait_on().await;
            if mode == UsbMode::Console {
                // A host tty echoes what it first reads before it can switch echo off; the
                // reader discards input in this window (decision 9). Flush after it.
                Timer::after_millis(u64::from(CONSOLE_QUIET_MS)).await;
            }
            while dtr.is_on() {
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
                        0 => match select(shared.tx.read(&mut buf), dtr.wait_off()).await {
                            Either::First(n) => n,
                            Either::Second(()) => break,
                        },
                        n => n,
                    },
                };
                // A host that stopped reading must not wedge the writer past a DTR drop.
                let sent = select(tx.write_packet(&buf[..n]), dtr.wait_off()).await;
                // Console replies can echo secrets (a password, a key): do not leave the packet.
                buf[..n].zeroize();
                match sent {
                    Either::First(Ok(())) => {
                        // Room appeared in the TX pipe: a role holding back output may go on.
                        if raises_on_drain(mode) {
                            MESH.raise(MeshEvent::LINK_RX);
                        }
                    }
                    Either::First(Err(_)) | Either::Second(()) => break,
                }
            }
        }
    }

    /// Reads the host's bytes into the demux and follows DTR and the line coding.
    async fn read_task<'d, D: Driver<'d>>(
        mut rx: Receiver<'d, D>,
        control: ControlChanged<'d>,
        dtr: &Dtr,
        mode: UsbMode,
        shared: &'static UsbShared,
        to_uf2: fn() -> !,
    ) -> ! {
        let mut demux = UsbDemux::new(mode);
        let mut sink = UsbSink(shared);
        let mut packet = [0u8; PACKET];
        loop {
            rx.wait_connection().await;
            loop {
                // Raw mode: leave the OUT endpoint unread (the host is NAKed) until the console
                // has room for a whole packet, so no byte is ever dropped.
                let next = async {
                    if mode == UsbMode::Raw {
                        while !rx_has_room(shared) {
                            shared.rx_drained.wait().await;
                        }
                    } else if mode == UsbMode::Companion {
                        // The same for frames: NAK the host while the ring is nearly full.
                        while !rx_frames_have_room(shared) {
                            shared.rx_drained.wait().await;
                        }
                    }
                    rx.read_packet(&mut packet).await
                };
                match select(next, control.control_changed()).await {
                    Either::First(Ok(n)) => demux.push(now_ms(), &packet[..n], &mut sink),
                    Either::First(Err(_)) => {
                        // The bus went away without a DTR drop (unplug, reset).
                        log::info!("usb: host gone");
                        host_closed(&mut demux, &mut sink, dtr, shared);
                        break;
                    }
                    Either::Second(()) => {
                        let on = control.dtr();
                        // ZephCore parity: the touch fires on a DTR change while the line coding
                        // is 1200 baud (this branch runs on a line-coding or DTR change; the
                        // check below sees the coding as it is at that moment).
                        if touch_enters_uf2(mode, rx.line_coding().data_rate()) {
                            log::warn!("usb: 1200-baud touch, entering UF2 bootloader");
                            Timer::after_millis(UF2_DELAY_MS).await;
                            to_uf2();
                        }
                        if on && !dtr.is_on() {
                            demux.on_dtr_rise(now_ms());
                            dtr.set(true);
                        } else if !on && dtr.is_on() {
                            log::info!("usb_dtr: DTR dropped");
                            host_closed(&mut demux, &mut sink, dtr, shared);
                        }
                    }
                }
            }
        }
    }

    /// The host closed the port: end the session, purge the queues and the TX ring.
    fn host_closed(demux: &mut UsbDemux, sink: &mut UsbSink<'_>, dtr: &Dtr, shared: &UsbShared) {
        dtr.set(false);
        demux.on_dtr_drop(sink);
        shared.purge();
    }
}

#[cfg(test)]
mod tests {
    use std::boxed::Box;
    use std::vec::Vec;

    use super::*;
    use crate::link::usb_demux::{UsbDemux, UsbMode};

    fn shared() -> &'static UsbShared {
        Box::leak(Box::new(UsbShared::new()))
    }

    fn fill_tx(s: &UsbShared, n: usize) {
        assert_eq!(write_all_that_fits(&s.tx, &std::vec![0u8; n]), n);
    }

    fn drain_tx(s: &UsbShared) -> Vec<u8> {
        let mut out = Vec::new();
        let mut b = [0u8; 256];
        while let Ok(n) = s.tx.try_read(&mut b) {
            out.extend_from_slice(&b[..n]);
        }
        out
    }

    fn connect(s: &'static UsbShared, text: bool) {
        UsbSink(s).session(LinkEvent::Connected, text);
        s.events.clear();
    }

    #[test]
    fn disconnected_by_default() {
        let mut l = UsbLink(shared());
        assert!(!l.is_connected() && !l.is_write_busy());
        assert_eq!(l.try_recv(), None);
        assert_eq!(l.take_event(), None);
    }

    #[test]
    fn send_writes_sync_length_and_payload() {
        let s = shared();
        let mut l = UsbLink(s);
        connect(s, false);
        assert_eq!(l.try_send(&[0x16, 7, 8]), Ok(()));
        assert_eq!(drain_tx(s), [b'>', 3, 0, 0x16, 7, 8]);
    }

    #[test]
    fn empty_frame_is_ok_and_writes_nothing() {
        let s = shared();
        let mut l = UsbLink(s);
        connect(s, false);
        assert_eq!(l.try_send(&[]), Ok(()));
        assert!(drain_tx(s).is_empty());
    }

    #[test]
    fn max_frame_is_carried_whole() {
        let s = shared();
        let mut l = UsbLink(s);
        connect(s, false);
        let f = [0x42u8; MAX_FRAME_SIZE];
        assert_eq!(l.try_send(&f), Ok(()));
        let out = drain_tx(s);
        assert_eq!(&out[..3], &[b'>', 176, 0]);
        assert_eq!(&out[3..], &f);
    }

    #[test]
    fn oversize_frame_is_dropped_not_retried() {
        let s = shared();
        let mut l = UsbLink(s);
        connect(s, false);
        assert_eq!(l.try_send(&[1u8; MAX_FRAME_SIZE + 1]), Ok(()));
        assert!(drain_tx(s).is_empty());
    }

    #[test]
    fn full_ring_refuses_whole_frames_and_never_tears() {
        let s = shared();
        let mut l = UsbLink(s);
        connect(s, false);
        let f = [9u8; 100];
        let mut sent = 0;
        while l.try_send(&f) == Ok(()) {
            sent += 1;
        }
        // 2048 / 103 = 19 frames; each one is whole.
        assert_eq!(sent, 2048 / 103);
        assert_eq!(s.tx.len(), sent * 103);
        // A small frame still fits the leftover space.
        let free = s.tx.free_capacity();
        assert!(free < 103);
        assert_eq!(l.try_send(&[1u8; 1]), Ok(()));
        assert_eq!(s.tx.len(), sent * 103 + 4);
        // Exactly len + 3 free is enough.
        drain_tx(s);
        fill_tx(s, 2048 - 13);
        assert_eq!(l.try_send(&[5u8; 10]), Ok(()));
        assert_eq!(s.tx.free_capacity(), 0);
        assert_eq!(l.try_send(&[5u8; 1]), Err(LinkBusy));
    }

    #[test]
    fn a_frame_across_the_ring_end_is_written_whole() {
        let s = shared();
        let mut l = UsbLink(s);
        connect(s, false);
        // Move the write position to 48 bytes before the end of the ring buffer.
        fill_tx(s, 2000);
        assert_eq!(drain_tx(s).len(), 2000);
        let f: Vec<u8> = (0..100).collect();
        assert_eq!(l.try_send(&f), Ok(()));
        let out = drain_tx(s);
        assert_eq!(&out[..3], &[b'>', 100, 0]);
        assert_eq!(&out[3..], &f[..]);
    }

    #[test]
    fn console_read_and_write_cross_the_ring_end() {
        let s = shared();
        let mut c = UsbConsole(s);
        fill_tx(s, 2040);
        assert_eq!(drain_tx(s).len(), 2040);
        c.write(&[7u8; 20]);
        assert_eq!(s.tx.len(), 20);
        // The input pipe the same way.
        assert_eq!(write_all_that_fits(&s.console_rx, &[1u8; 250]), 250);
        let mut b = [0u8; 250];
        assert_eq!(c.read(&mut b), 250);
        let data: Vec<u8> = (0..20).collect();
        assert_eq!(write_all_that_fits(&s.console_rx, &data), 20);
        let mut b = [0u8; 32];
        assert_eq!(c.read(&mut b), 20);
        assert_eq!(&b[..20], &data[..]);
    }

    #[test]
    fn busy_means_connected_with_fewer_than_179_free() {
        let s = shared();
        let l = UsbLink(s);
        fill_tx(s, 2048 - 178);
        // Not connected: never busy.
        assert!(!l.is_write_busy());
        connect(s, false);
        assert!(l.is_write_busy());
        drain_tx(s);
        fill_tx(s, 2048 - 179);
        assert!(!l.is_write_busy());
    }

    #[test]
    fn text_session_is_not_connected_and_not_busy() {
        let s = shared();
        let mut l = UsbLink(s);
        fill_tx(s, 2048);
        connect(s, true);
        assert!(s.link_up.load(Ordering::Relaxed));
        assert!(!l.is_connected() && !l.is_write_busy());
        // A frame still goes into the queue like ZephCore's write_frame, if there is room.
        s.tx.clear();
        assert_eq!(l.try_send(&[1]), Ok(()));
    }

    #[test]
    fn session_events_reach_the_link_for_text_sessions_too() {
        let s = shared();
        let mut l = UsbLink(s);
        UsbSink(s).session(LinkEvent::Connected, true);
        assert_eq!(l.take_event(), Some(LinkEvent::Connected));
        UsbSink(s).session(LinkEvent::Disconnected, true);
        assert_eq!(l.take_event(), Some(LinkEvent::Disconnected));
        assert_eq!(l.take_event(), None);
        assert!(!s.link_up.load(Ordering::Relaxed) && !s.text.load(Ordering::Relaxed));
    }

    /// A framed host request: `'<' lenLo lenHi payload`.
    fn wire(payload: &[u8]) -> Vec<u8> {
        let mut v = std::vec![b'<', payload.len() as u8, 0];
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn a_burst_of_small_requests_is_held_not_dropped() {
        let s = shared();
        let mut l = UsbLink(s);
        let mut d = UsbDemux::new(UsbMode::Companion);
        let mut sink = UsbSink(s);
        // 200 export-sized requests (a burst that lost 60 of 100), fed as the USB task does:
        // one 64-byte packet at a time, only while the ring has room, draining as the mesh does.
        let mut bytes = Vec::new();
        for i in 0..200u8 {
            bytes.extend_from_slice(&wire(&[0x16, i]));
        }
        let mut got = Vec::new();
        let mut gated = false;
        for packet in bytes.chunks(RX_PACKET) {
            if !rx_frames_have_room(s) {
                gated = true;
                while let Some(f) = l.try_recv() {
                    got.push(f[1]);
                }
            }
            d.push(0, packet, &mut sink);
        }
        while let Some(f) = l.try_recv() {
            got.push(f[1]);
        }
        assert!(gated, "the burst never filled the ring");
        assert_eq!(got, (0..200).collect::<Vec<u8>>());
    }

    #[test]
    fn at_least_a_dozen_small_frames_fit_before_the_gate_closes() {
        let s = shared();
        let mut d = UsbDemux::new(UsbMode::Companion);
        let mut sink = UsbSink(s);
        let mut held = 0;
        while rx_frames_have_room(s) {
            d.push(0, &wire(&[0x16, 1, 2]), &mut sink);
            held += 1;
        }
        // 4 bytes a frame, gate at 241 free: (512 - 241) / 4 plus the one that crossed it.
        assert!(held >= 12, "{held}");
    }

    #[test]
    fn frames_wrap_the_ring_and_a_torn_write_waits() {
        let s = shared();
        let mut l = UsbLink(s);
        let mut sink = UsbSink(s);
        // Walk the write position to 5 bytes before the ring end.
        assert_eq!(write_all_that_fits(&s.rx_frames, &[0u8; 507]), 507);
        assert_eq!(read_exact(&s.rx_frames, &mut [0u8; 507]), 507);
        let f: Vec<u8> = (1..=40).collect();
        sink.frame(&f);
        assert_eq!(l.try_recv().as_deref(), Some(&f[..]));
        assert_eq!(l.try_recv(), None);
        // A frame whose length byte is in but whose payload is only partly there is waited for.
        assert_eq!(write_all_that_fits(&s.rx_frames, &[3, 7]), 2);
        assert_eq!(l.try_recv(), None);
        assert_eq!(write_all_that_fits(&s.rx_frames, &[8, 9]), 2);
        assert_eq!(l.try_recv().as_deref(), Some(&[7u8, 8, 9][..]));
    }

    #[test]
    fn a_full_ring_drops_the_frame_that_does_not_fit_in_other_modes() {
        let s = shared();
        let mut l = UsbLink(s);
        let mut sink = UsbSink(s);
        let f = [1u8; 100];
        for _ in 0..5 {
            sink.frame(&f);
        }
        // 5 x 101 bytes held; the sixth would not fit in what is left.
        sink.frame(&[2u8; 7]);
        sink.frame(&[3u8; 7]);
        sink.frame(&[4u8; 7]);
        let mut n = 0;
        while let Some(x) = l.try_recv() {
            assert!(x[0] <= 4);
            n += 1;
        }
        assert_eq!(n, 5);
    }

    #[test]
    fn max_frame_and_empty_frame_round_trip() {
        let s = shared();
        let mut l = UsbLink(s);
        let mut sink = UsbSink(s);
        let f = [0x42u8; MAX_FRAME_SIZE];
        sink.frame(&f);
        sink.frame(&[]);
        sink.frame(&[0u8; MAX_FRAME_SIZE + 1]);
        assert_eq!(l.try_recv().as_deref(), Some(&f[..]));
        assert_eq!(l.try_recv().as_deref(), Some(&[][..]));
        assert_eq!(l.try_recv(), None);
    }

    #[test]
    fn demux_to_link_end_to_end() {
        let s = shared();
        let mut l = UsbLink(s);
        let mut c = UsbConsole(s);
        let mut d = UsbDemux::new(UsbMode::Companion);
        let mut sink = UsbSink(s);
        d.push(0, &[b'<', 2, 0, 0x16, 3], &mut sink);
        assert_eq!(l.take_event(), Some(LinkEvent::Connected));
        assert!(l.is_connected());
        assert_eq!(l.try_recv().as_deref(), Some(&[0x16u8, 3][..]));
        assert_eq!(l.try_recv(), None);
        // DTR drop: session ends, queues purge.
        d.push(1, &[b'<', 1, 0, 9], &mut sink);
        l.try_send(&[1]).unwrap();
        d.on_dtr_drop(&mut sink);
        s.purge();
        assert_eq!(l.take_event(), Some(LinkEvent::Disconnected));
        assert!(!l.is_connected());
        assert_eq!(l.try_recv(), None);
        assert!(drain_tx(s).is_empty());
        let mut b = [0u8; 8];
        assert_eq!(c.read(&mut b), 0);
    }

    #[test]
    fn console_reads_input_and_writes_output() {
        let s = shared();
        let mut c = UsbConsole(s);
        let mut d = UsbDemux::new(UsbMode::Console);
        d.push(0, b"hello", &mut UsbSink(s));
        let mut b = [0u8; 3];
        assert_eq!(c.read(&mut b), 3);
        assert_eq!(&b, b"hel");
        assert_eq!(c.read(&mut b), 2);
        assert_eq!(c.read(&mut b), 0);
        c.write(b"out");
        assert_eq!(drain_tx(s), b"out");
    }

    #[test]
    fn console_write_drops_what_does_not_fit() {
        let s = shared();
        let mut c = UsbConsole(s);
        c.write(&[1u8; 2000]);
        c.write(&[2u8; 100]);
        assert_eq!(s.tx.len(), 2048);
        c.write(b"more");
        assert_eq!(s.tx.len(), 2048);
    }

    #[test]
    fn console_input_pipe_drops_beyond_its_capacity() {
        let s = shared();
        let mut d = UsbDemux::new(UsbMode::Console);
        d.push(0, &[b'a'; CONSOLE_RX_LEN + 44], &mut UsbSink(s));
        assert_eq!(s.console_rx.len(), CONSOLE_RX_LEN);
    }

    #[test]
    fn purge_clears_every_queue() {
        let s = shared();
        assert_eq!(write_all_that_fits(&s.tx, b"x"), 1);
        assert_eq!(write_all_that_fits(&s.console_rx, b"y"), 1);
        UsbSink(s).frame(&[1]);
        s.purge();
        assert!(s.tx.is_empty() && s.console_rx.is_empty() && s.rx_frames.is_empty());
    }

    #[test]
    fn raw_mode_passes_bytes_untouched() {
        let s = shared();
        let mut d = UsbDemux::new(UsbMode::Raw);
        let mut sink = UsbSink(s);
        // DTR rising opens no discard window; a KISS frame (0xC0 ... 0xC0), text-looking bytes,
        // '<' and a would-be banner trigger all arrive as they are.
        d.on_dtr_rise(0);
        let data = [
            0xC0, 0x00, b'<', 3, 0, b'a', b'\r', 0x08, 0xDB, 0xDC, 0xC0, 0x7F,
        ];
        d.push(0, &data, &mut sink);
        assert_eq!(d.session(), None);
        let mut c = UsbConsole(s);
        let mut b = [0u8; 32];
        let n = c.read(&mut b);
        assert_eq!(&b[..n], &data);
        // Nothing was written back: no banner, no echo.
        assert!(drain_tx(s).is_empty());
        assert!(s.rx_frames.is_empty());
        // A DTR drop leaves the stream state alone and raises no session event.
        d.on_dtr_drop(&mut sink);
        assert!(s.events.is_empty());
    }

    #[test]
    fn raw_mode_with_a_slow_consumer_loses_nothing_and_keeps_order() {
        let s = shared();
        let mut d = UsbDemux::new(UsbMode::Raw);
        let mut sink = UsbSink(s);
        let mut c = UsbConsole(s);
        let src: Vec<u8> = (0..20_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
        let mut packets = src.chunks(RX_PACKET);
        let mut next = packets.next();
        let mut got = Vec::new();
        let mut b = [0u8; 37];
        let mut refused = 0u32;
        for turn in 0..100_000u32 {
            if got.len() == src.len() {
                break;
            }
            // The USB task reads a packet only while there is room for a whole one.
            if let Some(p) = next {
                if rx_has_room(s) {
                    d.push(0, p, &mut sink);
                    next = packets.next();
                } else {
                    refused += 1;
                }
            }
            // Slow consumer: 37 bytes every other turn, less than a packet's worth.
            if turn % 2 == 0 {
                let n = c.read(&mut b);
                got.extend_from_slice(&b[..n]);
            }
        }
        assert!(refused > 0, "back-pressure never engaged");
        assert!(s.console_rx.is_empty());
        assert_eq!(got, src);
    }

    #[test]
    fn raw_mode_carries_no_logs_and_raises_on_drain() {
        for (usb_log, up, text) in [(false, false, false), (true, true, true)] {
            assert!(!log_routed(UsbMode::Raw, usb_log, up, text));
        }
        assert!(raises_on_drain(UsbMode::Raw));
        assert!(!raises_on_drain(UsbMode::Console));
        assert!(!raises_on_drain(UsbMode::Companion));
    }

    #[test]
    fn the_1200_baud_touch_works_in_every_mode() {
        for m in [UsbMode::Console, UsbMode::Companion, UsbMode::Raw] {
            assert!(touch_enters_uf2(m, 1200));
            assert!(!touch_enters_uf2(m, 115_200));
        }
    }

    #[test]
    fn write_room_follows_the_tx_pipe() {
        let s = shared();
        let mut c = UsbConsole(s);
        assert_eq!(c.write_room(), 2048);
        c.write(&[1u8; 100]);
        assert_eq!(c.write_room(), 1948);
        // A role writing whole frames only when they fit never loses a byte.
        fill_tx(s, 1948 - 10);
        assert_eq!(c.write_room(), 10);
        assert!(c.write_room() < 11);
        c.write(&[2u8; 10]);
        assert_eq!(c.write_room(), 0);
        // Draining frees room again.
        let mut buf = [0u8; 64];
        let n = s.tx.try_read(&mut buf).unwrap();
        assert_eq!(c.write_room(), n);
        // A full pipe takes nothing more.
        fill_tx(s, n);
        c.write(b"lost");
        assert_eq!(c.write_room(), 0);
    }

    #[test]
    fn log_routing_rules() {
        // Console mode: always.
        assert!(log_routed(UsbMode::Console, false, false, false));
        // Companion: never without the feature.
        assert!(!log_routed(UsbMode::Companion, false, true, true));
        // Companion with usb-log: only in a text session.
        assert!(log_routed(UsbMode::Companion, true, true, true));
        assert!(!log_routed(UsbMode::Companion, true, true, false));
        assert!(!log_routed(UsbMode::Companion, true, false, true));
        assert!(!log_routed(UsbMode::Companion, true, false, false));
    }
}
