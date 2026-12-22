//! The observer role: a listen-only node that reports every received packet to an MQTT
//! broker in meshcoretomqtt JSON (ZephCore `app/ObserverMesh.cpp`, `app/main_observer.cpp`).
//!
//! A bare [`Dispatcher`] with no mesh layer and no seen-table, so every reception is reported,
//! the same flood packet once per copy heard (each with its own SNR and RSSI). The role never
//! transmits: its transmit gate stays closed.
//!
//! The role owns the serial CLI and the mesh time sync; the uplink engine is the
//! [`UplinkAddon`] it embeds (the settings, the JSON, the topics, the self-advert, the status
//! timer, the extra brokers and their login tokens). The add-on reaches the network only
//! through an [`UplinkPort`]: it queues messages and hands over configuration; the network side
//! connects, publishes and reports back through [`UplinkPort::take_news`], raising
//! [`UPLINK_EVENT`].
//!
//! Storage is the repeater's (`/repeater/prefs.json`, `/repeater/_main.id`), so a repeater
//! flashed as an observer keeps its identity; the credentials are ZephCore's
//! `/repeater/obs_creds`, an optional broker CA is kept in `/repeater/obs_ca.pem`, and the extra
//! brokers in `/repeater/uplink_brokers`.

pub mod advert;
mod cli;
pub mod json;
#[cfg(test)]
mod tests;

use core::fmt;

use heapless::String as HString;
use meshcore::consts::{MAX_ADVERT_DATA_SIZE, PAYLOAD_TYPE_ADVERT, PUB_KEY_SIZE, SIGNATURE_SIZE};
use meshcore::dispatcher::{DispatchHandler, DispatchIo, Dispatcher, RecvAction, Wake};
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::packet::Packet;
use meshcore::radio::Radio;
use meshcore::rng::CryptoRng;
use meshcore::time::TimeSource;

use self::cli::{BANNER_RETRY_MS, BannerOut, CaPaste, ObsConsole};
use crate::datastore::ServerStore;
use crate::effects::{Effects, ModemConfig, RebootKind, SaveMask};
use crate::ext::timesync::{HOP_CAP, MeshTimeSync};
use crate::prefs::{BuildDefaults, NodePrefs, cstr_bytes};
use crate::role::{
    BootCfg, BootInPlace, BootReport, MeshEvent, Persist, Role, RoleInfo, RoleKind, SaveFailed,
    Slot, Sys,
};
use crate::roles::radio_glue::apply_duty_cycle;
use crate::roles::server::boot::clear_stale_marker;
use crate::roles::server::{boot_server_identity, is_due};
use crate::storage::{Storage, StoreError};
use crate::tx_guard::{TxGate, TxGuard};
use crate::uplink::addon::{Profile, StatusFacts, UplinkAddon, UplinkHook};
pub use crate::uplink::addon::{Publish, RETRY_MS, STATUS_PERIOD_MS};
use crate::uplink::{
    NET_STEP_TRUST_SECS, ObserverCreds, TARGETS_ALL, TOPIC_MAX, UplinkPort, below_sign_ceiling,
    net_time_signable,
};

/// Raised by the network side when a broker session comes up, a broker wants a login token,
/// or a time reading arrives. A hint only: the role checks [`UplinkPort::take_news`] on every
/// step.
pub const UPLINK_EVENT: MeshEvent = MeshEvent::role(0);

/// The part of the role the dispatcher calls into (it cannot hold the dispatcher itself).
struct Core<U: UplinkPort> {
    addon: UplinkAddon<U>,
    prefs: NodePrefs,
    timesync: MeshTimeSync,
    /// The score of the frame being dispatched (`log_rx`).
    score: f32,
}

impl<U: UplinkPort> Core<U> {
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
        self.addon.on_rx(pkt, self.score, epoch);
        self.harvest_time_sample(pkt, io.millis());
        RecvAction::Release
    }

    fn log_rx_raw(&mut self, snr: f32, rssi: f32, raw: &[u8]) {
        self.addon.on_rx_raw(snr, rssi, raw);
    }

    fn log_rx(&mut self, _p: &Packet, _len: usize, score: f32) {
        self.score = score;
    }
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
    /// The mesh time sync runs on the status timer's period (ZephCore's `status_timer`).
    sync_at: u32,
    /// When the uplink next has work.
    uplink_at: Option<u32>,
    /// The last clock reading from a trusted source (the platform's retained clock or a
    /// network time sample): UNIX seconds and the unwrapped millisecond clock then.
    trusted: Slot<(u32, u64)>,
    out_save: SaveMask,
    out_reboot: Slot<RebootKind>,
    out_factory_reset: bool,
    /// Whether a preset was set. The observer never transmits, but it shares its prefs and the
    /// `radio_unset` marker with the roles that do.
    tx: TxGuard,
}

impl<R: Radio, U: UplinkPort> fmt::Debug for ObserverRole<R, U> {
    /// The credentials are not shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObserverRole")
            .field("disp", &self.disp)
            .field("uplink", &self.core.addon)
            .field("sync_at", &self.sync_at)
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

/// The status facts of the observer: it never forwards. The airtimes are the dispatcher's
/// (`tx_air_secs` stays 0: the observer never transmits).
fn status_facts<'a, R: Radio>(
    facts: &'a Facts,
    prefs: &NodePrefs,
    disp: &Dispatcher<R>,
    uptime_secs: u32,
    wall: u32,
) -> StatusFacts<'a> {
    let radio = disp.radio();
    let d = disp.stats();
    let rs = radio.stats();
    StatusFacts {
        model: facts.model.unwrap_or("unknown"),
        firmware_version: facts.version.unwrap_or_default(),
        radio: modem_of(prefs),
        repeat: false,
        battery_mv: 0,
        uptime_secs,
        debug_flags: 0,
        queue_len: 0,
        noise_floor: radio.noise_floor(),
        tx_air_secs: d.total_air_ms / 1000,
        rx_air_secs: d.rx_air_ms / 1000,
        recv_errors: rs.recv_errors,
        packets_recv: rs.recv,
        packets_sent: rs.sent,
        epoch: wall,
    }
}

impl<R: Radio, U: UplinkPort> ObserverRole<R, U> {
    /// A role of which every byte is zero (but for what `radio` and `uplink` hold), `const`
    /// so a platform can place it in `.bss` and fill it with [`BootInPlace::boot_in_place`].
    pub const fn blank(radio: R, uplink: U) -> Self {
        Self {
            disp: Dispatcher::blank(radio),
            core: Core {
                // Profile 0 keeps the blank all zero; the boot sets the observer's.
                addon: UplinkAddon::blank(uplink, Profile::Node),
                prefs: NodePrefs::BLANK,
                timesync: MeshTimeSync::new(false),
                score: 0.0,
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
            sync_at: 0,
            uplink_at: None,
            trusted: Slot::Empty,
            out_save: SaveMask::NONE,
            out_reboot: Slot::Empty,
            out_factory_reset: false,
            tx: TxGuard::new(),
        }
    }

    /// Sets how many broker slots the board runs (see [`UplinkAddon::set_broker_cap`]). Call
    /// it before boot.
    pub fn set_broker_cap(&mut self, cap: usize) {
        self.core.addon.set_broker_cap(cap);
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
        self.core.addon.creds()
    }

    /// The broker CA (PEM), empty if none.
    pub fn ca(&self) -> &[u8] {
        self.core.addon.ca()
    }

    /// The uplink add-on.
    pub fn addon(&self) -> &UplinkAddon<U> {
        &self.core.addon
    }

    /// The uplink port.
    pub fn uplink(&self) -> &U {
        self.core.addon.port()
    }

    /// The uplink port, mutably.
    pub fn uplink_mut(&mut self) -> &mut U {
        self.core.addon.port_mut()
    }

    /// The dispatcher.
    pub fn dispatcher(&self) -> &Dispatcher<R> {
        &self.disp
    }

    /// Messages dropped since boot: refused by the uplink queue or too long to publish.
    pub fn dropped(&self) -> u32 {
        self.core.addon.dropped()
    }

    /// The `packets` topic.
    pub fn packets_topic(&self) -> HString<TOPIC_MAX> {
        self.core.addon.topic("packets")
    }

    /// The `status` topic.
    pub fn status_topic(&self) -> HString<TOPIC_MAX> {
        self.core.addon.topic("status")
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

    /// `publishStatus("online")` to every broker that is up (none up: skipped, so stale
    /// messages do not pile up in the queue while they are down).
    pub fn publish_status(&mut self, sys: &mut Sys<'_>) -> Publish {
        let now = sys.env.ms.millis();
        self.tick_uptime(now);
        let wall = sys.env.rtc.now();
        let up = self.uptime_secs();
        let f = status_facts(&self.facts, &self.core.prefs, &self.disp, up, wall);
        self.core.addon.publish_status(TARGETS_ALL, wall, &f)
    }

    /// The time the self-advert and the login tokens may carry: the wall clock, but no later
    /// than the last trusted reading plus the time since. `None` until a trusted source has
    /// set the clock.
    ///
    /// A wall clock behind that reading (it slewed back to the true time) becomes the reading,
    /// so the slack kept ahead of the clock shrinks to nothing; the clock never goes back, so
    /// neither does the time returned.
    fn trusted_time(&mut self, wall: u32) -> Option<u32> {
        let &(secs, at) = self.trusted.as_ref()?;
        let since = (self.up_ms.saturating_sub(at) / 1000).min(u64::from(u32::MAX)) as u32;
        let projected = secs.saturating_add(since);
        if wall < projected {
            self.trusted = Slot::Full((wall, self.up_ms));
            return Some(wall);
        }
        Some(projected)
    }

    /// `publishSelfAdvert`: a signed zero-hop advert of this node to the packets topic, when a
    /// position is set and the name is not the generated default.
    ///
    /// Unlike ZephCore, only once the clock comes from a trusted source (the platform's
    /// retained clock, see [`Role::trust_clock`], or a network time sample), and with the
    /// timestamp capped at that reading plus the time since: a signed advert with a far-future
    /// timestamp would make every node reject this identity's later adverts.
    pub fn publish_self_advert(&mut self, sys: &mut Sys<'_>) -> Publish {
        let now = sys.env.ms.millis();
        self.tick_uptime(now);
        let ts = self.trusted_time(sys.env.rtc.now());
        self.core
            .addon
            .publish_self_advert(TARGETS_ALL, ts, &self.id)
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

    /// The uplink's periodic work (see [`UplinkHook::service`]). A time reading sets the
    /// clock in either direction (so a later reading corrects an earlier one); it does not hold
    /// off the mesh time sync. It becomes the trusted reading when [`net_time_signable`] allows:
    /// inside the token window, and within a day of the trusted reading unless the mesh time
    /// sync's consensus agrees.
    fn service_uplink(&mut self, sys: &mut Sys<'_>) {
        let now = sys.env.ms.millis();
        self.tick_uptime(now);
        let wall = sys.env.rtc.now();
        let trusted = self.trusted_time(wall);
        let up = self.uptime_secs();
        let f = status_facts(&self.facts, &self.core.prefs, &self.disp, up, wall);
        let (sntp, next) = self.core.addon.service(now, trusted, &self.id, &f);
        self.uplink_at = next;
        if let Some(s) = sntp {
            let t = s.unix_secs.saturating_add(now.wrapping_sub(s.at_ms) / 1000);
            // `Gps` is the wall clock's external reference, whose earlier times are slewed
            // to; network time is applied the same way.
            let cur = self.trusted.as_ref().map(|&(secs, at)| {
                let since = (self.up_ms.saturating_sub(at) / 1000).min(u64::from(u32::MAX));
                secs.saturating_add(since as u32)
            });
            let ts = &self.core.timesync;
            let signable = net_time_signable(t, ts.build_epoch(), cur, || {
                ts.corroborates(now, t, NET_STEP_TRUST_SECS)
            });
            if sys.env.rtc.set(t, TimeSource::Gps).is_ok() && signable {
                // An earlier time is slewed to: what is signed never goes back with it, or the
                // next advert would carry a time below one already published.
                let secs = if t < wall { t.max(cur.unwrap_or(0)) } else { t };
                self.trusted = Slot::Full((secs, self.up_ms));
            }
        }
    }

    /// The mesh time sync, on the status timer's period.
    fn run_sync_timer(&mut self, sys: &mut Sys<'_>) {
        let now = sys.env.ms.millis();
        if !is_due(now, self.sync_at) {
            return;
        }
        self.sync_at = self.sync_at.wrapping_add(STATUS_PERIOD_MS);
        if is_due(now, self.sync_at) {
            // Far behind (a stalled loop): restart the period from now.
            self.sync_at = now.wrapping_add(STATUS_PERIOD_MS);
        }
        self.time_sync_tick(sys);
    }
}

impl<R: Radio, U: UplinkPort, S: Storage> BootInPlace<S> for ObserverRole<R, U> {
    /// Loads (or generates and saves) the identity and the prefs from the server store, names
    /// an unnamed node `Observer-XXXXXXXX`, loads the uplink settings (ZephCore's defaults if
    /// the credential file is missing or short), sets the radio up for receive only, hands the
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
        self.core.addon.set_profile(Profile::Observer);
        let mut store = ServerStore::new(&mut *storage, cfg.build);
        let (id, source) = boot_server_identity(&mut store, &mut *id_rng).await?;
        self.id = id;
        let key = self.id.identity().pub_key;
        let mut hex = HString::<{ PUB_KEY_SIZE * 2 }>::new();
        crate::cli::util::write_hex(&mut hex, &key);

        let prefs = &mut self.core.prefs;
        *prefs = NodePrefs::repeater(&cfg.build);
        prefs.tx_power_dbm = 0;
        let load = store.load_prefs(prefs).await?;
        self.tx.boot(store.radio_preset(&load).await);
        let mut store = store.with_radio_unset(self.tx.is_unset());
        // "Repeater" was the shared store's first-boot name; a bare "Observer" is a name the
        // user chose and stays.
        let name = cstr_bytes(&prefs.node_name);
        if name.is_empty() || name == b"Repeater" {
            prefs.node_name.fill(0);
            prefs.node_name[..9].copy_from_slice(b"Observer-");
            prefs.node_name[9..17].copy_from_slice(&hex.as_bytes()[..8]);
            if store.save_prefs(prefs).await.is_err() {
                self.out_save |= SaveMask::PREFS;
            }
        }

        // A settings file that cannot be read leaves its defaults in RAM, never written over
        // the file; the observer runs on either way.
        let name = cstr_bytes(&self.core.prefs.node_name);
        let _ = self
            .core
            .addon
            .load(&mut *storage, &key, name, cfg.build_epoch)
            .await;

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
        sys.radio.set_fem_rx_gain(prefs.fem_rxgain != 0);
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
        self.sync_at = now.wrapping_add(STATUS_PERIOD_MS);
        self.uplink_at = Some(self.sync_at);

        self.start_banner(false, &mut *sys.console);
        self.core.addon.start(now);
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
    /// Console lines, the receive path, radio maintenance, the uplink (the network's news,
    /// tokens, the status timer) and the mesh time sync, in ZephCore's order.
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
        self.service_uplink(sys);
        self.run_sync_timer(sys);
        Effects {
            save: core::mem::replace(&mut self.out_save, SaveMask::NONE),
            reboot: self.out_reboot.take(),
            factory_reset: core::mem::take(&mut self.out_factory_reset),
            ..Effects::NONE
        }
    }

    /// The platform's retained clock is a trusted reading for the self-advert and the tokens,
    /// up to two years after the build ([`below_sign_ceiling`]).
    fn trust_clock(&mut self, rtc_now: u32, now_ms: u32) {
        self.tick_uptime(now_ms);
        if below_sign_ceiling(rtc_now, self.core.timesync.build_epoch()) {
            self.trusted = Slot::Full((rtc_now, self.up_ms));
        }
    }

    fn next_deadline(&self, now_ms: u32) -> Option<u32> {
        let mut best = self.sync_at;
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
        if let Some(t) = self.uplink_at {
            consider(t);
        }
        // The rest of the banner goes out as the console drains.
        if self.banner.is_active() {
            consider(now_ms.wrapping_add(BANNER_RETRY_MS));
        }
        Some(best)
    }
}

impl<R: Radio, U: UplinkPort, S: Storage> Persist<S> for ObserverRole<R, U> {
    /// PREFS to `prefs.json`; UPLINK to the credentials file, the CA file and the extra
    /// brokers file (see [`UplinkHook::save`]).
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
            let mut store =
                ServerStore::new(&mut *storage, build).with_radio_unset(self.tx.is_unset());
            let r = store.save_prefs(&self.core.prefs).await.map(|_| ());
            if r.is_ok() {
                clear_stale_marker(&mut store, &mut self.tx).await;
            }
            note(SaveMask::PREFS, r);
        }
        if mask.contains(SaveMask::UPLINK) {
            let r = self.core.addon.save(&mut *storage).await;
            note(SaveMask::UPLINK, r);
        }
        match first {
            None => Ok(()),
            Some(error) => Err(SaveFailed { failed, error }),
        }
    }
}
