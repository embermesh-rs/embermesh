//! Dev only, never shipped: the WiFi, TCP/IP, SNTP and TLS spike for the observer.
//!
//! Logs over the USB-Serial-JTAG (esp-println). It installs the TRNG the way the node images do
//! (with the read-back of the entropy setup before and after every block) and checks it with
//! batches of tested fills before WiFi starts, after the WiFi driver is up, after the join and
//! after each connection, logging the entropy setup each time. Then it brings the network up with
//! `fw_esp::net::start_link` and drives the connector itself: SNTP (inside `wait_ready`), one
//! MQTT session over plain TCP and one over TLS without and with the CA (CONNECT, CONNACK, one
//! QoS 0 PUBLISH, DISCONNECT), and TLS handshakes to a public server (no-verify, its CA, a wrong
//! CA). For each it logs the time, the heap peak and the main stack's low-water mark.
//!
//! Build-time environment (never logged; the values end up in this image only, so delete it
//! after use):
//! - `EM_SPIKE_WIFI_SSID`, `EM_SPIKE_WIFI_PSK`: the test network.
//! - `EM_SPIKE_BROKER`: the broker's IPv4 address or name (ports 1883 and 8883).
//! - `EM_SPIKE_MQTT_USER`, `EM_SPIKE_MQTT_PASS`: the broker login.
//! - `EM_SPIKE_CA`: path of the broker's CA (PEM), for the verified session and as the wrong CA
//!   of the public server.
//! - `EM_SPIKE_PUBLIC`: `host:port` of a public TLS server (handshake only, no data sent).
//! - `EM_SPIKE_PUBLIC_CA`: path of that server's root CA (PEM).
#![no_std]
#![no_main]
#![allow(unsafe_code)] // The stack paint and scan, see `paint_stack`.

use em_app::RngCell;
use em_app::uplink::{Connector, SplitStream, StaticUplink};
use embassy_executor::Spawner;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_io_async::{Read, Write};
use embermesh::uplink::legacy::UplinkPort;
use embermesh::uplink::{ObserverCreds, Reconnect, TlsMode, UplinkConfig};
use esp_hal::clock::CpuClock;
use esp_hal::timer::timg::TimerGroup;
use fw_esp::chip::rng::EspEntropy;
use fw_esp::net::conn::EspConnector;
use fw_esp::net::{NetParts, start_link};
use heapless::String as HString;
use log::{error, info, warn};
use static_cell::StaticCell;

esp_bootloader_esp_idf::esp_app_desc!();

/// The USB-Serial-JTAG drops output until a host opens the port: time for a monitor to attach.
const ATTACH_SECS: u64 = 5;
/// Tested 16-byte fills per entropy check.
const FILLS: usize = 256;
/// The pattern painted into the free main stack.
const PAINT: u32 = 0x5A5A_A5A5;
/// Bytes above the bottom of the main stack left unpainted (the stack guard word is there).
const GUARD_SKIP: usize = 512;
/// Bytes below the stack pointer at paint time left unpainted (the painting frame).
const SP_MARGIN: usize = 1024;

static RNG: RngCell<EspEntropy> = RngCell::new();

unsafe extern "C" {
    static _stack_start_cpu0: u32;
    static _stack_end_cpu0: u32;
}

/// The main stack's painted range `[lo, hi)`.
static mut PAINTED: (usize, usize) = (0, 0);

/// Paints the free part of the main stack below the current frame with [`PAINT`].
#[inline(never)]
fn paint_stack() {
    let marker = 0u32;
    let sp = core::ptr::addr_of!(marker) as usize;
    // The linker symbols bound the main stack; only their addresses are taken.
    let bottom = core::ptr::addr_of!(_stack_end_cpu0) as usize;
    let lo = (bottom + GUARD_SKIP + 3) & !3;
    let hi = (sp - SP_MARGIN) & !3;
    let mut p = lo;
    while p < hi {
        // SAFETY: `[lo, hi)` is inside the main stack, below this frame (and the margin), above
        // the guard word; nothing lives there yet: it is the unused part of the stack.
        unsafe { core::ptr::write_volatile(p as *mut u32, PAINT) };
        p += 4;
    }
    // SAFETY: written once here, before any reader runs, from the only thread that reads it.
    unsafe { PAINTED = (lo, hi) };
    info!(
        "stack: {} bytes painted ({} total)",
        hi - lo,
        core::ptr::addr_of!(_stack_start_cpu0) as usize - bottom
    );
}

/// The painted bytes never written since [`paint_stack`] (from the bottom up), plus the
/// unpainted guard skip: the stack's low-water free space.
fn stack_free() -> usize {
    // SAFETY: written once in `paint_stack` before any call to this function.
    let (lo, hi) = unsafe { PAINTED };
    let mut p = lo;
    // SAFETY: reads within the painted range of the main stack.
    while p < hi && unsafe { core::ptr::read_volatile(p as *const u32) } == PAINT {
        p += 4;
    }
    p - lo + GUARD_SKIP
}

/// Logs the heap now and its peak, and the stack low-water mark.
fn report(what: &str) {
    let s = esp_alloc::HEAP.stats();
    info!(
        "measure [{what}]: heap used {} peak {} of {} (low-water free {}); stack free low-water {} B",
        s.current_usage,
        s.max_usage,
        s.size,
        s.size - s.max_usage,
        stack_free()
    );
}

/// Draws [`FILLS`] tested blocks: each passes through the read-back of the entropy setup, so a
/// changed setup is an entropy fault (logged by the fault hook, then the reset).
fn entropy_check(when: &str) {
    fw_esp::chip::entropy_probe::log(when);
    let mut b = [0u8; 16];
    for _ in 0..FILLS {
        RNG.fill_tested(&mut b);
    }
    info!("entropy: {FILLS} tested fills passed ({when})");
}

fn fault_hook() {
    error!("ENTROPY FAULT: the setup read-back failed; setup now:");
    fw_esp::chip::entropy_probe::log("fault");
}

/// Copies `s` into a NUL-padded creds field.
fn put(field: &mut [u8], s: &str) {
    let n = s.len().min(field.len());
    field[..n].copy_from_slice(&s.as_bytes()[..n]);
}

/// Appends an MQTT UTF-8 string (length-prefixed).
fn push_str(out: &mut heapless::Vec<u8, 512>, s: &[u8]) -> bool {
    let Ok(len) = u16::try_from(s.len()) else {
        return false;
    };
    out.extend_from_slice(&len.to_be_bytes()).is_ok() && out.extend_from_slice(s).is_ok()
}

/// Frames `body` with packet byte `first` and the remaining length.
fn frame(first: u8, body: &[u8], out: &mut heapless::Vec<u8, 512>) -> bool {
    let mut len = body.len();
    if out.push(first).is_err() {
        return false;
    }
    loop {
        let mut b = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            b |= 0x80;
        }
        if out.push(b).is_err() {
            return false;
        }
        if len == 0 {
            break;
        }
    }
    out.extend_from_slice(body).is_ok()
}

/// One MQTT session on `stream`: CONNECT with the login, CONNACK, one PUBLISH, DISCONNECT.
async fn mqtt_session<S: Read + Write>(stream: &mut S, label: &str) -> bool {
    let mut body: heapless::Vec<u8, 512> = heapless::Vec::new();
    let mut pkt: heapless::Vec<u8, 512> = heapless::Vec::new();
    let ok = push_str(&mut body, b"MQTT")
        && body.extend_from_slice(&[4, 0xC2, 0, 60]).is_ok()
        && push_str(&mut body, b"embermesh-spike")
        && push_str(&mut body, env!("EM_SPIKE_MQTT_USER").as_bytes())
        && push_str(&mut body, env!("EM_SPIKE_MQTT_PASS").as_bytes())
        && frame(0x10, &body, &mut pkt);
    body.iter_mut().for_each(|b| *b = 0);
    if !ok {
        return false;
    }
    let sent = stream.write_all(&pkt).await.is_ok() && stream.flush().await.is_ok();
    pkt.iter_mut().for_each(|b| *b = 0);
    if !sent {
        warn!("mqtt [{label}]: CONNECT not sent");
        return false;
    }
    let mut ack = [0u8; 4];
    match with_timeout(Duration::from_secs(5), stream.read_exact(&mut ack)).await {
        Ok(Ok(())) if ack == [0x20, 2, 0, 0] => info!("mqtt [{label}]: CONNACK accepted"),
        Ok(Ok(())) => {
            warn!("mqtt [{label}]: CONNACK {ack:02x?}");
            return false;
        }
        _ => {
            warn!("mqtt [{label}]: no CONNACK");
            return false;
        }
    }
    body.clear();
    pkt.clear();
    let payload = br#"{"spike":"net_spike_esp"}"#;
    let ok = push_str(&mut body, b"meshcore/SPIKE/test")
        && body.extend_from_slice(payload).is_ok()
        && frame(0x30, &body, &mut pkt)
        && frame(0xE0, &[], &mut pkt);
    let done = ok && stream.write_all(&pkt).await.is_ok() && stream.flush().await.is_ok();
    info!(
        "mqtt [{label}]: PUBLISH + DISCONNECT {}",
        if done { "sent" } else { "failed" }
    );
    // Lets the last segment leave before the socket is dropped (a drop aborts it).
    Timer::after_millis(300).await;
    done
}

/// Splits the stream as the MQTT session does, sends `HEAD /` on the write half while a read
/// is pending on the read half, and logs the reply's status line (public HTTPS server only).
async fn http_probe<S: SplitStream>(stream: &mut S, host: &str, label: &str) {
    let (mut rd, mut wr) = stream.split();
    let mut req: heapless::String<160> = heapless::String::new();
    let _ = core::fmt::write(
        &mut req,
        format_args!("HEAD / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
    );
    let mut buf = [0u8; 64];
    let read = async {
        match with_timeout(Duration::from_secs(5), rd.read(&mut buf)).await {
            Ok(Ok(n)) => n,
            _ => 0,
        }
    };
    let write = async { wr.write_all(req.as_bytes()).await.is_ok() && wr.flush().await.is_ok() };
    let (n, sent) = embassy_futures::join::join(read, write).await;
    let line = core::str::from_utf8(&buf[..n])
        .unwrap_or("?")
        .lines()
        .next()
        .unwrap_or("");
    info!("split [{label}]: request sent {sent}, reply {n} B: {line:?}");
}

/// Splits `host:port`.
fn host_port(s: &'static str) -> Option<(&'static str, u16)> {
    let (h, p) = s.rsplit_once(':')?;
    Some((h, p.parse().ok()?))
}

async fn try_connect(
    c: &mut EspConnector,
    label: &str,
    host: &str,
    port: u16,
    mode: TlsMode,
    ca: &[u8],
    mqtt: bool,
) {
    let t0 = Instant::now();
    match c.connect(host, port, mode.into(), ca).await {
        Ok(mut s) => {
            info!("connect [{label}]: ok in {} ms", t0.elapsed().as_millis());
            report(label);
            if mqtt {
                mqtt_session(&mut s, label).await;
            } else {
                http_probe(&mut s, host, label).await;
            }
        }
        Err(e) => {
            warn!(
                "connect [{label}]: {e:?} after {} ms",
                t0.elapsed().as_millis()
            );
            report(label);
        }
    }
    entropy_check(label);
}

#[embassy_executor::task]
async fn main_task(spawner: Spawner, parts: NetParts) {
    Timer::after_secs(ATTACH_SECS).await;
    info!("net_spike_esp: {}", fw_esp::FIRMWARE_VERSION);
    paint_stack();
    let rng = match RNG.confirm() {
        Ok(r) => r,
        Err(e) => {
            error!("entropy source rejected: {e:?}");
            return;
        }
    };
    entropy_check("before WiFi");
    report("boot");

    // The configuration the role would give: test network and broker, TLS mode irrelevant here.
    let mut cfg = UplinkConfig {
        creds: ObserverCreds::defaults(),
        packets_topic: HString::new(),
        status_topic: HString::new(),
        client_id: HString::new(),
    };
    put(&mut cfg.creds.wifi_ssid, env!("EM_SPIKE_WIFI_SSID"));
    put(&mut cfg.creds.wifi_psk, env!("EM_SPIKE_WIFI_PSK"));
    StaticUplink.configure(&cfg, Reconnect::Wifi);
    drop(cfg);

    let t0 = Instant::now();
    let mut conn = match start_link(spawner, parts, rng, RNG.tested_rng()) {
        Ok(c) => c,
        Err(e) => {
            error!("net start failed: {e}");
            return;
        }
    };
    info!("net: driver up in {} ms", t0.elapsed().as_millis());
    report("WiFi driver up");
    entropy_check("after WiFi driver init");

    let t0 = Instant::now();
    conn.wait_ready().await;
    info!(
        "net: ready (joined, DHCP, SNTP tried) in {} ms",
        t0.elapsed().as_millis()
    );
    report("ready");
    entropy_check("after join and DHCP");
    let news = StaticUplink.take_news();
    match news.sntp {
        Some(s) => info!("sntp: sample {} at {} ms", s.unix_secs, s.at_ms),
        None => warn!("sntp: no sample"),
    }

    let broker = env!("EM_SPIKE_BROKER");
    let broker_ca = include_bytes!(env!("EM_SPIKE_CA"));
    try_connect(
        &mut conn,
        "plain 1883",
        broker,
        1883,
        TlsMode::Plain,
        &[],
        true,
    )
    .await;
    try_connect(
        &mut conn,
        "tls 8883 no-verify",
        broker,
        8883,
        TlsMode::NoVerify,
        &[],
        true,
    )
    .await;
    try_connect(
        &mut conn,
        "tls 8883 ca",
        broker,
        8883,
        TlsMode::VerifyCa,
        broker_ca,
        true,
    )
    .await;

    if let Some((host, port)) = host_port(env!("EM_SPIKE_PUBLIC")) {
        let public_ca = include_bytes!(env!("EM_SPIKE_PUBLIC_CA"));
        try_connect(
            &mut conn,
            "public no-verify",
            host,
            port,
            TlsMode::NoVerify,
            &[],
            false,
        )
        .await;
        try_connect(
            &mut conn,
            "public ca",
            host,
            port,
            TlsMode::VerifyCa,
            public_ca,
            false,
        )
        .await;
        try_connect(
            &mut conn,
            "public wrong ca",
            host,
            port,
            TlsMode::VerifyCa,
            broker_ca,
            false,
        )
        .await;
        try_connect(
            &mut conn,
            "public empty ca",
            host,
            port,
            TlsMode::VerifyCa,
            &[],
            false,
        )
        .await;
    }
    info!("spike: done; entropy checks continue every 10 s");
    let mut n = 0u32;
    loop {
        Timer::after_secs(10).await;
        n += 1;
        entropy_check("periodic");
        if n.is_multiple_of(6) {
            report("periodic");
        }
    }
}

#[esp_hal::main]
fn main() -> ! {
    static EXECUTOR: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    // The observer's planned extra heap: WiFi and MbedTLS allocate from it.
    esp_alloc::heap_allocator!(size: 112 * 1024);
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    esp_println::logger::init_logger(log::LevelFilter::Info);
    em_app::set_fault_hook(fault_hook);
    RNG.install(EspEntropy::new(p.RNG, p.ADC1));
    let parts = NetParts {
        wifi: p.WIFI,
        sha: p.SHA,
        rsa: p.RSA,
    };
    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);
    EXECUTOR
        .init(esp_rtos::embassy::Executor::new())
        .run(|spawner| match main_task(spawner, parts) {
            Ok(t) => spawner.spawn(t),
            Err(_) => esp_hal::system::software_reset(),
        })
}
