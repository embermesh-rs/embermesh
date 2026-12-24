//! The async LoRa chip interface every driver implements.

use crate::types::{
    CadParams, CadProbe, CadTx, ChipCaps, ChipHealth, ChipInfo, DcWindow, Irq, LoraHwCaps,
    ModemConfig, RxMeta, RxRead,
};

/// Async LoRa transceiver.
///
/// Call order: [`probe`](Self::probe) (read-only), [`init`](Self::init),
/// [`configure`](Self::configure), then any operation. Every operation
/// returns the chip to a defined mode (see each method).
///
/// IRQ handling is split in two so a service can `select` on the cancel-safe
/// half: [`wait_dio1`](Self::wait_dio1) only waits for the line and may be
/// dropped at any point; [`take_irq`](Self::take_irq) reads and clears and
/// must run to completion. [`wait_irq`](Self::wait_irq) is both in sequence.
// `async fn` in a public trait: generic callers cannot add a `Send` bound to
// the futures, and do not need one. For a concrete chip the futures are
// `Send` whenever its bus and pins are, which is what spawning the radio task
// on the InterruptExecutor requires (pinned by `run_future_is_send`).
#[allow(async_fn_in_trait)]
pub trait LoRaChip {
    /// Driver error.
    type Error: core::fmt::Debug;

    /// Whether [`cad_then_tx`](Self::cad_then_tx) can answer [`CadTx::Unsupported`]. A chip that
    /// always does its own listen-before-talk says `false`, which keeps the unused CAD-then-start
    /// path out of its images.
    const HOST_LBT: bool = true;

    /// Identify the chip without writing to it. No configuration command is
    /// sent before this returns `Ok`.
    async fn probe(&mut self) -> Result<ChipInfo, Self::Error>;

    /// Pulse the chip's reset line, which ends whatever it does even if it takes no command. The
    /// chip needs [`probe`](Self::probe) and [`init`](Self::init) afterwards. Default: nothing.
    async fn reset(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// One-time chip setup for the board wiring: TCXO, RF switch, regulator,
    /// IRQ routing. Requires a successful probe. Leaves the chip in standby.
    async fn init(&mut self, hw: &LoraHwCaps) -> Result<(), Self::Error>;

    /// Apply modem parameters. Leaves the chip in standby.
    async fn configure(&mut self, cfg: &ModemConfig) -> Result<(), Self::Error>;

    /// Whether a [`configure`](Self::configure) error says the parameters themselves were
    /// refused (no retry can apply them), as opposed to a bus or chip fault. The radio service
    /// then blocks transmit until a configuration asked for is applied.
    fn is_config_refused(_e: &Self::Error) -> bool {
        false
    }

    /// What a [`configure`](Self::configure) error says about the chip itself: other than `Good`,
    /// it did not answer, or lost what [`init`](Self::init) set, so that only a reset and a new
    /// `init` can help.
    fn error_health(_e: &Self::Error) -> ChipHealth {
        ChipHealth::Good
    }

    /// Enter continuous receive.
    async fn start_rx_continuous(&mut self) -> Result<(), Self::Error>;

    /// Wait until the IRQ line is asserted. Cancel-safe.
    async fn wait_dio1(&mut self) -> Result<(), Self::Error>;

    /// Read and clear the pending IRQs. Not cancel-safe.
    async fn take_irq(&mut self) -> Result<Irq, Self::Error>;

    /// Await an IRQ, then read and clear it.
    async fn wait_irq(&mut self) -> Result<Irq, Self::Error> {
        self.wait_dio1().await?;
        self.take_irq().await
    }

    /// Read the IRQ status without clearing anything (RX-busy gate polling).
    async fn irq_status(&mut self) -> Result<Irq, Self::Error>;

    /// Clear the given IRQ bits.
    async fn clear_irq(&mut self, irq: Irq) -> Result<(), Self::Error>;

    /// Read the frame announced by the last RX_DONE from
    /// [`take_irq`](Self::take_irq). Rejects CRC and header errors.
    async fn read_rx(&mut self, buf: &mut [u8; 255]) -> Result<RxMeta, Self::Error>;

    /// As [`read_rx`](Self::read_rx), but a frame that failed only its payload CRC (RX_DONE,
    /// valid header announcing a CRC, length 1..=255) is read and returned as
    /// [`RxRead::Damaged`]. Any other error is an error as in `read_rx`. Default: `read_rx`,
    /// every frame clean.
    async fn read_rx_any(&mut self, buf: &mut [u8; 255]) -> Result<RxRead, Self::Error> {
        self.read_rx(buf).await.map(RxRead::Clean)
    }

    /// Run one CAD. `true` means activity (busy). Leaves the chip in standby.
    async fn cad(&mut self, p: &CadParams) -> Result<bool, Self::Error>;

    /// Load `data` and start transmitting; completion is a TX_DONE IRQ.
    async fn start_tx(&mut self, data: &[u8]) -> Result<(), Self::Error>;

    /// Enter standby, RF switch off.
    async fn standby(&mut self) -> Result<(), Self::Error>;

    /// Instantaneous RSSI in dBm (meaningful in RX).
    async fn rssi_inst(&mut self) -> Result<i16, Self::Error>;

    /// Reset a jammed AGC. Leaves the chip in standby. Default: nothing.
    async fn agc_reset(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Select boosted (`true`) or power-saving RX gain; applied at once if
    /// the chip is receiving, else on the next RX entry. Default: nothing
    /// (a chip without the feature).
    async fn set_rx_boosted(&mut self, _on: bool) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Whether the board wires an external FEM's receive-path select (ZephCore's
    /// `lna-bypass-gpios`), so [`set_fem_rx_gain`](Self::set_fem_rx_gain) can act. Default: no.
    fn fem_rx_gain_supported(&self) -> bool {
        false
    }

    /// Routes receive through the external FEM's LNA (`true`) or its bypass path (`false`);
    /// returns whether the board can (ZephCore's `setFemRxEnable`). Transmit is unaffected.
    /// Default: nothing, `false`.
    fn set_fem_rx_gain(&mut self, _on: bool) -> bool {
        false
    }

    /// Health check of a chip in RX, a few bytes of SPI: does it answer, and does it still hold
    /// what `init` and `configure` gave it? The service asks at each noise-floor sample, when the
    /// chip is awake anyway. A failed read counts as [`ChipHealth::NoAnswer`]. Default: no check.
    async fn check(&mut self) -> Result<ChipHealth, Self::Error> {
        Ok(ChipHealth::Unsupported)
    }

    /// Enter the lowest-power sleep for power-off: no retention, no wake
    /// source but a reset. The chip must not be used afterwards without
    /// `probe` and `init`. Default: nothing.
    async fn sleep(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Duty-cycled RX (SetRxDutyCycle, StopTimerOnPreamble, IRQs as in
    /// continuous RX). `Ok(true)`: cycling. `Ok(false)`: unsupported, and
    /// continuous RX was entered instead.
    async fn start_rx_duty_cycle(&mut self, _w: &DcWindow) -> Result<bool, Self::Error> {
        self.start_rx_continuous().await.map(|()| false)
    }

    /// Parked check for the watchdog: true only if the chip is awake, in RX,
    /// with PREAMBLE_DETECTED and no HEADER_VALID. Must never wake a sleeping
    /// chip. Default: `false`.
    async fn dc_parked(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }

    /// Calibration probe: one CAD with `p`; on detection, enter single RX with
    /// `rx_timeout_ms` and return [`CadProbe::Busy`] (RX_DONE or TIMEOUT
    /// follows). [`CadProbe::Free`] leaves the chip in standby.
    async fn cad_probe(
        &mut self,
        _p: &CadParams,
        _rx_timeout_ms: u32,
    ) -> Result<CadProbe, Self::Error> {
        Ok(CadProbe::Unsupported)
    }

    /// Chip-side listen-before-talk: CAD, then transmit `data` if the channel
    /// is clear. [`CadTx::Started`] means the chip is transmitting (TX_DONE or
    /// TIMEOUT follows); [`CadTx::Busy`] leaves it in standby;
    /// [`CadTx::Unsupported`] means nothing was sent and the caller uses CAD
    /// then [`start_tx`](Self::start_tx). After an error the chip may still be
    /// transmitting: the caller calls [`standby`](Self::standby).
    async fn cad_then_tx(&mut self, _p: &CadParams, _data: &[u8]) -> Result<CadTx, Self::Error> {
        Ok(CadTx::Unsupported)
    }

    /// Redo the temperature-dependent calibrations. Leaves the chip in standby; the caller
    /// restarts RX. Only chips with `ChipCaps::image_cal_on_temp` are asked. Default: nothing.
    async fn recalibrate(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Times the driver healed itself out of a knocked duty cycle (diagnostics).
    fn dc_heals(&self) -> u32 {
        0
    }

    /// Chip properties the layer above needs.
    fn caps(&self) -> ChipCaps;

    /// Base CAD detection peak of the current modem configuration for a CAD of `symbols` symbols;
    /// 0 when not configured or without CAD. Default: `ChipCaps::cad_base_peak` for every length.
    fn cad_base_peak(&self, _symbols: u8) -> u8 {
        self.caps().cad_base_peak
    }

    /// Diagnostics `(packet-status retries, frames delivered with RSSI raw 0)`; chips that do
    /// not track them report zeros.
    fn rx_diag(&self) -> (u32, u32) {
        (0, 0)
    }
}
