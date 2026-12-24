//! Dev only, never shipped: RAK3112 radio bring-up on the lab channel.
//!
//! Probes the SX1262 (version, status), then runs the real radio path (`radio::build`, the radio
//! executor, `RadioPort`) on the lab channel, logging every received frame. After
//! `TX_AFTER_SECS` it sends one advert-sized test frame on the same channel. It never transmits
//! on any other frequency, never touches the flash data windows and logs over the
//! USB-Serial-JTAG (esp-println).
//!
//! The channel is not in the source: set the build-time variable `EM_TEST_RADIO` to
//! `freq_mhz,bw_khz,sf,cr` (for example `EM_TEST_RADIO=<mhz>,500,11,5`, MHz with up to six
//! decimals, CR as the denominator 5..=8). The build fails if it is unset or malformed. The bin
//! needs the `radio-test` feature, so plain builds skip it:
//!
//! `EM_TEST_RADIO=<mhz>,500,11,5 cargo build --release --features radio-test --bin radio_test_esp`
#![no_std]
#![no_main]

use core::sync::atomic::Ordering;

use em_app::TX_LED;
use em_radio::timing::preamble_len_for_sf;
use em_radio::{LoRaChip, ModemConfig, RadioPort, radio_split};
use embassy_executor::Spawner;
use embassy_time::{Instant, Timer};
use esp_hal::clock::CpuClock;
use fw_esp::board::{BoardDef, led_task};
use fw_esp::boards::Rak3112;
use fw_esp::chip::radio::{RADIO_SHARED, build_chip, radio_task, start_radio_executor};
use log::{error, info};
use meshcore::radio::{Radio, TxOutcome};
use static_cell::StaticCell;

fw_esp::app_desc!("embermesh-radio-test");

/// The lab channel, from `EM_TEST_RADIO`. The only frequency this image may use.
const LAB: ModemConfig = parse_lab(env!(
    "EM_TEST_RADIO",
    "set EM_TEST_RADIO=freq_mhz,bw_khz,sf,cr to build radio_test_esp"
));

/// Parses a decimal number of at most `frac` fractional digits, scaled by `10^frac`.
const fn scaled(b: &[u8], frac: u32) -> u32 {
    let mut v: u32 = 0;
    let mut seen_dot = false;
    let mut digits = 0;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'.' && !seen_dot {
            seen_dot = true;
        } else if c.is_ascii_digit() {
            if seen_dot {
                digits += 1;
            }
            assert!(digits <= frac, "too many decimals in EM_TEST_RADIO");
            v = v * 10 + (c - b'0') as u32;
        } else {
            panic!("bad character in EM_TEST_RADIO");
        }
        i += 1;
    }
    assert!(!b.is_empty(), "empty field in EM_TEST_RADIO");
    while digits < frac {
        v *= 10;
        digits += 1;
    }
    v
}

/// Parses `freq_mhz,bw_khz,sf,cr` at compile time.
const fn parse_lab(s: &str) -> ModemConfig {
    let b = s.as_bytes();
    let mut field = [(0usize, 0usize); 4];
    let (mut n, mut start, mut i) = (0, 0, 0);
    while i <= b.len() {
        if i == b.len() || b[i] == b',' {
            assert!(n < 4, "EM_TEST_RADIO has more than four fields");
            field[n] = (start, i);
            n += 1;
            start = i + 1;
        }
        i += 1;
    }
    assert!(n == 4, "EM_TEST_RADIO needs freq_mhz,bw_khz,sf,cr");
    let (b0, b1, b2, b3) = (
        b.split_at(field[0].1).0,
        b.split_at(field[1].1).0.split_at(field[1].0).1,
        b.split_at(field[2].1).0.split_at(field[2].0).1,
        b.split_at(field[3].1).0.split_at(field[3].0).1,
    );
    let sf = scaled(b2, 0);
    let cr = scaled(b3, 0);
    assert!(
        sf >= 5 && sf <= 12 && cr >= 5 && cr <= 8,
        "sf or cr out of range"
    );
    ModemConfig {
        freq_hz: scaled(b0, 6),
        bw_hz: scaled(b1, 3),
        sf: sf as u8,
        cr: cr as u8,
        // Bench test next to the other nodes: well below the 22 dBm the board allows.
        tx_power_dbm: 10,
        sync_word: 0x12,
        preamble_len: 16,
    }
}

/// The USB-Serial-JTAG drops output until a host opens the port: time for a monitor to attach.
const ATTACH_SECS: u64 = 6;
/// Listening time before the one test transmission.
const TX_AFTER_SECS: u64 = 40;
/// Size of the test frame (a MeshCore advert is about 100 bytes).
const TEST_LEN: usize = 104;
/// Listen-before-talk refusals tolerated (the next try is `RETRY_SECS` later).
const MAX_TRIES: u32 = 5;
/// Pause after a refused transmission.
const RETRY_SECS: u64 = 5;

/// The test frame: a MeshCore direct-route `RAW_CUSTOM` packet with an empty path, so no
/// repeater forwards it and no node mistakes it for an advert; the payload is ASCII and a
/// counting pattern.
fn test_frame() -> [u8; TEST_LEN] {
    let mut f = [0u8; TEST_LEN];
    // Header: route type 0x02 (direct), payload type 0x0F (raw custom), version 0.
    f[0] = (0x0F << 2) | 0x02;
    // Path length 0.
    f[1] = 0;
    let tag = b"EMBERMESH-ESP32S3-E1-RADIO-TEST";
    f[2..2 + tag.len()].copy_from_slice(tag);
    for (i, b) in f[2 + tag.len()..].iter_mut().enumerate() {
        *b = i as u8;
    }
    f
}

#[embassy_executor::task]
async fn radio_test(mut port: RadioPort) -> ! {
    let ctl = port.control();
    ctl.set_tx_open(true);
    ctl.set_modem_config(LAB);
    let start = Instant::now();
    let mut want_tx = true;
    let mut tries = 0u32;
    let mut next_try = TX_AFTER_SECS;
    let mut buf = [0u8; 255];
    let mut rx = 0u32;
    let mut last_report = 0u64;
    loop {
        while let Some(m) = port.recv_raw(&mut buf) {
            rx += 1;
            let snr = i32::from(m.snr_q4);
            info!(
                "RX #{rx} len={} rssi={} dBm snr={}{}.{:02} dB head={:02x?}",
                m.len,
                m.rssi_dbm,
                if snr < 0 { "-" } else { "" },
                snr.abs() / 4,
                (snr.abs() % 4) * 25,
                &buf[..usize::from(m.len).min(6)]
            );
        }
        let up = start.elapsed().as_secs();
        if want_tx && up >= next_try && port.is_radio_ready() {
            want_tx = false;
            tries += 1;
            let frame = test_frame();
            info!(
                "TX: {} bytes, est airtime {} ms",
                frame.len(),
                port.est_airtime_ms(frame.len())
            );
            match port.start_send_raw(&frame) {
                Ok(()) => info!("TX: started"),
                Err(e) => error!("TX: refused {e:?}"),
            }
        }
        if let Some(o) = port.take_send_outcome() {
            info!("TX outcome: {o:?} (try {tries})");
            port.on_send_finished();
            if matches!(o, TxOutcome::LbtRefused | TxOutcome::Gated) && tries < MAX_TRIES {
                want_tx = true;
                next_try = up + RETRY_SECS;
            }
        }
        if up >= last_report + 10 {
            last_report = up;
            info!(
                "status: up={up}s ready={} recv_mode={} rx={rx} tx_led={} rssi_inst={:?} cfg={:?}",
                port.is_radio_ready(),
                port.is_in_recv_mode(),
                TX_LED.load(Ordering::Relaxed),
                ctl.last_rssi_inst(),
                ctl.modem_config().map(|c| (c.freq_hz, c.bw_hz, c.sf, c.cr)),
            );
        }
        Timer::after_millis(20).await;
    }
}

#[embassy_executor::task]
async fn main_task(
    spawner: Spawner,
    rak: fw_esp::board::BoardParts,
    chip: fw_esp::chip::ChipParts,
) {
    Timer::after_secs(ATTACH_SECS).await;
    info!(
        "radio_test_esp: lab channel {} Hz BW {} Hz SF{} CR4/{} sync 0x12",
        LAB.freq_hz, LAB.bw_hz, LAB.sf, LAB.cr
    );
    let spec = rak.spec;
    let mut radio = build_chip(rak.lora);
    match radio.probe().await {
        Ok(i) => info!(
            "sx126x: probe ok kind {:?} version {:#06x}",
            i.kind, i.version
        ),
        Err(e) => {
            error!("sx126x: probe failed {e:?}");
            loop {
                Timer::after_secs(60).await;
            }
        }
    }
    let mut ver = [0u8; 16];
    if radio.read_registers(0x0320, &mut ver).await.is_ok() {
        let s = ver.split(|&b| b == 0).next().unwrap_or(&[]);
        info!(
            "sx126x: version string {:?}",
            core::str::from_utf8(s).unwrap_or("?")
        );
    }
    match radio.status().await {
        Ok(st) => info!("sx126x: status {st:#04x} (chip mode {})", (st >> 4) & 7),
        Err(e) => error!("sx126x: status failed {e:?}"),
    }
    let boot = ModemConfig {
        preamble_len: preamble_len_for_sf(LAB.sf),
        ..LAB
    };
    // The service starts on the lab channel too: no other frequency is ever configured.
    let (service, port) = radio_split(radio, spec.lora, boot, &RADIO_SHARED);
    let sw1 = chip.sw_int1;
    let radio_spawner = start_radio_executor(sw1);
    match radio_task(service) {
        Ok(t) => radio_spawner.spawn(t),
        Err(e) => error!("cannot spawn the radio task: {e:?}"),
    }
    if let Ok(t) = led_task(rak.leds) {
        spawner.spawn(t);
    }
    match radio_test(port) {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the test task: {e:?}"),
    }
}

#[esp_hal::main]
fn main() -> ! {
    static EXECUTOR: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    esp_println::logger::init_logger(log::LevelFilter::Info);
    let (board, mut chip) = Rak3112::take(p);
    fw_esp::start_scheduler(&mut chip);
    EXECUTOR
        .init(esp_rtos::embassy::Executor::new())
        .run(|spawner| match main_task(spawner, board, chip) {
            Ok(t) => spawner.spawn(t),
            Err(_) => esp_hal::system::software_reset(),
        })
}
