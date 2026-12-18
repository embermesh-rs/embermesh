//! The Heltec WiFi LoRa 32 V4 and V4-R8 front end: the FEM's supply, its probe and its enable.
//!
//! Sources: ZephCore `boards/esp32/heltec_wifi_lora32_v4` (V4.2, GC1109: `fem_power` GPIO7,
//! `antenna-enable-gpios` GPIO2, `tx-enable-gpios` GPIO46), `heltec_wifi_lora32_v43` and
//! `heltec_wifi_lora32_v4_r8` (KCT8103L: GPIO7, GPIO2, `lna-bypass-gpios` GPIO5; both devicetrees
//! document the GPIO2 pull that tells the two apart), and upstream MeshCore
//! `variants/heltec_v4/platformio.ini` (`P_LORA_PA_POWER=7`, `P_LORA_GC1109_PA_EN=2`,
//! `P_LORA_GC1109_PA_TX_EN=46`, `P_LORA_KCT8103L_PA_CSD=2`, `P_LORA_KCT8103L_PA_CTX=5`) with its
//! `LoRaFEMControl`, which probes the part at boot.
//!
//! One V4 image serves the V4.2 (GC1109) and the V4.3 (KCT8103L). [`bring_up`]:
//!
//! 1. VFEM (GPIO7) high: the FEM's LDO on.
//! 2. 1 ms for the supply.
//! 3. GPIO2 (CSD) read [`FEM_PROBE_READS`] times as an input without pull, never driven before,
//!    a few microseconds apart; the majority decides ([`fem_from_reads`]): high means the
//!    board's pull-up, a KCT8103L; low its pull-down, a GC1109. Reads that disagree log a warning.
//! 4. The part's control line driven low: the KCT8103L's CTX (GPIO5, LNA in circuit) handed to the
//!    radio as `lna_bypass`, or the GC1109's CPS (GPIO46, receive path) as `tx_en`. The other
//!    part's line is never touched: on a V4.3 GPIO46 stays as reset left it, on a V4.2 GPIO5.
//! 5. CSD (GPIO2) high, held for the whole run.
//!
//! The V4-R8 always carries the KCT8103L: it runs the probe only for the log and drives the
//! KCT8103L's lines whatever it reads. Before deep sleep the control line, CSD and VFEM go low
//! (in that order), held at the pad.
//!
//! `radio.fem.rxgain` drives CTX through the radio driver's `lna_bypass` on the KCT8103L as on
//! the T096; the GC1109 has no such line, so the setting answers unsupported there.

use core::sync::atomic::{AtomicU8, Ordering};

use esp_hal::delay::Delay;
use esp_hal::gpio::{AnyPin, Input, InputConfig, Level, Output, OutputConfig, Pull};
use log::{info, warn};

use crate::pure::board_hw::{
    FEM_CPS_GPIO, FEM_CTX_GPIO, FEM_PROBE_READS, FemKind, fem_from_probe, fem_from_reads,
    reads_disagree,
};

/// How long the FEM's supply gets before the probe reads CSD, microseconds (MeshCore's
/// `LoRaFEMControl` waits 1 ms; ZephCore's T096 regulator `startup-delay-us` is the same).
const VFEM_SETTLE_US: u32 = 1_000;

/// Gap between two reads of CSD, microseconds.
const READ_GAP_US: u32 = 5;

/// How many of the reads were high (valid when `PROBED` is set).
static HIGH_READS: AtomicU8 = AtomicU8::new(0);

/// What the probe saw, for the boot log (the logger is not up while the board is taken): the
/// flags below, 0 when no probe ran.
static PROBE: AtomicU8 = AtomicU8::new(0);
/// A probe ran.
const PROBED: u8 = 1 << 7;
/// CSD read high (the majority of the reads).
const READ_HIGH: u8 = 1 << 0;
/// The part in use is the GC1109.
const USING_GC1109: u8 = 1 << 1;
/// The board fixes the part (the V4-R8).
const FIXED: u8 = 1 << 2;

/// The FEM's lines for the radio driver, and the one to drop before deep sleep.
#[derive(Debug, Default)]
pub struct FemLines {
    /// The GC1109's CPS (GPIO46), low.
    pub tx_en: Option<Output<'static>>,
    /// The KCT8103L's CTX (GPIO5), low.
    pub lna_bypass: Option<Output<'static>>,
    /// The control line driven, low before deep sleep (`BoardParts::off_pin`).
    pub off_pin: Option<(u8, Level)>,
}

/// Powers the FEM, probes it and enables it, as the module docs describe. `ctx` is GPIO5 and
/// `cps` GPIO46 where the board has those lines to the FEM; `fixed` is the part a board always
/// carries (the V4-R8), `None` to take the probe's answer (the V4). A part whose line was not
/// handed over leaves the FEM's control line undriven (a board-module bug; the R8 passes no
/// `cps` and is fixed to the KCT8103L).
pub fn bring_up(
    vfem: AnyPin<'static>,
    mut csd: AnyPin<'static>,
    ctx: Option<AnyPin<'static>>,
    cps: Option<AnyPin<'static>>,
    fixed: Option<FemKind>,
) -> FemLines {
    // esp-hal's `Output` has no `Drop`: VFEM and CSD stay driven for the whole run after their
    // drivers go out of scope here. Deep sleep takes them back from the spec's `off_pins`.
    let _vfem = Output::new(vfem, Level::High, OutputConfig::default());
    Delay::new().delay_micros(VFEM_SETTLE_US);
    let high_reads = {
        let probe = Input::new(csd.reborrow(), InputConfig::default().with_pull(Pull::None));
        let delay = Delay::new();
        let mut high = 0u8;
        for i in 0..FEM_PROBE_READS {
            if i != 0 {
                delay.delay_micros(READ_GAP_US);
            }
            high += u8::from(probe.is_high());
        }
        high
    };
    let probed = fem_from_reads(high_reads, FEM_PROBE_READS);
    let read_high = probed == FemKind::Kct8103l;
    HIGH_READS.store(high_reads, Ordering::Relaxed);
    let kind = fixed.unwrap_or(probed);
    let mut lines = FemLines::default();
    match kind {
        FemKind::Kct8103l => {
            if let Some(pin) = ctx {
                lines.lna_bypass = Some(Output::new(pin, Level::Low, OutputConfig::default()));
                lines.off_pin = Some((FEM_CTX_GPIO, Level::Low));
            }
        }
        FemKind::Gc1109 => {
            if let Some(pin) = cps {
                lines.tx_en = Some(Output::new(pin, Level::Low, OutputConfig::default()));
                lines.off_pin = Some((FEM_CPS_GPIO, Level::Low));
            }
        }
    }
    let _csd = Output::new(csd, Level::High, OutputConfig::default());
    let mut seen = PROBED;
    if read_high {
        seen |= READ_HIGH;
    }
    if kind == FemKind::Gc1109 {
        seen |= USING_GC1109;
    }
    if fixed.is_some() {
        seen |= FIXED;
    }
    PROBE.store(seen, Ordering::Relaxed);
    lines
}

/// Logs the probe's result, once the logger is up (nothing on a board without the probe).
pub fn log_probe() {
    let seen = PROBE.load(Ordering::Relaxed);
    if seen & PROBED == 0 {
        return;
    }
    let read_high = seen & READ_HIGH != 0;
    let probed = fem_from_probe(read_high);
    let high_reads = HIGH_READS.load(Ordering::Relaxed);
    if reads_disagree(high_reads, FEM_PROBE_READS) {
        warn!(
            "fem: CSD reads disagree: {} high, {} low of {}; the majority decides",
            high_reads,
            FEM_PROBE_READS - high_reads,
            FEM_PROBE_READS
        );
    }
    let using = if seen & USING_GC1109 != 0 {
        FemKind::Gc1109
    } else {
        FemKind::Kct8103l
    };
    info!(
        "fem: CSD read {} at boot: {}; driving the {}",
        if read_high { "high" } else { "low" },
        probed.label(),
        using.label()
    );
    if seen & FIXED != 0 && probed != using {
        warn!(
            "fem: the probe reads a {} on a board that carries the {}",
            probed.label(),
            using.label()
        );
    }
}
