//! The wired link: the ESP32-S3's USB-Serial-JTAG, or UART0 behind a board's USB-to-UART bridge
//! (the Heltec V3's CP2102), into `em_app::link::serial_run`.
//!
//! The servers' console, the KISS modem, the companion's USB frames and the fault console all run
//! on it; the board's spec (`BoardSpec::wired`) says which peripheral carries it.
//!
//! On UART0 the link runs on an interrupt executor of its own (software interrupt 2, priority 1,
//! below the radio's), so a busy main executor does not leave the 128-byte receive FIFO to
//! overflow at 115200 baud; the task is woken when 32 bytes are waiting. A UART always drains, so
//! the no-host handling below is the USB-Serial-JTAG's only. Received bytes can still be lost
//! while interrupts are off (a flash erase), as on any UART without flow control: the link counts
//! it as a read error and the demux resynchronises on the next frame.
//!
//! The
//! USB-Serial-JTAG holds TX data until a host reads it, so with no host attached a write would
//! block forever: [`JtagTx`] gives up on a chunk after [`TX_TIMEOUT_MS`] without progress, drops
//! it and reports it written (counted in [`tx_dropped`]), so the link task keeps draining.
//!
//! After that first timeout the host counts as absent: every later write is dropped whole, at
//! once, instead of each one waiting for its own timeout and being cut at a different place. The
//! host counts as present again only when the hardware FIFO has drained (the host read it) and the
//! last dropped write emptied the link's TX queue: sending resumes with the next thing queued
//! after that, never with the rest of something already cut. That decision is [`HostGate`], at
//! the top of this file so the host tests compile it; the driver side is in `hw`.
//!
//! This narrows the damage of a host that stops reading; it does not remove it. The write that
//! timed out may have left the start of a frame in the 64-byte FIFO, and the host reads that
//! head when it comes back, followed by the next whole frame. A companion host resynchronises on
//! the next frame start; a console shows a cut line. Writing a frame only when the FIFO has room
//! for all of it is not possible here: the FIFO holds 64 bytes, a companion frame up to 179 with
//! its header, and the link's TX queue (`em_app`'s byte pipe) does not keep frame boundaries.

/// Whether output goes to the host: open until a chunk is lost, then closed until the host has
/// drained the FIFO and the next write starts something new.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HostGate {
    /// A chunk was lost and the host has not drained the FIFO since.
    absent: bool,
    /// The last lost chunk left the TX queue empty: the next write starts something new.
    at_boundary: bool,
}

impl HostGate {
    /// A gate with the host present.
    pub(crate) const fn new() -> Self {
        Self {
            absent: false,
            at_boundary: false,
        }
    }

    /// Whether the host counts as absent.
    pub(crate) const fn absent(&self) -> bool {
        self.absent
    }

    /// Before a write: whether to send it. An absent host counts as present again when the
    /// FIFO has room (`fifo_free`: the host read it) and the write starts something new.
    pub(crate) fn admit(&mut self, fifo_free: bool) -> bool {
        if self.absent && self.at_boundary && fifo_free {
            self.absent = false;
        }
        !self.absent
    }

    /// A chunk was lost (dropped while absent, or timed out). `queue_empty`: nothing else is
    /// queued after it, so nothing of what was cut is left to send.
    pub(crate) fn lost(&mut self, queue_empty: bool) {
        self.absent = true;
        self.at_boundary = queue_empty;
    }
}

#[cfg(target_os = "none")]
pub use hw::{JtagRx, JtagTx, TX_TIMEOUT_MS, WiredHw, host_absent, sof_frame, start, tx_dropped};

#[cfg(target_os = "none")]
mod hw {
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use em_app::link::{UsbMode, serial_run};
    use embassy_executor::Spawner;
    use embassy_time::{Duration, with_timeout};
    use embedded_io_async::{ErrorType, Read, Write};
    use esp_hal::Async;
    use esp_hal::gpio::{Input, InputConfig, Pull};
    use esp_hal::interrupt::Priority;
    use esp_hal::peripherals::{FROM_CPU_INTR2, UART0, USB_DEVICE};
    use esp_hal::uart::{Config, RxConfig, Uart};
    use esp_hal::usb::usb_serial_jtag::{UsbSerialJtag, UsbSerialJtagRx, UsbSerialJtagTx};
    use esp_rtos::embassy::InterruptExecutor;
    use log::error;
    use static_cell::StaticCell;

    use super::HostGate;
    use crate::board::Uart0Pins;
    use crate::{LOG, USB};

    /// The receive FIFO level (of 128 bytes) that wakes the UART link: low, so the task drains
    /// it long before it overflows (esp-hal's default, 120, leaves 8 bytes, under a millisecond
    /// at 115200 baud).
    const UART_RX_WAKE_LEVEL: u16 = 32;

    /// The peripheral the wired link runs on, as the board's spec says.
    pub enum WiredHw {
        /// The USB-Serial-JTAG.
        UsbJtag(USB_DEVICE<'static>),
        /// UART0 on the board's pins, with the software interrupt of its executor.
        Uart0 {
            /// UART0.
            uart: UART0<'static>,
            /// GPIO43 (TX) and GPIO44 (RX).
            pins: Uart0Pins,
            /// Line rate, baud.
            baud: u32,
            /// The executor's software interrupt.
            sw: FROM_CPU_INTR2<'static>,
        },
    }

    impl core::fmt::Debug for WiredHw {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            match self {
                Self::UsbJtag(_) => f.write_str("UsbJtag"),
                Self::Uart0 { baud, .. } => f.debug_struct("Uart0").field("baud", baud).finish(),
            }
        }
    }

    /// A write or flush that makes no progress for this long is dropped.
    pub const TX_TIMEOUT_MS: u64 = 50;

    /// Chunks dropped because no host drained the port.
    static TX_DROPPED: AtomicU32 = AtomicU32::new(0);

    /// Mirrors the link's [`HostGate`] for [`host_absent`].
    static HOST_ABSENT: AtomicBool = AtomicBool::new(false);

    /// Chunks dropped so far because no host was reading.
    pub fn tx_dropped() -> u32 {
        TX_DROPPED.load(Ordering::Relaxed)
    }

    /// Whether the link currently drops its output because no host reads it.
    pub fn host_absent() -> bool {
        HOST_ABSENT.load(Ordering::Relaxed)
    }

    /// Whether the TX FIFO has room: after a packet is committed it reads 0 until the host has
    /// read that packet. Only read, never written: committing (`WR_DONE`, as `flush_tx_nb`
    /// does) clears it again at once, so a probe that commits never sees the host drain.
    fn fifo_free() -> bool {
        USB_DEVICE::regs()
            .ep1_conf()
            .read()
            .serial_in_ep_data_free()
            .bit_is_set()
    }

    /// The USB start-of-frame counter (11 bits): it moves every millisecond while a host has the
    /// bus up, and stands still with no cable or a suspended bus.
    pub fn sof_frame() -> u16 {
        USB_DEVICE::regs()
            .fram_num()
            .read()
            .sof_frame_index()
            .bits()
    }

    /// The receive half of the USB-Serial-JTAG.
    pub struct JtagRx(UsbSerialJtagRx<'static, Async>);

    /// The transmit half of the USB-Serial-JTAG, with the no-host timeout.
    pub struct JtagTx {
        tx: UsbSerialJtagTx<'static, Async>,
        gate: HostGate,
    }

    impl core::fmt::Debug for JtagRx {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("JtagRx").finish_non_exhaustive()
        }
    }

    impl core::fmt::Debug for JtagTx {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("JtagTx").finish_non_exhaustive()
        }
    }

    /// The driver's error type.
    type JtagError = <UsbSerialJtagTx<'static, Async> as ErrorType>::Error;

    impl ErrorType for JtagRx {
        type Error = JtagError;
    }

    impl ErrorType for JtagTx {
        type Error = JtagError;
    }

    impl Read for JtagRx {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let n = Read::read(&mut self.0, buf).await;
            // Someone is typing at the node: the light-sleep window opens again.
            #[cfg(feature = "light-sleep")]
            if matches!(n, Ok(n) if n > 0) {
                crate::power::note_activity();
            }
            n
        }
    }

    impl JtagTx {
        /// A chunk is lost: counted, and the host counts as absent until it drains the FIFO.
        fn lost(&mut self) {
            TX_DROPPED.fetch_add(1, Ordering::Relaxed);
            // The chunk was taken from the queue before this write: an empty queue now means
            // nothing of what was cut is left.
            self.gate.lost(USB.tx.is_empty());
            HOST_ABSENT.store(true, Ordering::Relaxed);
        }
    }

    impl Write for JtagTx {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            if !self.gate.admit(fifo_free()) {
                self.lost();
                return Ok(buf.len());
            }
            HOST_ABSENT.store(false, Ordering::Relaxed);
            match with_timeout(
                Duration::from_millis(TX_TIMEOUT_MS),
                Write::write(&mut self.tx, buf),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => {
                    self.lost();
                    Ok(buf.len())
                }
            }
        }

        async fn flush(&mut self) -> Result<(), Self::Error> {
            if self.gate.absent() {
                return Ok(());
            }
            match with_timeout(
                Duration::from_millis(TX_TIMEOUT_MS),
                Write::flush(&mut self.tx),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => {
                    self.lost();
                    Ok(())
                }
            }
        }
    }

    /// The link task. Never returns.
    #[embassy_executor::task]
    async fn jtag_task(rx: JtagRx, tx: JtagTx, mode: UsbMode) -> ! {
        serial_run::<true, _, _>(rx, tx, mode, &USB, &LOG).await
    }

    /// [`jtag_task`] for a role without apps, whose image then carries no frame decoder.
    #[embassy_executor::task]
    async fn jtag_console_task(rx: JtagRx, tx: JtagTx, mode: UsbMode) -> ! {
        serial_run::<false, _, _>(rx, tx, mode, &USB, &LOG).await
    }

    /// The UART link: opens UART0 at `baud` on `pins` and runs the link. Never returns; a
    /// UART that cannot be set up leaves the node without a wired link (logged; BLE and the mesh
    /// run on). The driver is made here, on the executor that runs it: esp-hal's async UART
    /// halves cannot be sent to another executor.
    async fn uart_link<const APPS: bool>(
        uart: UART0<'static>,
        pins: Uart0Pins,
        baud: u32,
        mode: UsbMode,
    ) -> ! {
        let cfg = Config::default()
            .with_baudrate(baud)
            .with_rx(RxConfig::default().with_fifo_full_threshold(UART_RX_WAKE_LEVEL));
        let uart = match Uart::new(uart, cfg) {
            Ok(u) => u,
            Err(e) => {
                error!("wired: UART0 at {baud} baud refused: {e:?}");
                loop {
                    embassy_time::Timer::after_secs(3_600).await;
                }
            }
        };
        // The bridge drives RX; the pull-up keeps an unpowered bridge from reading as noise.
        let rx = Input::new(pins.rx, InputConfig::default().with_pull(Pull::Up));
        let (rx, tx) = uart.with_tx(pins.tx).with_rx(rx).into_async().split();
        serial_run::<APPS, _, _>(rx, tx, mode, &USB, &LOG).await
    }

    /// The UART link task.
    #[embassy_executor::task]
    async fn uart_task(uart: UART0<'static>, pins: Uart0Pins, baud: u32, mode: UsbMode) -> ! {
        uart_link::<true>(uart, pins, baud, mode).await
    }

    /// [`uart_task`] for a role without apps, as [`jtag_console_task`].
    #[embassy_executor::task]
    async fn uart_console_task(
        uart: UART0<'static>,
        pins: Uart0Pins,
        baud: u32,
        mode: UsbMode,
    ) -> ! {
        uart_link::<false>(uart, pins, baud, mode).await
    }

    /// Takes the link's peripheral and spawns the link in `mode`: the USB-Serial-JTAG on
    /// `spawner`, UART0 on an interrupt executor of its own. `apps`: the role has a Companion mode,
    /// whatever `mode` is now. Call once. Inlined, so that an image whose board's link and role are
    /// known at its call site carries only that link's code.
    #[inline(always)]
    pub fn start(spawner: Spawner, hw: WiredHw, mode: UsbMode, apps: bool) {
        match hw {
            WiredHw::UsbJtag(usb) => start_jtag(spawner, usb, mode, apps),
            WiredHw::Uart0 {
                uart,
                pins,
                baud,
                sw,
            } => {
                static EXECUTOR: StaticCell<InterruptExecutor<2>> = StaticCell::new();
                let spawner = EXECUTOR
                    .init(InterruptExecutor::new(sw))
                    .start(Priority::Priority1);
                let spawned = if apps {
                    uart_task(uart, pins, baud, mode).map(|t| spawner.spawn(t))
                } else {
                    uart_console_task(uart, pins, baud, mode).map(|t| spawner.spawn(t))
                };
                if let Err(e) = spawned {
                    error!("cannot spawn the UART link: {e:?}");
                }
            }
        }
    }

    /// Takes the USB-Serial-JTAG and spawns the link in `mode`.
    #[inline(always)]
    fn start_jtag(spawner: Spawner, usb: USB_DEVICE<'static>, mode: UsbMode, apps: bool) {
        let (rx, tx) = UsbSerialJtag::new(usb).into_async().split();
        // The driver holds two wake locks for its whole life, which would forbid light sleep.
        #[cfg(feature = "light-sleep")]
        crate::power::adopt_usb_locks();
        let tx = JtagTx {
            tx,
            gate: HostGate::new(),
        };
        let spawned = if apps {
            jtag_task(JtagRx(rx), tx, mode).map(|t| spawner.spawn(t))
        } else {
            jtag_console_task(JtagRx(rx), tx, mode).map(|t| spawner.spawn(t))
        };
        if let Err(e) = spawned {
            error!("cannot spawn the USB link: {e:?}");
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::HostGate;

    #[test]
    fn a_new_gate_sends() {
        let mut g = HostGate::new();
        assert!(g.admit(false));
        assert!(!g.absent());
    }

    #[test]
    fn a_lost_chunk_closes_the_gate_until_the_fifo_drains() {
        let mut g = HostGate::new();
        g.lost(true);
        assert!(g.absent());
        // Nobody read the FIFO: still dropping.
        assert!(!g.admit(false));
        // The host read it, and the last lost chunk left nothing queued: open again.
        assert!(g.admit(true));
        assert!(!g.absent());
        assert!(g.admit(false), "a present host is not gated on the FIFO");
    }

    #[test]
    fn the_gate_stays_closed_while_the_rest_of_a_cut_queue_drains() {
        let mut g = HostGate::new();
        // Lost with more queued behind it (the rest of a frame).
        g.lost(false);
        // The host is back, but this write would be the rest of the cut output.
        assert!(!g.admit(true));
        g.lost(false);
        assert!(!g.admit(true));
        // The dropped write emptied the queue: the next one starts something new.
        g.lost(true);
        assert!(g.admit(true));
    }

    #[test]
    fn a_drained_fifo_alone_does_not_reopen_mid_queue() {
        let mut g = HostGate::new();
        g.lost(true);
        assert!(!g.admit(false));
        // A write dropped while closed that leaves more queued moves the boundary on.
        g.lost(false);
        assert!(!g.admit(true));
    }

    #[test]
    fn a_timeout_while_present_closes_again() {
        let mut g = HostGate::new();
        g.lost(true);
        assert!(g.admit(true));
        g.lost(true);
        assert!(g.absent());
        assert!(!g.admit(false));
    }
}
