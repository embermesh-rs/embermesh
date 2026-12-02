//! The observer role: a listen-only node that reports every received packet to an MQTT
//! broker in meshcoretomqtt JSON (ZephCore `app/ObserverMesh.cpp`, `app/main_observer.cpp`).
//!
//! A bare [`Dispatcher`] with no mesh layer and no seen-table, so every reception is reported,
//! the same flood packet once per copy heard (each with its own SNR and RSSI). The role never
//! transmits: its transmit gate stays closed.
//!
//! The role owns the credentials, the JSON, the topics, the serial CLI, the self-advert, the
//! status timer and the mesh time sync. It reaches the network only through an
//! [`UplinkPort`]: it queues messages and hands over configuration; the network side connects,
//! publishes and reports back through [`UplinkPort::take_news`], raising [`UPLINK_EVENT`].
//!
//! Storage is the repeater's (`/repeater/prefs.json`, `/repeater/_main.id`), so a repeater
//! flashed as an observer keeps its identity; the credentials are ZephCore's
//! `/repeater/obs_creds`, and an optional broker CA is kept in `/repeater/obs_ca.pem`.

pub mod advert;
mod cli;
pub mod json;
#[cfg(test)]
mod tests;

use core::fmt;

use heapless::{String as HString, Vec};
use meshcore::consts::{
    MAX_ADVERT_DATA_SIZE, MAX_HASH_SIZE, MAX_TRANS_UNIT, PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_TRACE,
    PUB_KEY_SIZE, SIGNATURE_SIZE,
};
use meshcore::crypto::sha256_into;
use meshcore::dispatcher::{DispatchHandler, DispatchIo, Dispatcher, RecvAction, Wake};
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::packet::Packet;
use meshcore::radio::Radio;
use meshcore::rng::CryptoRng;
use meshcore::time::TimeSource;
use zeroize::Zeroize;

use self::advert::{SELF_ADVERT_MAX, build_self_advert, self_advert_wanted};
use self::cli::{BANNER_RETRY_MS, BannerOut, CaPaste, ObsConsole};
use self::json::{PacketJson, StatusJson, write_packet_json, write_status_json};
use crate::cli::util::utf8_prefix;
use crate::datastore::ServerStore;
use crate::effects::{Effects, ModemConfig, RebootKind, SaveMask};
use crate::ext::timesync::{HOP_CAP, MeshTimeSync};
use crate::prefs::{BuildDefaults, NodePrefs, cstr_bytes};
use crate::role::{
    BootCfg, BootInPlace, BootReport, MeshEvent, Persist, Role, RoleInfo, RoleKind, SaveFailed,
    Slot, Sys,
};
use crate::roles::radio_glue::apply_duty_cycle;
use crate::roles::server::{boot_server_identity, is_due};
use crate::storage::{SliceSource, Storage, StoreError};
use crate::tx_guard::TxGate;
use crate::uplink::legacy::UplinkPort;
use crate::uplink::{
    CA_MAX, CA_PATH, CREDS_LEN, CREDS_PATH, ObserverCreds, PUB_PAYLOAD_MAX, Reconnect, TOPIC_MAX,
    TopicKind, UplinkConfig,
};

/// The status message is published this often while the broker session is up; the mesh
/// time sync is evaluated on the same timer (ZephCore's 300 s `status_timer`).
pub const STATUS_PERIOD_MS: u32 = 300_000;

/// Raised by the network side when a broker session comes up or a time reading arrives.
/// A hint only: the role checks [`UplinkPort::take_news`] on every step.
pub const UPLINK_EVENT: MeshEvent = MeshEvent::role(0);

/// A connect-time status or self-advert the uplink queue refused is retried this often.
pub const RETRY_MS: u32 = 1_000;

/// Bytes of the node name kept in the MQTT client id, which ends `-` and 8 key hex digits.
const CLIENT_NAME_MAX: usize = 32 - 9;

/// What a publish call did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Publish {
    /// Queued for the broker.
    Queued,
    /// Not wanted now (no session, no position, default name, untrusted clock).
    Skipped,
    /// The queue refused it or it did not fit; worth retrying.
    Dropped,
}

/// What the dispatcher's raw and parsed hooks saw of the frame being dispatched.
#[derive(Debug)]
struct RxStash {
    rssi: f32,
    score: f32,
    raw: [u8; MAX_TRANS_UNIT],
    len: usize,
}

/// The part of the role the dispatcher calls into (it cannot hold the dispatcher itself).
struct Core<U: UplinkPort> {
    uplink: U,
    prefs: NodePrefs,
    creds: ObserverCreds,
    ca: Vec<u8, CA_MAX>,
    /// The public key, upper-case hex (`Utils::toHex`).
    pub_hex: [u8; PUB_KEY_SIZE * 2],
    timesync: MeshTimeSync,
    rx: RxStash,
    /// The JSON of the message being published.
    stage: [u8; PUB_PAYLOAD_MAX],
    /// Messages the uplink queue refused, or that did not fit [`PUB_PAYLOAD_MAX`].
    dropped: u32,
    /// The CA changed since it was last written.
    ca_dirty: bool,
    /// The credentials file could not be read at boot (a device error, not a missing file):
    /// the defaults in RAM must not be written over it.
    creds_unreadable: bool,
}

impl<U: UplinkPort> Core<U> {
    /// `meshcore/{iata or XXX}/{PUBKEY}/{leaf}`.
    fn topic(&self, leaf: &str) -> HString<TOPIC_MAX> {
        let raw = cstr_bytes(&self.creds.mqtt_iata);
        let iata = match utf8_prefix(raw) {
            "" => "XXX",
            s => s,
        };
        let key = core::str::from_utf8(&self.pub_hex).unwrap_or_default();
        let mut t = HString::new();
        // Fits: 9 + 7 + 1 + 64 + 1 + 7 bytes.
        for part in ["meshcore/", iata, "/", key, "/", leaf] {
            let _ = t.push_str(part);
        }
        t
    }

    /// The MQTT client id: the node name (at most [`CLIENT_NAME_MAX`] bytes), `-` and the
    /// first 8 hex digits of the key, so two nodes with one name do not take each other's
    /// session on a shared broker.
    fn client_id(&self) -> HString<32> {
        let mut name = utf8_prefix(cstr_bytes(&self.prefs.node_name));
        let mut n = name.len().min(CLIENT_NAME_MAX);
        while !name.is_char_boundary(n) {
            n -= 1;
        }
        name = &name[..n];
        let key = core::str::from_utf8(&self.pub_hex[..8]).unwrap_or_default();
        let mut id = HString::new();
        for part in [name, "-", key] {
            let _ = id.push_str(part);
        }
        id
    }

    /// Wipes the CA and marks it for writing.
    fn wipe_ca(&mut self) {
        self.ca.as_mut_slice().zeroize();
        self.ca.clear();
        self.ca_dirty = true;
    }

    /// Hands the current configuration to the network side.
    fn configure(&mut self, reconnect: Reconnect) {
        let client_id = self.client_id();
        let mut cfg = UplinkConfig {
            creds: self.creds.clone(),
            packets_topic: self.topic("packets"),
            status_topic: self.topic("status"),
            client_id,
        };
        self.uplink.configure(&cfg, reconnect);
        cfg.zeroize();
    }

    /// Queues the JSON in `stage[..len]`.
    fn publish_staged(&mut self, topic: TopicKind, len: usize) -> Publish {
        if self.uplink.publish(topic, &self.stage[..len]) {
            Publish::Queued
        } else {
            self.dropped = self.dropped.wrapping_add(1);
            Publish::Dropped
        }
    }

    /// Publishes the outcome of a JSON writer.
    fn publish_json(&mut self, topic: TopicKind, r: Result<usize, json::Truncated>) -> Publish {
        match r {
            Ok(n) => self.publish_staged(topic, n),
            Err(_) => {
                self.dropped = self.dropped.wrapping_add(1);
                Publish::Dropped
            }
        }
    }

    /// `enqueuePacket`: the packet JSON of the frame just received.
    fn publish_packet(&mut self, epoch: u32, pkt: &Packet) {
        let len = self.rx.len.min(MAX_TRANS_UNIT);
        let p = PacketJson {
            origin: cstr_bytes(&self.prefs.node_name),
            origin_id: &self.pub_hex,
            epoch,
            raw: &self.rx.raw[..len],
            packet_type: pkt.payload_type(),
            route_direct: pkt.is_route_direct(),
            payload_len: usize::from(pkt.payload_len),
            // C float-to-int conversions truncate toward zero, as `as` does.
            snr: pkt.snr() as i32,
            rssi: self.rx.rssi as i32,
            score_x1000: (self.rx.score * 1000.0) as i32,
            hash: Some(zc_packet_hash(pkt)),
        };
        let r = write_packet_json(&mut self.stage, &p);
        self.publish_json(TopicKind::Packets, r);
    }

    /// `harvestTimeSample`: a verified advert within the hop cap feeds the mesh time sync.
    /// Share rebroadcasts (transport codes `{0, 0}`) replay stale adverts and are skipped.
    fn harvest_time_sample(&mut self, pkt: &Packet, now_ms: u32) {
        const TS_AT: usize = PUB_KEY_SIZE;
        const SIG_AT: usize = TS_AT + 4;
        const APP_AT: usize = SIG_AT + SIGNATURE_SIZE;
        let plen = usize::from(pkt.payload_len).min(pkt.payload.len());
        if pkt.payload_type() != PAYLOAD_TYPE_ADVERT
            || pkt.path_hash_count() > HOP_CAP
            || plen < APP_AT
            || (pkt.has_transport_codes() && pkt.transport_codes == [0, 0])
        {
            return;
        }
        let mut key = [0u8; PUB_KEY_SIZE];
        key.copy_from_slice(&pkt.payload[..TS_AT]);
        let mut ts = [0u8; 4];
        ts.copy_from_slice(&pkt.payload[TS_AT..SIG_AT]);
        let ts = u32::from_le_bytes(ts);
        // Every flood copy is heard: skip the signature check when the sample cannot count.
        if !self.timesync.would_accept(&key, ts) {
            return;
        }
        let mut sig = [0u8; SIGNATURE_SIZE];
        sig.copy_from_slice(&pkt.payload[SIG_AT..APP_AT]);
        let app = (plen - APP_AT).min(MAX_ADVERT_DATA_SIZE);
        let mut msg = [0u8; PUB_KEY_SIZE + 4 + MAX_ADVERT_DATA_SIZE];
        msg[..SIG_AT].copy_from_slice(&pkt.payload[..SIG_AT]);
        msg[SIG_AT..SIG_AT + app].copy_from_slice(&pkt.payload[APP_AT..APP_AT + app]);
        if Identity::new(key).verify(&sig, &msg[..SIG_AT + app]) {
            self.timesync
                .note_advert(&key, ts, pkt.path_hash_count(), now_ms);
        }
    }
}

impl<U: UplinkPort> DispatchHandler for Core<U> {
    /// ZephCore dispatches every reception at once.
    fn rx_delay_ms(&self, _score: f32, _airtime_ms: u32) -> u32 {
        0
    }

    fn deadline_maintenance(&self) -> bool {
        true
    }

    fn on_recv(&mut self, io: &mut DispatchIo<'_>, pkt: &mut Packet) -> RecvAction {
        let epoch = io.rtc().now();
        self.publish_packet(epoch, pkt);
        self.harvest_time_sample(pkt, io.millis());
        RecvAction::Release
    }

    fn log_rx_raw(&mut self, _snr: f32, rssi: f32, raw: &[u8]) {
        let n = raw.len().min(MAX_TRANS_UNIT);
        self.rx.rssi = rssi;
        self.rx.raw[..n].copy_from_slice(&raw[..n]);
        self.rx.len = n;
    }

    fn log_rx(&mut self, _p: &Packet, _len: usize, score: f32) {
        self.rx.score = score;
    }
}

/// ZephCore's `Packet::calculatePacketHash`: SHA-256 of the type and payload, first 8 bytes.
/// For a TRACE packet ZephCore hashes the path length as one byte (its `path_len` is the wire
/// byte), where upstream (and [`Packet::packet_hash`]) hashes it as a 16-bit value; the
/// published hash is ZephCore's.
fn zc_packet_hash(pkt: &Packet) -> [u8; MAX_HASH_SIZE] {
    let t = pkt.payload_type();
    if t != PAYLOAD_TYPE_TRACE {
        return pkt.packet_hash();
    }
    let n = usize::from(pkt.payload_len).min(pkt.payload.len());
    let mut out = [0u8; MAX_HASH_SIZE];
    sha256_into(&mut out, &[&[t, pkt.path_len], &pkt.payload[..n]]);
    out
}

/// Build facts the CLI, the banner and the status message show.
#[derive(Debug)]
struct Facts {
    version: Option<&'static str>,
    build_date: Option<&'static str>,
    model: Option<&'static str>,
    build: Slot<BuildDefaults>,
}

/// The observer.
pub struct ObserverRole<R: Radio, U: UplinkPort> {
    disp: Dispatcher<R>,
    core: Core<U>,
    id: LocalIdentity,
    console: ObsConsole,
    /// A CA paste in progress.
    paste: CaPaste,
    /// The banner still being written.
    banner: BannerOut,
    facts: Facts,
    wake: Wake,
    last_ms: u32,
    /// The millisecond clock, unwrapped.
    up_ms: u64,
    /// Seconds of the unwrapped clock at boot (`_start_uptime_secs`).
    start_secs: u64,
    status_at: u32,
    /// The last clock reading from a trusted source (the platform's retained clock or a
    /// network time sample): UNIX seconds and the unwrapped millisecond clock then.
    trusted: Slot<(u32, u64)>,
    /// A connect-time status or self-advert still to publish, and when to try again.
    pending_status: bool,
    pending_advert: bool,
    retry_at: u32,
    out_save: SaveMask,
    out_reboot: Slot<RebootKind>,
    out_factory_reset: bool,
}

impl<R: Radio, U: UplinkPort> fmt::Debug for ObserverRole<R, U> {
    /// The credentials are not shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObserverRole")
            .field("disp", &self.disp)
            .field("pub_key", &core::str::from_utf8(&self.core.pub_hex))
            .field("dropped", &self.core.dropped)
            .field("status_at", &self.status_at)
            .finish_non_exhaustive()
    }
}

fn modem_of(p: &NodePrefs) -> ModemConfig {
    ModemConfig {
        freq_mhz: p.freq,
        bw_khz: p.bw,
        sf: p.sf,
        cr: p.cr,
    }
}

/// Reads up to `buf.len()` bytes from the start of `path`; the count read.
async fn read_prefix<S: Storage>(
    storage: &mut S,
    path: &str,
    buf: &mut [u8],
) -> Result<usize, StoreError> {
    let mut got = 0;
    while got < buf.len() {
        match storage.read(path, got as u32, &mut buf[got..]).await? {
            0 => break,
            n => got += n.min(buf.len() - got),
        }
    }
    Ok(got)
}

impl<R: Radio, U: UplinkPort> ObserverRole<R, U> {
    /// A role of which every byte is zero (but for what `radio` and `uplink` hold), `const`
    /// so a platform can place it in `.bss` and fill it with [`BootInPlace::boot_in_place`].
    pub const fn blank(radio: R, uplink: U) -> Self {
        Self {
            disp: Dispatcher::blank(radio),
            core: Core {
                uplink,
                prefs: NodePrefs::BLANK,
                creds: ObserverCreds::BLANK,
                ca: Vec::new(),
                pub_hex: [0; PUB_KEY_SIZE * 2],
                timesync: MeshTimeSync::new(false),
                rx: RxStash {
                    rssi: 0.0,
                    score: 0.0,
                    raw: [0; MAX_TRANS_UNIT],
                    len: 0,
                },
                stage: [0; PUB_PAYLOAD_MAX],
                dropped: 0,
                ca_dirty: false,
                creds_unreadable: false,
            },
            id: LocalIdentity::BLANK,
            console: ObsConsole::new(),
            paste: CaPaste::NONE,
            banner: BannerOut::NONE,
            facts: Facts {
                version: None,
                build_date: None,
                model: None,
                build: Slot::Empty,
            },
            wake: Wake::Now,
            last_ms: 0,
            up_ms: 0,
            start_secs: 0,
            status_at: 0,
            trusted: Slot::Empty,
            pending_status: false,
            pending_advert: false,
            retry_at: 0,
            out_save: SaveMask::NONE,
            out_reboot: Slot::Empty,
            out_factory_reset: false,
        }
    }

    /// This node's identity.
    pub fn identity(&self) -> &Identity {
        self.id.identity()
    }

    /// The node prefs.
    pub fn prefs(&self) -> &NodePrefs {
        &self.core.prefs
    }

    /// The WiFi, broker and location settings.
    pub fn creds(&self) -> &ObserverCreds {
        &self.core.creds
    }

    /// The broker CA (PEM), empty if none.
    pub fn ca(&self) -> &[u8] {
        &self.core.ca
    }

    /// The uplink port.
    pub fn uplink(&self) -> &U {
        &self.core.uplink
    }

    /// The uplink port, mutably.
    pub fn uplink_mut(&mut self) -> &mut U {
        &mut self.core.uplink
    }

    /// The dispatcher.
    pub fn dispatcher(&self) -> &Dispatcher<R> {
        &self.disp
    }

    /// Messages dropped since boot: refused by the uplink queue or too long to publish.
    pub fn dropped(&self) -> u32 {
        self.core.dropped
    }

    /// The `packets` topic.
    pub fn packets_topic(&self) -> HString<TOPIC_MAX> {
        self.core.topic("packets")
    }

    /// The `status` topic.
    pub fn status_topic(&self) -> HString<TOPIC_MAX> {
        self.core.topic("status")
    }

    fn tick_uptime(&mut self, now: u32) {
        self.up_ms += u64::from(now.wrapping_sub(self.last_ms));
        self.last_ms = now;
    }

    /// Seconds since boot, as ZephCore counts them: whole seconds of the clock now, less those
    /// at boot.
    fn uptime_secs(&self) -> u32 {
        (self.up_ms / 1000).saturating_sub(self.start_secs) as u32
    }

    /// `publishStatus("online")`: the status message, only while the broker session is up (so
    /// stale messages do not pile up in the queue while it is down).
    pub fn publish_status(&mut self, sys: &mut Sys<'_>) -> Publish {
        if !self.core.uplink.link().mqtt_connected {
            return Publish::Skipped;
        }
        let now = sys.env.ms.millis();
        self.tick_uptime(now);
        let radio = self.disp.radio();
        let s = StatusJson {
            status: "online",
            epoch: sys.env.rtc.now(),
            origin: cstr_bytes(&self.core.prefs.node_name),
            origin_id: &self.core.pub_hex,
            freq: self.core.prefs.freq,
            bw: self.core.prefs.bw,
            sf: self.core.prefs.sf,
            cr: self.core.prefs.cr,
            model: self.facts.model.unwrap_or("unknown"),
            firmware_version: self.facts.version.unwrap_or_default(),
            uptime_secs: self.uptime_secs(),
            noise_floor: radio.noise_floor(),
            recv_errors: radio.stats().recv_errors,
        };
        let r = write_status_json(&mut self.core.stage, &s);
        self.core.publish_json(TopicKind::Status, r)
    }

    /// The time the self-advert may carry: the wall clock, but no later than the last trusted
    /// reading plus the time since. `None` until a trusted source has set the clock.
    fn advert_time(&self, wall: u32) -> Option<u32> {
        let &(secs, at) = self.trusted.as_ref()?;
        let since = (self.up_ms.saturating_sub(at) / 1000).min(u64::from(u32::MAX)) as u32;
        Some(wall.min(secs.saturating_add(since)))
    }

    /// `publishSelfAdvert`: a signed zero-hop advert of this node to the packets topic, when a
    /// position is set and the name is not the generated default.
    ///
    /// Unlike ZephCore, only once the clock comes from a trusted source (the platform's
    /// retained clock, see [`Role::trust_clock`], or a network time sample), and with the
    /// timestamp capped at that reading plus the time since: a signed advert with a far-future
    /// timestamp would make every node reject this identity's later adverts.
    pub fn publish_self_advert(&mut self, sys: &mut Sys<'_>) -> Publish {
        let (lat, lon) = (self.core.creds.lat_e6, self.core.creds.lon_e6);
        if !self_advert_wanted(lat, lon, cstr_bytes(&self.core.prefs.node_name)) {
            return Publish::Skipped;
        }
        let now = sys.env.ms.millis();
        self.tick_uptime(now);
        let Some(ts) = self.advert_time(sys.env.rtc.now()) else {
            return Publish::Skipped;
        };
        let name = cstr_bytes(&self.core.prefs.node_name);
        let mut raw = [0u8; SELF_ADVERT_MAX];
        let n = build_self_advert(&self.id, ts, lat, lon, name, &mut raw);
        let p = PacketJson {
            origin: name,
            origin_id: &self.core.pub_hex,
            epoch: ts,
            raw: &raw[..n],
            packet_type: PAYLOAD_TYPE_ADVERT,
            route_direct: true,
            payload_len: n - 2,
            snr: 0,
            rssi: 0,
            score_x1000: 0,
            hash: None,
        };
        let r = write_packet_json(&mut self.core.stage, &p);
        self.core.publish_json(TopicKind::Packets, r)
    }

    /// `timeSyncTick`: while `meshtimesync` is on, a paced evaluation of the mesh clock
    /// consensus; a step sets the wall clock either way.
    pub fn time_sync_tick(&mut self, sys: &mut Sys<'_>) {
        if self.core.prefs.meshtimesync == 0 {
            return;
        }
        let now = sys.env.ms.millis();
        let wall = sys.env.rtc.now();
        if let Some(t) = self.core.timesync.run_tick(now, wall).new_time {
            // A refusal leaves the clock alone; the next evaluation sees it again.
            let _ = sys.env.rtc.set(t, TimeSource::MeshConsensus);
        }
    }

    /// News from the network side. A time reading sets the clock in either direction (so a
    /// later reading corrects an earlier one) and becomes the trusted reading; it does not hold
    /// off the mesh time sync. A new broker session gets the status and the self-advert.
    fn take_news(&mut self, sys: &mut Sys<'_>) {
        let news = self.core.uplink.take_news();
        if let Some(s) = news.sntp {
            let now = sys.env.ms.millis();
            self.tick_uptime(now);
            let t = s.unix_secs.saturating_add(now.wrapping_sub(s.at_ms) / 1000);
            // `Gps` is the wall clock's external reference that may step back; network time
            // is applied the same way.
            if sys.env.rtc.set(t, TimeSource::Gps).is_ok() {
                self.trusted = Slot::Full((t, self.up_ms));
            }
        }
        if news.connected {
            self.pending_status = true;
            self.pending_advert = true;
            self.retry_at = sys.env.ms.millis();
        }
        self.retry_pending(sys);
    }

    /// Publishes the connect-time status and self-advert still pending; one the queue refused
    /// stays pending and is tried again after [`RETRY_MS`].
    fn retry_pending(&mut self, sys: &mut Sys<'_>) {
        let now = sys.env.ms.millis();
        if !(self.pending_status || self.pending_advert) || !is_due(now, self.retry_at) {
            return;
        }
        if self.pending_status {
            self.pending_status = self.publish_status(sys) == Publish::Dropped;
        }
        if self.pending_advert {
            self.pending_advert = self.publish_self_advert(sys) == Publish::Dropped;
        }
        self.retry_at = now.wrapping_add(RETRY_MS);
    }

    fn run_status_timer(&mut self, sys: &mut Sys<'_>) {
        let now = sys.env.ms.millis();
        if !is_due(now, self.status_at) {
            return;
        }
        self.status_at = self.status_at.wrapping_add(STATUS_PERIOD_MS);
        if is_due(now, self.status_at) {
            // Far behind (a stalled loop): restart the period from now.
            self.status_at = now.wrapping_add(STATUS_PERIOD_MS);
        }
        self.publish_status(sys);
        self.time_sync_tick(sys);
    }
}

impl<R: Radio, U: UplinkPort, S: Storage> BootInPlace<S> for ObserverRole<R, U> {
    /// Loads (or generates and saves) the identity and the prefs from the server store, names
    /// an unnamed node `Observer-XXXXXXXX`, loads the credentials (ZephCore's defaults if the
    /// file is missing or short) and the CA, sets the radio up for receive only, hands the
    /// configuration to the uplink and prints the banner. Never formats anything.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] on a device error reading the identity or prefs, or
    /// [`StoreError::Io`] if the random source cannot produce a usable key in 100 tries.
    async fn boot_in_place(
        &mut self,
        storage: &mut S,
        cfg: &BootCfg,
        sys: &mut Sys<'_>,
        id_rng: &mut dyn CryptoRng,
    ) -> Result<BootReport, StoreError> {
        let mut store = ServerStore::new(&mut *storage, cfg.build);
        let (id, source) = boot_server_identity(&mut store, &mut *id_rng).await?;
        self.id = id;
        let key = self.id.identity().pub_key;
        let mut hex = HString::<{ PUB_KEY_SIZE * 2 }>::new();
        crate::cli::util::write_hex(&mut hex, &key);
        self.core.pub_hex.copy_from_slice(hex.as_bytes());

        let prefs = &mut self.core.prefs;
        *prefs = NodePrefs::repeater(&cfg.build);
        prefs.tx_power_dbm = 0;
        let load = store.load_prefs(prefs).await?;
        // "Repeater" was the shared store's first-boot name; a bare "Observer" is a name the
        // user chose and stays.
        let name = cstr_bytes(&prefs.node_name);
        if name.is_empty() || name == b"Repeater" {
            prefs.node_name.fill(0);
            prefs.node_name[..9].copy_from_slice(b"Observer-");
            prefs.node_name[9..17].copy_from_slice(&self.core.pub_hex[..8]);
            if store.save_prefs(prefs).await.is_err() {
                self.out_save |= SaveMask::PREFS;
            }
        }

        // A missing or short file gives ZephCore's defaults. A device error gives them too,
        // but then they are never written over the file.
        let mut img = zeroize::Zeroizing::new([0u8; CREDS_LEN]);
        let read = read_prefix(&mut *storage, CREDS_PATH, &mut img[..]).await;
        self.core.creds_unreadable = matches!(read, Err(e) if e != StoreError::NotFound);
        let n = read.unwrap_or(0);
        self.core.creds = ObserverCreds::from_bytes(&img[..n]).unwrap_or(ObserverCreds::defaults());
        // The CA file is only written when the CA changes, so one that cannot be read (or is
        // too large) is left alone.
        self.core.ca.clear();
        self.core.ca_dirty = false;
        if let Ok(len) = storage.len(CA_PATH).await
            && let Ok(len) = usize::try_from(len)
            && len <= CA_MAX
            && self.core.ca.resize(len, 0).is_ok()
            && read_prefix(&mut *storage, CA_PATH, &mut self.core.ca).await != Ok(len)
        {
            self.core.ca.as_mut_slice().zeroize();
            self.core.ca.clear();
        }

        self.facts = Facts {
            version: Some(cfg.firmware_version),
            build_date: Some(cfg.build_date),
            model: Some(cfg.manufacturer),
            build: Slot::Full(cfg.build),
        };
        let prefs = &self.core.prefs;
        sys.radio.set_modem(modem_of(prefs));
        sys.radio.set_tx_power(prefs.tx_power_dbm);
        sys.radio.set_rx_boosted_gain(prefs.rx_boost != 0);
        sys.radio.set_tx_gate(TxGate::Unconfigured);
        apply_duty_cycle(prefs, RoleKind::Observer, &mut *sys.radio);

        let now = sys.env.ms.millis();
        self.core.timesync = MeshTimeSync::new(false).with_build_epoch(cfg.build_epoch);
        self.core.timesync.touch(now);
        self.disp.start(now);
        self.wake = Wake::Now;
        self.last_ms = now;
        self.up_ms = u64::from(now);
        self.start_secs = u64::from(now / 1000);
        self.status_at = now.wrapping_add(STATUS_PERIOD_MS);

        self.start_banner(false, &mut *sys.console);
        self.core.uplink.set_ca(&self.core.ca);
        self.core.configure(Reconnect::Wifi);
        Ok(BootReport {
            identity: source,
            prefs: load,
        })
    }
}

impl<R: Radio, U: UplinkPort> RoleInfo for ObserverRole<R, U> {
    const KIND: RoleKind = RoleKind::Observer;
    fn identity(&self) -> &Identity {
        self.id.identity()
    }
    fn prefs(&self) -> &NodePrefs {
        &self.core.prefs
    }
}

impl<R: Radio, U: UplinkPort> Role for ObserverRole<R, U> {
    /// Console lines, the receive path, radio maintenance, the network's news and the status
    /// timer, in ZephCore's order.
    fn on_event(&mut self, _ev: MeshEvent, sys: &mut Sys<'_>) -> Effects {
        let now = sys.env.ms.millis();
        self.tick_uptime(now);
        self.core.timesync.touch(now);
        self.service_console(sys);
        self.wake = self.disp.poll(&mut self.core, &mut sys.env);
        let now = sys.env.ms.millis();
        if self.disp.ms_until_maintenance(true, now) == Some(0) {
            self.disp.maintenance(&mut self.core, &mut sys.env);
        }
        self.take_news(sys);
        self.run_status_timer(sys);
        Effects {
            save: core::mem::replace(&mut self.out_save, SaveMask::NONE),
            reboot: self.out_reboot.take(),
            factory_reset: core::mem::take(&mut self.out_factory_reset),
            ..Effects::NONE
        }
    }

    /// The platform's retained clock is a trusted reading for the self-advert.
    fn trust_clock(&mut self, rtc_now: u32, now_ms: u32) {
        self.tick_uptime(now_ms);
        self.trusted = Slot::Full((rtc_now, self.up_ms));
    }

    fn next_deadline(&self, now_ms: u32) -> Option<u32> {
        let mut best = self.status_at;
        let mut consider = |t: u32| {
            if (t.wrapping_sub(now_ms) as i32) < (best.wrapping_sub(now_ms) as i32) {
                best = t;
            }
        };
        match self.wake {
            Wake::Now => consider(now_ms),
            Wake::At(t) => consider(t),
            Wake::Idle => {}
        }
        if let Some(ms) = self.disp.ms_until_maintenance(true, now_ms) {
            consider(now_ms.wrapping_add(ms));
        }
        if self.pending_status || self.pending_advert {
            consider(self.retry_at);
        }
        // The rest of the banner goes out as the console drains.
        if self.banner.is_active() {
            consider(now_ms.wrapping_add(BANNER_RETRY_MS));
        }
        Some(best)
    }
}

impl<R: Radio, U: UplinkPort, S: Storage> Persist<S> for ObserverRole<R, U> {
    /// PREFS to `prefs.json`; UPLINK to the credentials file (atomically, from a buffer wiped
    /// after use) and the CA file (removed when there is no CA).
    async fn save(&mut self, mask: SaveMask, storage: &mut S) -> Result<(), SaveFailed> {
        let mut failed = SaveMask::NONE;
        let mut first: Option<StoreError> = None;
        let mut note = |bit: SaveMask, r: Result<(), StoreError>| {
            if let Err(e) = r {
                failed |= bit;
                first.get_or_insert(e);
            }
        };
        if mask.contains(SaveMask::PREFS) {
            let build = self.facts.build.as_ref().copied().unwrap_or_default();
            let r = ServerStore::new(&mut *storage, build)
                .save_prefs(&self.core.prefs)
                .await
                .map(|_| ());
            note(SaveMask::PREFS, r);
        }
        if mask.contains(SaveMask::UPLINK) {
            let creds = if self.core.creds_unreadable {
                // The file is there but could not be read: keep it rather than write defaults
                // over the settings it holds.
                Err(StoreError::Io)
            } else {
                let img = self.core.creds.to_bytes();
                storage
                    .write_atomic(CREDS_PATH, &mut SliceSource::new(&img[..]))
                    .await
            };
            let ca = if !self.core.ca_dirty {
                Ok(())
            } else if self.core.ca.is_empty() {
                match storage.remove(CA_PATH).await {
                    Err(StoreError::NotFound) => Ok(()),
                    r => r,
                }
            } else {
                storage
                    .write_atomic(CA_PATH, &mut SliceSource::new(&self.core.ca))
                    .await
            };
            if ca.is_ok() {
                self.core.ca_dirty = false;
            }
            note(SaveMask::UPLINK, creds.and(ca));
        }
        match first {
            None => Ok(()),
            Some(error) => Err(SaveFailed { failed, error }),
        }
    }
}
