//! coex-spike: THROWAWAY RESEARCH SPIKE (feature `coex-spike`). Never in a release image, never
//! on a node the user uses. It answers one question: can the XIAO ESP32-S3 companion run BLE and
//! the observer's WiFi/MQTT uplink at the same time, and how much RAM is left when it does?
//!
//! What it adds to the companion image:
//!
//! - the observer's network side (`net::start`: WiFi station, TCP/IP, SNTP, TLS, MQTT) next to
//!   BLE, with esp-radio's WiFi/BLE coexistence, and smaller WiFi buffers ([`wifi_config`]);
//! - the uplink settings: read at boot from the observer's files (`/repeater/obs_creds`,
//!   `/repeater/obs_ca.pem`, written by an observer image or ZephCore), and settable over the USB
//!   console with the observer's `set wifi.*` / `set mqtt.*` commands ([`SpikeConsole`]). Console
//!   changes apply at once but live in RAM only: they are not saved;
//! - heap accounting per region (internal RAM and PSRAM: free, low-water mark, failed
//!   allocations) through esp-alloc's allocation hooks, logged at each stage ([`heap_log`]) and
//!   published to the status topic every minute while the broker session is up;
//! - the 8 MB octal PSRAM as the first heap region (feature `psram`, which `coex-spike` pulls in
//!   through `wifi-station`; see `chip::psram`), so general allocations (MbedTLS, the TLS
//!   sessions) land there, while the radio's internal-only allocations stay internal.
//!
//! The companion's received LoRa packets are not published (the companion role has no tap for
//! them); MQTT carries the session's online/offline status and the spike's own status message.

extern crate alloc;

use core::cell::RefCell;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use em_app::ble::BleLink;
use em_app::link::UsbConsole;
use em_app::uplink::StaticUplink;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Timer};
use embermesh::link::{CompanionLink as _, Console};
use embermesh::storage::Storage as _;
use embermesh::uplink::{
    Auth, BrokerCfg, CA_MAX, CA_PATH, CREDS_LEN, CREDS_PATH, ObserverCreds, Reconnect, TARGETS_ALL,
    TopicKind, UplinkCommon, UplinkPort as _, broker0_from_creds,
};
use esp_alloc::export::enumset::EnumSet;
use esp_alloc::{EspHeap, HEAP, MemoryCapability};
use heapless::String as HString;
use log::{info, warn};
use zeroize::{Zeroize as _, Zeroizing};

use crate::Store;

// --- heap accounting ---------------------------------------------------------------------------

/// Lowest free internal heap seen after any allocation (`usize::MAX` until the first).
static INT_MIN: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Lowest free PSRAM heap seen after any allocation.
static EXT_MIN: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Failed allocations that had to be internal (the radio's).
static INT_FAILS: AtomicU32 = AtomicU32::new(0);
/// Failed allocations that could go anywhere (general, MbedTLS).
static ANY_FAILS: AtomicU32 = AtomicU32::new(0);

/// Free bytes of the internal regions and of the PSRAM region.
fn free_now() -> (usize, usize) {
    (
        HEAP.free_caps(MemoryCapability::Internal.into()),
        HEAP.free_caps(MemoryCapability::External.into()),
    )
}

/// Records the current free bytes in the low-water marks.
fn note_mins() {
    let (int, ext) = free_now();
    INT_MIN.fetch_min(int, Ordering::Relaxed);
    EXT_MIN.fetch_min(ext, Ordering::Relaxed);
}

/// esp-alloc's allocation hook (feature `alloc-hooks`): called after every allocation, outside
/// the heap's lock, from thread or interrupt context.
// The allocator calls this by its exact symbol name; `no_mangle` is the only way to provide it.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
fn _esp_alloc_alloc(_heap: &EspHeap, caps: EnumSet<MemoryCapability>, ptr: usize, _size: usize) {
    if ptr == 0 {
        if caps.contains(MemoryCapability::Internal) {
            INT_FAILS.fetch_add(1, Ordering::Relaxed);
        } else {
            ANY_FAILS.fetch_add(1, Ordering::Relaxed);
        }
    }
    note_mins();
}

/// esp-alloc's free hook (feature `alloc-hooks`); nothing to record.
// The allocator calls this by its exact symbol name; `no_mangle` is the only way to provide it.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
fn _esp_alloc_dealloc(_heap: &EspHeap, _ptr: usize, _size: usize) {}

/// One snapshot of both heap regions.
#[derive(Clone, Copy, Debug)]
struct HeapSnap {
    int_size: usize,
    int_free: usize,
    int_min: usize,
    ext_size: usize,
    ext_free: usize,
    ext_min: usize,
}

fn snap() -> HeapSnap {
    note_mins();
    let stats = HEAP.stats();
    let (mut int_size, mut ext_size) = (0, 0);
    for r in stats.region_stats.iter().flatten() {
        if r.capabilities.contains(MemoryCapability::External) {
            ext_size += r.size;
        } else {
            int_size += r.size;
        }
    }
    let (int_free, ext_free) = free_now();
    HeapSnap {
        int_size,
        int_free,
        int_min: INT_MIN.load(Ordering::Relaxed).min(int_free),
        ext_size,
        ext_free,
        ext_min: EXT_MIN.load(Ordering::Relaxed).min(ext_free),
    }
}

/// Logs both heap regions at `event`: free now, lowest free since boot and the peak use it
/// implies, region size, and the failed allocations.
pub fn heap_log(event: &str) {
    let s = snap();
    info!(
        "coex heap [{event}] up {} s: internal free {} min {} peak {} of {}; psram free {} min {} peak {} of {}; failed allocs internal {} any {}",
        Instant::now().as_secs(),
        s.int_free,
        s.int_min,
        s.int_size - s.int_min,
        s.int_size,
        s.ext_free,
        s.ext_min,
        s.ext_size - s.ext_min,
        s.ext_size,
        INT_FAILS.load(Ordering::Relaxed),
        ANY_FAILS.load(Ordering::Relaxed),
    );
}

// --- RAM --------------------------------------------------------------------------------------

/// The companion's internal heap on top of the 64 KiB reclaimed from the bootloader (the plain
/// companion has 16 KiB with `ota`). The role is on the PSRAM heap (see `__firmware!`), which pays
/// for it. Internal allocations then are the radios' and the network thread's: the BLE controller
/// (about 36 KB), the WiFi driver with its buffers ([`wifi_config`]) and the thread's stack;
/// MbedTLS and the sessions go to the PSRAM.
pub const COMPANION_EXTRA_HEAP: usize = 80 * 1024;

// --- WiFi --------------------------------------------------------------------------------------

/// Smaller WiFi buffers than esp-radio's defaults (10 static RX, 32 dynamic RX and TX, A-MPDU on:
/// up to about 118 KB of internal RAM under load): 6 static RX, 12 dynamic RX and TX, A-MPDU
/// off, up to about 48 KB. The buffers are internal RAM whether or not PSRAM is on. MQTT needs
/// little throughput.
///
/// The RX side can be changed at build time for the OTA upload tests (`coex-spike.sh`
/// `--wifi-rx=N`, `--wifi-dyn-rx=N`, `--wifi-ampdu`): EM_COEX_WIFI_STATIC_RX (default 6),
/// EM_COEX_WIFI_DYNAMIC_RX (default 12, raised to the static count if below it) and
/// EM_COEX_WIFI_AMPDU_RX (1: A-MPDU RX on).
pub fn wifi_config(c: esp_radio::wifi::ControllerConfig) -> esp_radio::wifi::ControllerConfig {
    use crate::pure::build_num::env_num;
    const STATIC_RX: u32 = env_num(option_env!("EM_COEX_WIFI_STATIC_RX"), 6, 2, 64);
    const DYNAMIC_RX: u32 = {
        let n = env_num(option_env!("EM_COEX_WIFI_DYNAMIC_RX"), 12, 2, 128);
        if n < STATIC_RX { STATIC_RX } else { n }
    };
    const AMPDU_RX: bool = env_num(option_env!("EM_COEX_WIFI_AMPDU_RX"), 0, 0, 1) == 1;
    info!(
        "coex: WiFi buffers static RX {STATIC_RX}, dynamic RX {DYNAMIC_RX}, dynamic TX 12, A-MPDU RX {AMPDU_RX}, A-MPDU TX false"
    );
    // The bounds above keep both in range of the driver's types.
    c.with_static_rx_buf_num(STATIC_RX as u8)
        .with_dynamic_rx_buf_num(DYNAMIC_RX as u16)
        .with_dynamic_tx_buf_num(12)
        .with_ampdu_rx_enable(AMPDU_RX)
        .with_ampdu_tx_enable(false)
}

// --- uplink settings ---------------------------------------------------------------------------

/// The uplink settings the spike holds (RAM only).
struct State {
    creds: ObserverCreds,
    /// The node's public key, upper-case hex (the topics).
    pub_hex: [u8; 64],
}

static STATE: Mutex<CriticalSectionRawMutex, RefCell<State>> = Mutex::new(RefCell::new(State {
    creds: ObserverCreds::BLANK,
    pub_hex: [b'0'; 64],
}));

/// A NUL-padded field up to its first NUL.
fn field(f: &[u8]) -> &[u8] {
    crate::net::wifi::field(f)
}

/// `meshcore/{iata or XXX}/{PUBKEY}/{leaf}`, as the observer's topics.
fn topic(s: &State, leaf: &str) -> HString<{ embermesh::uplink::TOPIC_MAX }> {
    let iata = match core::str::from_utf8(field(&s.creds.mqtt_iata)) {
        Ok("") | Err(_) => "XXX",
        Ok(v) => v,
    };
    let key = core::str::from_utf8(&s.pub_hex).unwrap_or("");
    let mut t = HString::new();
    for part in ["meshcore/", iata, "/", key, "/", leaf] {
        let _ = t.push_str(part);
    }
    t
}

/// The main broker's extra settings, as the observer's without a broker file: on, password
/// login (an empty user name logs in without one).
const BROKER0_EXT: BrokerCfg = {
    let mut b = BrokerCfg::BLANK;
    b.enabled = true;
    b.auth = Auth::Password;
    b
};

/// Hands the held settings to the network side: one broker (slot 0) from the credential file.
fn configure(reconnect: Reconnect) {
    STATE.lock(|st| {
        let s = st.borrow();
        let mut common = UplinkCommon::BLANK;
        common.wifi_ssid = s.creds.wifi_ssid;
        common.wifi_psk = s.creds.wifi_psk;
        common.packets_topic = topic(&s, "packets");
        common.status_topic = topic(&s, "status");
        let _ = common.client_id.push_str("coex-");
        let _ = common
            .client_id
            .push_str(core::str::from_utf8(&s.pub_hex[..8]).unwrap_or(""));
        let _ = common.key_user.push_str("v1_");
        let _ = common
            .key_user
            .push_str(core::str::from_utf8(&s.pub_hex).unwrap_or(""));
        // Both wipe themselves when they go.
        let broker = broker0_from_creds(&s.creds, &BROKER0_EXT);
        StaticUplink.configure(&common, core::slice::from_ref(&broker), reconnect);
    });
}

/// Loads the observer's credentials and CA from the store (ZephCore's defaults when there are
/// none), keeps them with the node's key, and hands them to the network side when an SSID is set.
/// Call after the role booted, before the network starts.
pub async fn load_uplink(store: &mut Store, pub_key: &[u8; 32]) {
    let mut img = Zeroizing::new([0u8; CREDS_LEN]);
    let n = store.read(CREDS_PATH, 0, &mut img[..]).await.unwrap_or(0);
    let creds = ObserverCreds::from_bytes(&img[..n]).unwrap_or(ObserverCreds::defaults());
    let have_ssid = !field(&creds.wifi_ssid).is_empty();
    let tls = creds.mqtt_tls;
    STATE.lock(|st| {
        let mut s = st.borrow_mut();
        s.creds = creds;
        let mut hex = HString::<64>::new();
        for b in pub_key {
            let _ = write!(hex, "{b:02X}");
        }
        s.pub_hex.copy_from_slice(hex.as_bytes());
    });
    let mut ca_len = 0;
    if let Ok(len) = store.len(CA_PATH).await
        && let Ok(len) = usize::try_from(len)
        && len <= CA_MAX
    {
        let mut ca = alloc::vec![0u8; len];
        if store.read(CA_PATH, 0, &mut ca).await == Ok(len) {
            StaticUplink.set_ca(&ca);
            ca_len = len;
        }
    }
    info!(
        "coex: uplink settings from {CREDS_PATH}: {} bytes, SSID {}, tls {tls}, CA {ca_len} bytes",
        n,
        if have_ssid { "set" } else { "not set" }
    );
    if have_ssid {
        configure(Reconnect::Wifi);
    }
}

// --- the USB console ---------------------------------------------------------------------------

/// Longest console line the spike handles; longer input is cut.
const LINE_MAX: usize = 200;
/// Bytes waiting for the role's console.
const FWD_MAX: usize = 2 * (LINE_MAX + 1);

/// The USB console with the spike's commands in front of the companion's CLI: whole lines are
/// collected here; `set wifi.*`, `set mqtt.*` and `get coex` are answered here (in the
/// observer's reply format, `"\r\n  -> <reply>\r\n\r\n"`), every other line goes to the role.
/// Inactive (a plain pass-through) on the other roles.
pub struct SpikeConsole {
    inner: UsbConsole,
    active: bool,
    line: heapless::Vec<u8, LINE_MAX>,
    fwd: heapless::Deque<u8, FWD_MAX>,
    last_cr: bool,
    /// The CA being pasted after `set mqtt.ca begin`.
    paste: Option<alloc::vec::Vec<u8>>,
}

impl core::fmt::Debug for SpikeConsole {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SpikeConsole")
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

impl SpikeConsole {
    /// Wraps `inner`; `active` is false for every role but the companion.
    pub fn new(inner: UsbConsole, active: bool) -> Self {
        Self {
            inner,
            active,
            line: heapless::Vec::new(),
            fwd: heapless::Deque::new(),
            last_cr: false,
            paste: None,
        }
    }

    fn reply(&mut self, text: &[u8]) {
        self.inner.write(b"\r\n  -> ");
        self.inner.write(text);
        self.inner.write(b"\r\n\r\n");
    }

    fn feed(&mut self, b: u8) {
        // CR LF is one line end.
        if b == b'\n' && self.last_cr {
            self.last_cr = false;
            return;
        }
        self.last_cr = b == b'\r';
        match b {
            b'\r' | b'\n' => self.end_line(),
            0x08 | 0x7f => {
                self.line.pop();
            }
            _ => {
                // Over-long input is cut.
                let _ = self.line.push(b);
            }
        }
    }

    fn end_line(&mut self) {
        let mut line = core::mem::take(&mut self.line);
        if let Some(mut pem) = self.paste.take() {
            if line.is_empty() {
                self.finish_paste(pem);
            } else {
                if pem.len() + line.len() < CA_MAX {
                    pem.extend_from_slice(&line);
                    pem.push(b'\n');
                }
                self.paste = Some(pem);
                self.inner.write(b"\r\n");
            }
            return;
        }
        if line.starts_with(b"set wifi.")
            || line.starts_with(b"set mqtt.")
            || line.as_slice() == b"get coex"
        {
            self.command(&line);
        } else {
            for &c in line.iter().chain(core::iter::once(&b'\r')) {
                // Room for a whole line is checked before reading.
                let _ = self.fwd.push_back(c);
            }
        }
        // The line may hold a secret.
        line.as_mut_slice().zeroize();
    }

    fn finish_paste(&mut self, pem: alloc::vec::Vec<u8>) {
        let has = |n: &[u8]| pem.windows(n.len()).any(|w| w == n);
        let ok = has(b"-----BEGIN CERTIFICATE-----")
            && has(b"-----END CERTIFICATE-----")
            && !has(b"PRIVATE KEY");
        let mut r = HString::<96>::new();
        if ok {
            StaticUplink.set_ca(&pem);
            let _ = write!(r, "mqtt.ca={} bytes (reconnecting, not saved)", pem.len());
        } else {
            StaticUplink.set_ca(&[]);
            let _ = r.push_str("ERR mqtt.ca: no PEM certificate, CA cleared");
        }
        configure(Reconnect::Mqtt);
        self.reply(r.as_bytes());
    }

    fn command(&mut self, line: &[u8]) {
        let mut r = HString::<160>::new();
        if line == b"get coex" {
            let link = StaticUplink.link();
            let s = snap();
            let _ = write!(
                r,
                "wifi={} mqtt={} ble={} int_free={} int_min={} psram_free={} psram_min={}",
                link.wifi_ready,
                link.mqtt_connected,
                BleLink(&crate::BLE).is_connected(),
                s.int_free,
                s.int_min,
                s.ext_free,
                s.ext_min
            );
            self.reply(r.as_bytes());
            return;
        }
        let rest = &line[4..];
        type Field = fn(&mut ObserverCreds) -> &mut [u8];
        // Key, field, whether the reply shows the value, what to reconnect.
        const TEXT: [(&[u8], Field, bool, Reconnect); 6] = [
            (b"wifi.ssid", |c| &mut c.wifi_ssid, false, Reconnect::Wifi),
            (b"wifi.psk", |c| &mut c.wifi_psk, false, Reconnect::Wifi),
            (b"mqtt.host", |c| &mut c.mqtt_host, true, Reconnect::Mqtt),
            (b"mqtt.user", |c| &mut c.mqtt_user, false, Reconnect::Mqtt),
            (
                b"mqtt.password",
                |c| &mut c.mqtt_password,
                false,
                Reconnect::Mqtt,
            ),
            (b"mqtt.iata", |c| &mut c.mqtt_iata, true, Reconnect::Mqtt),
        ];
        let val = |key: &[u8]| rest.strip_prefix(key)?.strip_prefix(b" ");
        let num = |v: &[u8]| core::str::from_utf8(v).ok()?.trim().parse::<u32>().ok();
        let mut reconnect = None;
        if let Some((key, f, shown, rc, v)) = TEXT
            .iter()
            .find_map(|&(k, f, s, rc)| val(k).map(|v| (k, f, s, rc, v)))
        {
            STATE.lock(|st| {
                let mut s = st.borrow_mut();
                let dst = f(&mut s.creds);
                dst.fill(0);
                let n = v.len().min(dst.len() - 1);
                dst[..n].copy_from_slice(&v[..n]);
            });
            let _ = r.push_str(core::str::from_utf8(key).unwrap_or(""));
            if shown {
                let _ = write!(r, "={}", core::str::from_utf8(v).unwrap_or("?"));
            } else {
                let _ = r.push_str("=***");
            }
            let _ = r.push_str(" (reconnecting, not saved)");
            reconnect = Some(rc);
        } else if let Some(v) = val(b"mqtt.port") {
            match num(v).filter(|p| (1..=65535).contains(p)) {
                Some(p) => {
                    STATE.lock(|st| st.borrow_mut().creds.mqtt_port = p as u16);
                    let _ = write!(r, "mqtt.port={p} (reconnecting, not saved)");
                    reconnect = Some(Reconnect::Mqtt);
                }
                None => {
                    let _ = r.push_str("ERR port must be 1-65535");
                }
            }
        } else if let Some(v) = val(b"mqtt.tls") {
            let tls = match num(v) {
                Some(0) => 0,
                Some(2) => 2,
                _ => 1,
            };
            STATE.lock(|st| st.borrow_mut().creds.mqtt_tls = tls);
            let _ = write!(r, "mqtt.tls={tls} (reconnecting, not saved)");
            reconnect = Some(Reconnect::Mqtt);
        } else if val(b"mqtt.ca") == Some(b"begin") {
            StaticUplink.set_ca(&[]);
            self.paste = Some(alloc::vec::Vec::new());
            let _ = r.push_str("mqtt.ca: paste the PEM certificate, then an empty line");
        } else if val(b"mqtt.ca") == Some(b"clear") {
            StaticUplink.set_ca(&[]);
            let _ = r.push_str("mqtt.ca cleared (reconnecting, not saved)");
            reconnect = Some(Reconnect::Mqtt);
        } else {
            let _ = r.push_str("ERR coex-spike: unknown setting");
        }
        if let Some(rc) = reconnect {
            configure(rc);
        }
        self.reply(r.as_bytes());
    }
}

impl Console for SpikeConsole {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        if !self.active {
            return self.inner.read(buf);
        }
        // One byte at a time, and only while a whole line still fits the forward queue.
        let mut b = [0u8; 1];
        while FWD_MAX - self.fwd.len() > LINE_MAX && self.inner.read(&mut b) == 1 {
            self.feed(b[0]);
        }
        let mut n = 0;
        while n < buf.len() {
            match self.fwd.pop_front() {
                Some(c) => {
                    buf[n] = c;
                    n += 1;
                }
                None => break,
            }
        }
        n
    }

    fn write(&mut self, data: &[u8]) {
        self.inner.write(data);
    }

    fn write_room(&self) -> usize {
        self.inner.write_room()
    }
}

// --- the monitor -------------------------------------------------------------------------------

/// How often the monitor looks at the links.
const POLL: Duration = Duration::from_millis(250);
/// How often it logs the heap regardless.
const LOG_EVERY_S: u64 = 30;
/// How often it publishes its status while the broker session is up.
const STATUS_EVERY_S: u64 = 60;

/// Publishes the spike's status message.
fn publish_status() {
    let s = snap();
    let mut j = HString::<256>::new();
    let _ = write!(
        j,
        "{{\"coex_spike\":1,\"up_s\":{},\"ble\":{},\"int_free\":{},\"int_min\":{},\"int_size\":{},\"psram_free\":{},\"psram_min\":{},\"psram_size\":{},\"int_fails\":{},\"any_fails\":{}}}",
        Instant::now().as_secs(),
        BleLink(&crate::BLE).is_connected(),
        s.int_free,
        s.int_min,
        s.int_size,
        s.ext_free,
        s.ext_min,
        s.ext_size,
        INT_FAILS.load(Ordering::Relaxed),
        ANY_FAILS.load(Ordering::Relaxed),
    );
    if !StaticUplink.publish(TARGETS_ALL, TopicKind::Status, j.as_bytes()) {
        warn!("coex: status not queued");
    }
}

/// Logs the heap on every change of the WiFi link, the broker session and the BLE central, and
/// every [`LOG_EVERY_S`]; publishes the status on connect and every [`STATUS_EVERY_S`].
#[embassy_executor::task]
pub async fn monitor_task() -> ! {
    let (mut wifi, mut mqtt, mut ble) = (false, false, false);
    let mut last_log = Instant::now();
    let mut last_status = Instant::now();
    loop {
        Timer::after(POLL).await;
        let link = StaticUplink.link();
        let central = BleLink(&crate::BLE).is_connected();
        if link.wifi_ready != wifi {
            wifi = link.wifi_ready;
            heap_log(if wifi { "wifi joined" } else { "wifi down" });
        }
        if link.mqtt_connected != mqtt {
            mqtt = link.mqtt_connected;
            heap_log(if mqtt {
                "tls+mqtt connected"
            } else {
                "mqtt down"
            });
            if mqtt {
                publish_status();
                last_status = Instant::now();
            }
        }
        if central != ble {
            ble = central;
            heap_log(if ble {
                "ble central connected"
            } else {
                "ble central gone"
            });
        }
        if last_log.elapsed().as_secs() >= LOG_EVERY_S {
            last_log = Instant::now();
            heap_log("periodic");
        }
        if mqtt && last_status.elapsed().as_secs() >= STATUS_EVERY_S {
            last_status = Instant::now();
            publish_status();
        }
    }
}
