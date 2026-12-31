//! `RepeaterMesh`: the repeater's mesh handler (`app/RepeaterMesh.cpp`).
//!
//! It holds the prefs, ACL, neighbours, regions, rate limiters and timers, answers logins and
//! requests, and decides what to forward. It runs inside `ZcPolicy`, which owns the dispatcher
//! policy and the adaptive delays. Anything that needs the mesh, the board or the radio (stats
//! replies, the CLI) is queued as a [`Job`] and run by the role after `mesh.poll`.
//!
//! Logging: nothing here logs frame bytes, keys or passwords.
//!
//! Every received frame goes to the uplink hook `A` (raw, then decoded), as ZephCore's
//! `logRxRaw` and `logRx` feed its MQTT uplink. [`NoUplink`] makes both calls nothing.
//!
//! The bridge hook `B` gets every frame sent (`logTx`) and received (`logRx`) and sends those
//! from the source `bridge.source` selects. [`NoBridge`] makes both calls nothing.
//!
//! The extension `X` opens its own channels, hears adverts, may refuse a forward and may put
//! other values of a few settings in effect ([`RepeaterMesh::prefs`] always holds the owner's).
//! [`NoExt`] makes all of that nothing.

use heapless::{Deque, Vec};
use meshcore::acl::{
    ClientAcl, OUT_PATH_UNKNOWN, PERM_ACL_ADMIN, PERM_ACL_GUEST, PERM_ACL_READ_ONLY,
    PERM_ACL_ROLE_MASK, SensorExtra,
};
use meshcore::advert::{ADV_TYPE_REPEATER, AdvertDataBuilder, AdvertDataParser};
use meshcore::consts::{
    MAX_ADVERT_DATA_SIZE, MAX_PACKET_PAYLOAD, MAX_PATH_SIZE, PAYLOAD_TYPE_ANON_REQ,
    PAYLOAD_TYPE_GRP_DATA, PAYLOAD_TYPE_REQ, PAYLOAD_TYPE_RESPONSE, PAYLOAD_TYPE_TXT_MSG,
    PUB_KEY_SIZE, ROUTE_TYPE_TRANSPORT_FLOOD,
};
use meshcore::crypto::sha256_into;
use meshcore::dispatcher::ERR_EVENT_DIAG1;
use meshcore::envelope::Envelope;
use meshcore::identity::{GroupChannel, Identity, LocalIdentity};
use meshcore::mesh::{
    MAX_DATAGRAM_DATA, MAX_HASH_MATCHES, MAX_SEARCH_RESULTS, MeshCtx, MeshHandler, max_reply_len,
};
use meshcore::packet::Packet;
use meshcore::pool::PacketHandle;
use meshcore::region::{MAX_REGION_ENTRIES, REGION_DENY_FLOOD, RegionEntry, RegionMap};
use meshcore::time::UniqueTime;
use meshcore::transport_key::TransportKeyStore;
use meshcore::transport_key::{TRANSPORT_KEY_SIZE, TransportKey};
use meshcore::txt::{
    TXT_TYPE_CLI_COMMAND, TXT_TYPE_CLI_DATA, TXT_TYPE_PLAIN, c_str, is_text_then_padding,
    is_valid_utf8_text_and_padding,
};
use zeroize::Zeroize;

use super::ext_host::HostSlot;
use super::flood_filter::{FloodFilter, Verdict};
use crate::board::TelemetryLpp;
use crate::bridge::{BridgeHook, BridgeSrc, NoBridge};
use crate::cli::util::cli_on_off;
use crate::cli::{CliCaps, Neighbor, RegionState};
use crate::effects::{ModemConfig, SaveMask};
use crate::ext::dead_pair::DeadPairFilter;
use crate::ext::lbt_backoff::discover_reply_delay_ms;
use crate::ext::rate_limiter::RateLimiter;
use crate::ext::req_limit::ReqLimit;
use crate::ext::timesync::MeshTimeSync;
use crate::ext::twin_guard::TwinGuard;
use crate::extension::{AdvertRx, GroupRx, HopInfo, NoExt, OverlayKey, RepeaterExt, RouteType};
use crate::policy::{ZcConfigSource, ZcPolicyConfig};
use crate::prefs::{LOOP_DETECT_MINIMAL, LOOP_DETECT_MODERATE, NodePrefs, cstr_bytes};
use crate::role::Slot;
use crate::roles::server::low_batt::LowBattery;
use crate::roles::server::owner::owner_info_reply;
use crate::roles::server::pktlog::PacketLog;
use crate::roles::server::scope::{reply_delay_ms, send_flood_scoped};
use crate::roles::server::telemetry;
pub use crate::roles::server::telemetry::TELEM_SUBSCRIBE_MAX_SECS;
use crate::roles::server::{
    ClockAnchor, PwMatch, ReplyEchoGuard, ReplyRoute, ReplyScope, ScopeChoice, Secret, StatsInput,
    TsFlush, admin_last, choose_reply_route, choose_reply_scope, copy_path, hop_limit_exceeded,
    is_due, is_own_reply, is_unscoped_flood, match_server_password, note_reply, read_u32,
};
use crate::uplink::addon::{NoUplink, UplinkHook};

/// Neighbour table size (`CONFIG_ZEPHCORE_MAX_NEIGHBOURS` default).
pub const MAX_NEIGHBOURS: usize = 50;
/// Remote requests and commands queued between two polls.
pub const JOB_QUEUE_DEPTH: usize = 4;
/// Delay of a reply to a request (`SERVER_RESPONSE_DELAY`). None, as with the ACK below: the
/// dispatcher's channel access decides when a reply goes on air (ZephCore 1.19.2). A CLI reply can
/// have to wait (`reply_delay_ms`).
pub const SERVER_RESPONSE_DELAY_MS: u32 = 0;
/// Delay of the ACK of a legacy plain-text command (`TXT_ACK_DELAY`).
pub const TXT_ACK_DELAY_MS: u32 = 0;
/// `FIRMWARE_VER_LEVEL` in the login reply.
const FIRMWARE_VER_LEVEL: u8 = 2;

const REQ_TYPE_GET_STATUS: u8 = 0x01;
const REQ_TYPE_GET_TELEMETRY_DATA: u8 = 0x03;
const REQ_TYPE_GET_ACCESS_LIST: u8 = 0x05;
const REQ_TYPE_GET_NEIGHBOURS: u8 = 0x06;
const REQ_TYPE_GET_OWNER_INFO: u8 = 0x07;
/// `REQ_TYPE_SUBSCRIBE` (MeshCore 1.19): telemetry pushes on change.
const REQ_TYPE_SUBSCRIBE: u8 = 0x08;
/// `REQ_TYPE_UNSUBSCRIBE` (MeshCore 1.19).
const REQ_TYPE_UNSUBSCRIBE: u8 = 0x09;

/// Seconds between the sensor readings that feed subscriber pushes
/// (`SENSOR_READ_INTERVAL_SECS`).
pub const SENSOR_READ_INTERVAL_SECS: u32 = 60;

const ANON_REQ_TYPE_REGIONS: u8 = 0x01;
const ANON_REQ_TYPE_OWNER: u8 = 0x02;
const ANON_REQ_TYPE_BASIC: u8 = 0x03;

const CTL_TYPE_NODE_DISCOVER_REQ: u8 = 0x80;
const CTL_TYPE_NODE_DISCOVER_RESP: u8 = 0x90;

/// `sizeof(RepeaterStats)`.
const STATS_LEN: usize = 56;

/// `max_loop_minimal`, `_moderate` and `_strict`, indexed by hash size.
const MAX_LOOP_MINIMAL: [u8; 4] = [0, 4, 2, 1];
const MAX_LOOP_MODERATE: [u8; 4] = [0, 2, 1, 1];
const MAX_LOOP_STRICT: [u8; 4] = [0, 1, 1, 1];

/// What a queued job is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobKind {
    /// A `REQ` (status, telemetry, ACL, neighbours, owner info).
    Req,
    /// A remote CLI command (text message from an admin).
    Cli,
}

/// A remote request or command, run after `mesh.poll` (design: remote CLI queued, depth 4).
#[derive(Debug)]
pub(crate) struct Job {
    pub(crate) kind: JobKind,
    pub(crate) client: Identity,
    /// The sender's timestamp.
    pub(crate) ts: u32,
    pub(crate) is_flood: bool,
    pub(crate) hash_size: u8,
    pub(crate) path: [u8; MAX_PATH_SIZE],
    pub(crate) path_len: u8,
    /// CLI: the command got a flood ACK. The reply then floods too, even if a path was learnt since:
    /// a direct packet has a higher priority and would overtake the ACK.
    pub(crate) flood_ack: bool,
    /// Most bytes the reply to a REQ may have ([`max_reply_len`] of the request).
    pub(crate) reply_max: usize,
    pub(crate) scope: ReplyScope,
    /// The id of the request's region when it arrived in a non-wildcard one, else 0.
    pub(crate) region_id: u16,
    /// REQ: the payload after the timestamp. CLI: the command text.
    pub(crate) data: Vec<u8, MAX_PACKET_PAYLOAD>,
}

impl Drop for Job {
    fn drop(&mut self) {
        // A command can carry a password.
        self.data.as_mut_slice().zeroize();
    }
}

/// The repeater's mesh handler; `A` is the uplink it feeds, `B` the bridge, `X` the extension.
#[derive(Debug)]
pub struct RepeaterMesh<A = NoUplink, B = NoBridge, X: RepeaterExt = NoExt> {
    /// The owner's settings. What the extension overrides is read with [`eff`](Self::eff) and
    /// never written here, so it cannot reach `prefs.json`.
    pub(crate) prefs: NodePrefs,
    /// The low-battery mode; its eco lies over the prefs.
    pub(crate) low_batt: LowBattery,
    /// Set by [`init`](Self::init); a [`Slot`] because `CliCaps` has niches.
    caps: Slot<CliCaps>,
    fw_version: Option<&'static str>,
    build_date: Option<&'static str>,
    manufacturer: Option<&'static str>,
    pub(crate) acl: ClientAcl,
    /// The clock as trusted sources set it; the admin replay floor follows it.
    pub(crate) anchor: ClockAnchor,
    /// The clock as the sources the uplink may sign with set it: the local console, GPS, the
    /// retained clock and network time (see `crate::uplink::net_time_signable`). A remote
    /// admin's `time` or `clock sync` moves only [`anchor`](Self::anchor).
    pub(crate) sign_anchor: ClockAnchor,
    /// The live GPS position in degrees (ZephCore `sensors.node_lat/lon`): what `gps advert share`
    /// advertises and `gps setloc` copies; 0, 0 until the first fix. Never saved.
    pub(crate) live_lat: f64,
    /// See `live_lat`.
    pub(crate) live_lon: f64,
    /// Client timestamps not yet in the sidecar file.
    pub(crate) ts_flush: TsFlush,
    pub(crate) regions: RegionState,
    key_store: TransportKeyStore,
    default_scope: TransportKey,
    pub(crate) neighbours: [Neighbor; MAX_NEIGHBOURS],
    discover_limiter: RateLimiter,
    anon_limiter: RateLimiter,
    login_fail_limiter: RateLimiter,
    /// Logins refused by the failed-login limit (ZephCore only logs them).
    pub(crate) login_rate_limited: u32,
    /// The last CLI replies, refused when they come back as commands.
    pub(crate) reply_echo: ReplyEchoGuard,
    pending_discover_tag: u32,
    pending_discover_until: u32,
    unique: UniqueTime,
    pub(crate) jobs: Deque<Job, JOB_QUEUE_DEPTH>,
    /// Stores the mesh hooks asked to write, drained by the role.
    pub(crate) pending_save: SaveMask,
    /// The packet log file (`log start`, `log`, `log erase`).
    pub(crate) pktlog: PacketLog,
    pub(crate) staged_identity: Option<LocalIdentity>,
    pub(crate) next_local_advert: Option<u32>,
    pub(crate) next_flood_advert: Option<u32>,
    pub(crate) initial_advert_at: Option<u32>,
    /// An automatic advert is held while the clock's GPS time is not vouched for, sent once it
    /// is; `held_flood`: a flood one. Two flags, not an `Option`, so a blank role is all zero.
    pub(crate) advert_held: bool,
    pub(crate) held_flood: bool,
    pub(crate) set_radio_at: Option<u32>,
    pub(crate) revert_radio_at: Option<u32>,
    pub(crate) pending_radio: Option<ModemConfig>,
    /// Mesh time sync, fed by [`on_advert_recv`](MeshHandler::on_advert_recv) and
    /// ticked by the role. Not forward-only.
    pub(crate) timesync: MeshTimeSync,
    /// The flood spam filter (advert gap, per-source rate) and the flood drop counters.
    pub(crate) flood_filter: FloodFilter,
    /// The dead-pair filter (`filter ...`): flood requests whose target never answers.
    pub(crate) dead_pair: DeadPairFilter,
    /// The filter's clock: minutes of uptime (wrapping), set by the role before each pass.
    pub(crate) dead_pair_min: u16,
    /// The request rate limiter (`filter rate ...`): flood requests of a class that sends too
    /// many.
    pub(crate) req_limit: ReqLimit,
    /// The limiter's clock: seconds of uptime (wrapping), set by the role before each pass.
    pub(crate) req_limit_s: u16,
    /// The twin guard (`twin.guard`): damaged copies of floods this node forwarded.
    pub(crate) twins: TwinGuard,
    /// Twins not forwarded since boot or `clear stats`.
    pub(crate) twins_refused: u32,
    /// The uplink: every received frame is offered to it.
    pub(crate) uplink: A,
    /// The bridge: the packets sent or received are offered to it.
    pub(crate) bridge: B,
    /// The extension. Its hooks run only while [`ext_active`](Self::ext_active).
    pub(crate) ext: X,
    /// The role's own state about it.
    pub(crate) ext_host: X::Host,
    /// The telemetry last built: the reading for subscriber pushes (MeshCore 1.19), or the
    /// masked reading for a telemetry request. Each user builds it right before reading it.
    pub(crate) telemetry: TelemetryLpp,
    /// RTC second of the last reading (or of the last pass with no subscriber).
    pub(crate) last_read_rtc: u32,
    /// Monotonic time the role wakes for the next reading while a subscription is active.
    pub(crate) next_read_ms: Option<u32>,
}

impl<A, B, X: RepeaterExt> ZcConfigSource for RepeaterMesh<A, B, X> {
    fn zc_config(&self) -> ZcPolicyConfig {
        ZcPolicyConfig::from_prefs(&self.prefs, None)
    }
}

impl<A: UplinkHook, B: BridgeHook, X: RepeaterExt> RepeaterMesh<A, B, X> {
    /// A handler of which every byte is zero (but for what `uplink`, `bridge` and
    /// `ext` hold), so a role holding it can live in `.bss`. Not usable until [`init`](Self::init) has run.
    pub(crate) const fn blank(uplink: A, bridge: B, ext: X) -> Self {
        Self {
            prefs: NodePrefs::BLANK,
            low_batt: LowBattery::new(),
            caps: Slot::Empty,
            fw_version: None,
            build_date: None,
            manufacturer: None,
            acl: ClientAcl::new(),
            anchor: ClockAnchor::new(),
            sign_anchor: ClockAnchor::new(),
            live_lat: 0.0,
            live_lon: 0.0,
            ts_flush: TsFlush::new(),
            regions: RegionState::blank(),
            key_store: TransportKeyStore::new(),
            default_scope: TransportKey {
                key: [0; TRANSPORT_KEY_SIZE],
            },
            neighbours: [Neighbor {
                pub_key: [0; 32],
                heard_timestamp: 0,
                snr: 0,
            }; MAX_NEIGHBOURS],
            discover_limiter: RateLimiter::new(0, 0),
            anon_limiter: RateLimiter::new(0, 0),
            login_fail_limiter: RateLimiter::new(0, 0),
            login_rate_limited: 0,
            reply_echo: ReplyEchoGuard::new(),
            pending_discover_tag: 0,
            pending_discover_until: 0,
            unique: UniqueTime::new(),
            jobs: Deque::new(),
            pending_save: SaveMask::NONE,
            pktlog: PacketLog::new(),
            staged_identity: None,
            next_local_advert: None,
            next_flood_advert: None,
            initial_advert_at: None,
            advert_held: false,
            held_flood: false,
            set_radio_at: None,
            revert_radio_at: None,
            pending_radio: None,
            timesync: MeshTimeSync::new(false),
            flood_filter: FloodFilter::new(),
            dead_pair: DeadPairFilter::new(),
            dead_pair_min: 0,
            req_limit: ReqLimit::new(),
            req_limit_s: 0,
            twins: TwinGuard::new(),
            twins_refused: 0,
            uplink,
            bridge,
            ext,
            ext_host: X::Host::BLANK,
            telemetry: TelemetryLpp::with_max(0),
            last_read_rtc: 0,
            next_read_ms: None,
        }
    }

    /// Sets the non-zero state of a [`blank`](Self::blank) handler (build facts, region
    /// wildcard, rate limits, flood factor), in place. Prefs, ACL and regions are loaded by the
    /// caller.
    pub(crate) fn init(
        &mut self,
        caps: CliCaps,
        fw_version: &'static str,
        build_date: &'static str,
        manufacturer: &'static str,
    ) {
        self.caps = Slot::Full(caps);
        self.fw_version = Some(fw_version);
        self.build_date = Some(build_date);
        self.manufacturer = Some(manufacturer);
        self.regions.init();
        self.discover_limiter = RateLimiter::new(4, 120);
        self.anon_limiter = RateLimiter::new(4, 180);
        self.login_fail_limiter = RateLimiter::new(4, 180);
        self.telemetry = TelemetryLpp::new();
    }

    /// Moves the wall-clock-anchored bookkeeping by a clock step of `delta` seconds
    /// (`RepeaterMesh::timeSyncTick`), or a backward step would underflow the unsigned "seconds
    /// ago" arithmetic. 0 is the unset sentinel and stays; a result at or below 0 becomes 1.
    pub(crate) fn shift_clock_bookkeeping(&mut self, delta: i64) {
        let shift = |t: u32| -> u32 {
            let shifted = i64::from(t) + delta;
            if shifted > 0 {
                u32::try_from(shifted).unwrap_or(u32::MAX)
            } else {
                1
            }
        };
        for n in &mut self.neighbours {
            if n.heard_timestamp != 0 {
                n.heard_timestamp = shift(n.heard_timestamp);
            }
        }
        let mut i = 0;
        while let Some(c) = self.acl.get_by_idx_mut(i) {
            if c.last_activity != 0 {
                c.last_activity = shift(c.last_activity);
            }
            if c.sensor_expiry() != 0 {
                let e = shift(c.sensor_expiry());
                c.set_sensor_expiry(e);
            }
            i += 1;
        }
        if self.last_read_rtc != 0 {
            self.last_read_rtc = shift(self.last_read_rtc);
        }
        // A backward step would otherwise wedge these shut until the wall clock catches up.
        self.discover_limiter.reset();
        self.anon_limiter.reset();
        // The failed-login window moves with the clock: a step must not reopen guessing.
        self.login_fail_limiter.shift(delta);
    }

    /// The CLI caps.
    ///
    /// # Panics
    ///
    /// Before [`init`](Self::init).
    pub(crate) fn caps(&self) -> &CliCaps {
        self.caps.get()
    }

    /// The node does not repeat: `set repeat off`, or eco of the low-battery mode. `get repeat`
    /// shows the setting alone.
    pub(crate) fn repeat_off(&self) -> bool {
        self.prefs.disable_fwd != 0 || self.low_batt.eco_active(&self.prefs)
    }

    /// The firmware version string (empty before [`init`](Self::init)).
    pub(crate) fn fw_version(&self) -> &'static str {
        self.fw_version.unwrap_or_default()
    }

    /// The build date string (empty before [`init`](Self::init)).
    pub(crate) fn build_date(&self) -> &'static str {
        self.build_date.unwrap_or_default()
    }

    /// The manufacturer string (empty before [`init`](Self::init)).
    pub(crate) fn manufacturer(&self) -> &'static str {
        self.manufacturer.unwrap_or_default()
    }

    /// The node's prefs.
    pub fn prefs(&self) -> &NodePrefs {
        &self.prefs
    }

    /// The client access list.
    pub fn acl(&self) -> &ClientAcl {
        &self.acl
    }

    /// The neighbour table (empty entries have `heard_timestamp` 0).
    pub fn neighbours(&self) -> &[Neighbor] {
        &self.neighbours
    }

    /// The default flood scope's transport key (null when there is no default region).
    pub fn default_scope(&self) -> &TransportKey {
        &self.default_scope
    }

    /// Wrong-password attempts beyond the failed-login limit so far.
    pub fn login_rate_limited(&self) -> u32 {
        self.login_rate_limited
    }

    // ---- extension -----------------------------------------------------------------------

    /// Whether the hooks of the extension run: there is one, and the owner did not switch it off.
    pub(crate) fn ext_active(&self) -> bool {
        X::PRESENT && self.ext_host.get().is_some_and(|g| g.active())
    }

    /// The value of a setting in effect: the extension's, else `owner`, the saved one in the
    /// units of the CLI. Every reader of a setting in [`OverlayKey`] asks here, except
    /// [`hidden`](Self::hidden) and the CLI, which go by what the owner saved.
    fn eff(&self, key: OverlayKey, owner: u16) -> u16 {
        if X::PRESENT
            && self.ext_active()
            && let Some(v) = self.ext.overlay().get(key)
        {
            v
        } else {
            owner
        }
    }

    /// [`eff`](Self::eff) for a setting of one byte.
    fn eff_u8(&self, key: OverlayKey, owner: u8) -> u8 {
        if X::PRESENT {
            // The overlay takes only values the CLI would, so they fit.
            u8::try_from(self.eff(key, u16::from(owner))).unwrap_or(owner)
        } else {
            owner
        }
    }

    /// The local advert interval in effect, minutes.
    fn advert_minutes(&self) -> u16 {
        self.eff(
            OverlayKey::AdvertInterval,
            u16::from(self.prefs.advert_interval) * 2,
        )
    }

    /// The flood advert interval in effect, hours.
    fn flood_advert_hours(&self) -> u16 {
        self.eff(
            OverlayKey::FloodAdvertInterval,
            u16::from(self.prefs.flood_advert_interval),
        )
    }

    /// Arms the advert timers again whose interval is no longer the one they were armed with.
    /// The others run on, so an extension that reports a change often does not put the adverts
    /// off for ever.
    pub(crate) fn rearm_changed_adverts(&mut self, now: u32) {
        let Some(g) = self.ext_host.get() else {
            return;
        };
        let (flood, local) = (g.armed_flood_h, g.armed_local_min);
        if self.flood_advert_hours() != flood {
            self.update_flood_advert_timer(now);
        }
        if self.advert_minutes() != local {
            self.update_advert_timer(now);
        }
    }

    /// The wall clock for the extension, and whether a trusted source vouches for it. The
    /// trusted one is capped at that source plus the time since, as for the advert gap.
    pub(crate) fn ext_clock(&mut self, rtc_now: u32, now_ms: u32) -> (u32, bool) {
        self.anchor
            .trusted_peek(rtc_now, now_ms)
            .map_or((rtc_now, false), |t| (t, true))
    }

    // ---- timers --------------------------------------------------------------------------

    /// `updateAdvertTimer`.
    pub(crate) fn update_advert_timer(&mut self, now: u32) {
        let minutes = self.advert_minutes();
        self.next_local_advert =
            (minutes > 0).then(|| now.wrapping_add(u32::from(minutes) * 60 * 1000));
        if let Some(g) = self.ext_host.get_mut() {
            g.armed_local_min = minutes;
        }
    }

    /// `updateFloodAdvertTimer`.
    pub(crate) fn update_flood_advert_timer(&mut self, now: u32) {
        let hours = self.flood_advert_hours();
        self.next_flood_advert =
            (hours > 0).then(|| now.wrapping_add(u32::from(hours) * 60 * 60 * 1000));
        if let Some(g) = self.ext_host.get_mut() {
            g.armed_flood_h = hours;
        }
    }

    /// Re-derives the default flood scope from the map's default region (`onDefaultRegionChanged`).
    pub(crate) fn refresh_default_scope(&mut self) {
        match self.regions.map.default_region().copied() {
            Some(r) => {
                let mut k = [TransportKey::default(); 1];
                if RegionMap::<MAX_REGION_ENTRIES>::transport_keys_for(
                    &mut self.key_store,
                    &r,
                    &mut k,
                ) > 0
                {
                    self.default_scope = k[0];
                }
            }
            None => self.default_scope = TransportKey::default(),
        }
    }

    /// The owner configured no adverts, whatever the extension puts in effect.
    pub(super) fn hidden(&self) -> bool {
        self.prefs.advert_interval == 0 && self.prefs.flood_advert_interval == 0
    }

    // ---- neighbours ----------------------------------------------------------------------

    /// `putNeighbour`: update the known entry, else replace the least recently heard one.
    fn put_neighbour(&mut self, id: &Identity, snr_q4: i8, now_rtc: u32) {
        let mut idx = 0;
        let mut oldest = u32::MAX;
        for (i, n) in self.neighbours.iter().enumerate() {
            if n.pub_key == id.pub_key {
                idx = i;
                break;
            }
            if n.heard_timestamp < oldest {
                idx = i;
                oldest = n.heard_timestamp;
            }
        }
        self.neighbours[idx] = Neighbor {
            pub_key: id.pub_key,
            heard_timestamp: now_rtc,
            snr: snr_q4,
        };
    }

    /// `removeNeighbor`: clears every entry whose key starts with `key`.
    pub(crate) fn remove_neighbor(&mut self, key: &[u8]) {
        let n = key.len().min(PUB_KEY_SIZE);
        for e in &mut self.neighbours {
            if e.pub_key[..n] == key[..n] {
                *e = Neighbor::default();
            }
        }
    }

    // ---- regions and reply scope ---------------------------------------------------------

    /// The region a packet arrived in (`recv_pkt_region`).
    fn recv_region(&mut self, p: &Packet) -> Option<RegionEntry> {
        if is_unscoped_flood(p) {
            let w = self.regions.map.wildcard();
            if w.flags & REGION_DENY_FLOOD != 0 {
                None
            } else {
                Some(*w)
            }
        } else if p.route_type() == ROUTE_TYPE_TRANSPORT_FLOOD {
            self.regions
                .map
                .find_match(&mut self.key_store, p, REGION_DENY_FLOOD)
                .copied()
        } else {
            None
        }
    }

    fn reply_scope(&mut self, p: &Packet) -> ReplyScope {
        self.reply_scope_and_region(p).0
    }

    /// The reply scope of `p`, and the id of its region when it is not the wildcard (else 0).
    fn reply_scope_and_region(&mut self, p: &Packet) -> (ReplyScope, u16) {
        let region = self.recv_region(p).filter(|r| !r.is_wildcard());
        let key = region.and_then(|r| {
            let mut k = [TransportKey::default(); 1];
            (RegionMap::<MAX_REGION_ENTRIES>::transport_keys_for(&mut self.key_store, &r, &mut k)
                > 0)
            .then_some(k[0])
        });
        (
            ReplyScope {
                key,
                unscoped_flood: is_unscoped_flood(p),
            },
            region.map_or(0, |r| r.id),
        )
    }

    /// `sendFloodReply`, with `chooseReplyScope`.
    fn send_flood_reply(
        &self,
        ctx: &mut MeshCtx<'_>,
        h: PacketHandle,
        delay: u32,
        hash_size: u8,
        scope: &ReplyScope,
    ) {
        let key = match choose_reply_scope(
            scope.key.is_some(),
            scope.unscoped_flood,
            !self.default_scope.is_null(),
        ) {
            ScopeChoice::Request => scope.key.unwrap_or_default(),
            ScopeChoice::Default => self.default_scope,
            ScopeChoice::None => TransportKey::default(),
        };
        send_flood_scoped(ctx, &key, h, delay, hash_size);
    }

    /// Sends `h` along the stored path, else as a scoped flood.
    fn send_to_client(
        &self,
        ctx: &mut MeshCtx<'_>,
        h: PacketHandle,
        out: Option<([u8; MAX_PATH_SIZE], u8)>,
        delay: u32,
        hash_size: u8,
        scope: &ReplyScope,
    ) {
        match out {
            Some((path, len)) => ctx.send_direct(h, &path, len, delay),
            None => self.send_flood_reply(ctx, h, delay, hash_size, scope),
        }
    }

    // ---- adverts and discovery -------------------------------------------------------------

    fn advert_data(&self, out: &mut [u8; MAX_ADVERT_DATA_SIZE]) -> usize {
        let b = AdvertDataBuilder::new(ADV_TYPE_REPEATER).name(cstr_bytes(&self.prefs.node_name));
        let b = if self.prefs.advert_loc_policy == crate::prefs::ADVERT_LOC_NONE {
            b
        } else if self.prefs.advert_loc_policy == 1 {
            // ADVERT_LOC_SHARE: the live GPS position (0, 0 until a fix, as ZephCore).
            b.lat_lon_degrees(self.live_lat, self.live_lon)
        } else {
            b.lat_lon_degrees(self.prefs.node_lat, self.prefs.node_lon)
        };
        b.encode_to(out)
    }

    /// `sendSelfAdvertisement(delay, flood)`. False when no advert was queued (the packet pool
    /// was empty).
    pub(crate) fn send_self_advert(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        delay_ms: u32,
        flood: bool,
    ) -> bool {
        let mut app = [0u8; MAX_ADVERT_DATA_SIZE];
        let n = self.advert_data(&mut app);
        let Some(h) = ctx.create_advert(&app[..n]) else {
            return false;
        };
        if flood {
            let scope = self.default_scope;
            send_flood_scoped(
                ctx,
                &scope,
                h,
                delay_ms,
                self.prefs.path_hash_mode.wrapping_add(1),
            );
        } else {
            ctx.send_zero_hop(h, None, delay_ms);
        }
        true
    }

    /// The automatic adverts: the first after boot (`initial`, zero-hop after `initial_delay_ms`)
    /// and the loop's periodic ones (flood first, else local), re-arming both timers after a
    /// flood and the local one after a local advert. While `held` (the clock's GPS time is not
    /// vouched for) none is sent and the timers run on: one advert is kept, a flood over a
    /// zero-hop, and sent at the first call that is no longer held.
    pub(crate) fn run_advert_timers(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        initial: Option<u32>,
        held: bool,
    ) {
        let now = ctx.millis();
        // The held advert stays held until one is queued: an empty packet pool tries again at
        // the next call rather than waiting out a whole advert interval.
        if !held && self.advert_held && self.send_self_advert(ctx, 0, self.held_flood) {
            self.advert_held = false;
            self.held_flood = false;
        }
        let send = |h: &mut Self, ctx: &mut MeshCtx<'_>, delay_ms, flood| {
            if held {
                h.advert_held = true;
                h.held_flood |= flood;
            } else {
                h.send_self_advert(ctx, delay_ms, flood);
            }
        };
        if let Some(delay_ms) = initial {
            send(self, ctx, delay_ms, false);
        }
        if self.next_flood_advert.is_some_and(|t| is_due(now, t)) {
            send(self, ctx, 0, true);
            self.update_flood_advert_timer(now);
            self.update_advert_timer(now);
        } else if self.next_local_advert.is_some_and(|t| is_due(now, t)) {
            send(self, ctx, 0, false);
            self.update_advert_timer(now);
        }
    }

    /// `sendNodeDiscoverReq`.
    pub(crate) fn send_node_discover_req(&mut self, ctx: &mut MeshCtx<'_>) {
        let mut data = [0u8; 10];
        data[0] = CTL_TYPE_NODE_DISCOVER_REQ;
        data[1] = 1 << ADV_TYPE_REPEATER;
        ctx.rng().fill_bytes(&mut data[2..6]);
        self.pending_discover_tag = read_u32(&data[2..6]);
        self.pending_discover_until = ctx.millis().wrapping_add(60_000);
        if let Some(h) = ctx.create_control_data(&data) {
            ctx.send_zero_hop(h, None, 0);
        }
    }

    // ---- login and requests ------------------------------------------------------------------

    pub(super) fn handle_login(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        sender: &Identity,
        secret: &[u8; 32],
        data: &[u8],
        reply: &mut [u8; MAX_PACKET_PAYLOAD],
    ) -> usize {
        if data.len() < 5 {
            return 0; // a login is a timestamp and a password (or its NUL)
        }
        let (sender_ts, text, is_flood) = (read_u32(data), &data[4..], p.is_route_flood());
        let now_rtc = ctx.rtc().now();
        let known = text.first() == Some(&0) && self.acl.get_client(&sender.pub_key).is_some();
        if !known {
            // While the failed-login limit is spent no password is compared, the right one
            // included: otherwise guessing is limited by airtime only. ACL clients (a blank
            // re-login) and the console still get in.
            // The sender's key already being an admin entry is authenticated (the request
            // decrypted with its ECDH secret), so the limit does not lock admins out; guests and
            // members are held to it.
            let admin_entry = self
                .acl
                .get_client(&sender.pub_key)
                .is_some_and(|c| c.is_admin());
            if self.login_fail_limiter.blocked(now_rtc) && !admin_entry {
                self.login_rate_limited = self.login_rate_limited.saturating_add(1);
                return 0;
            }
            // Zero-padded, full-width constant-time compare (strnlen caps at 15): admin, then
            // the read-only password (MeshCore 1.19; empty = off), then guest. An empty admin
            // password disables admin login (it would match an empty request); an empty guest
            // password matches an empty request, as upstream.
            let matched = match_server_password(
                c_str(text),
                &self.prefs.password,
                &self.prefs.ro_password,
                &self.prefs.guest_password,
                false,
            );
            let perms = match matched {
                PwMatch::Admin => PERM_ACL_ADMIN,
                PwMatch::ReadOnly => PERM_ACL_READ_ONLY,
                PwMatch::Guest => PERM_ACL_GUEST,
                PwMatch::None => {
                    // A wrong password counts against the limit; once it is spent, `blocked`
                    // above refuses every password until the window ends.
                    if !self.login_fail_limiter.allow(now_rtc) {
                        self.login_rate_limited = self.login_rate_limited.saturating_add(1);
                    }
                    return 0;
                }
            };
            // The guest and read-only passwords are shared: such a login is RAM-only, never
            // saved, and never changes a saved entry's role (MeshCore 1.19 `shared_login`).
            let shared = perms != PERM_ACL_ADMIN;

            // The replay check comes before the entry is added, so a refused login evicts
            // nobody. An admin login (the admin password, or an entry that is already admin)
            // must also beat the trusted clock floor; members and guests are held to their own
            // last timestamp only, so a skewed clock does not lock them out.
            let existing = self
                .acl
                .get_client(&sender.pub_key)
                .map(|c| (c.last_timestamp, c.is_admin()));
            // A key with no entry is held to the marks it left when it was evicted, so a
            // recorded login cannot re-create an evicted shared entry from 0.
            let last =
                existing.map_or_else(|| self.acl.forgotten_timestamp(&sender.pub_key), |e| e.0);
            let newest = if perms == PERM_ACL_ADMIN || existing.is_some_and(|e| e.1) {
                admin_last(last, self.anchor.floor(now_rtc, ctx.millis()))
            } else {
                last
            };
            if sender_ts <= newest {
                return 0; // possible replay
            }
            // A shared login only evicts an unsaved entry, and is refused when there is none;
            // an admin login evicts unsaved entries first, never an admin.
            let entry = if shared {
                self.acl.put_shared_client(sender, perms)
            } else {
                self.acl.put_client(sender, 0)
            };
            let Some(client) = entry else {
                return 0;
            };
            let prev_perms = client.permissions;
            let secret_changed = client.shared_secret != *secret;
            client.advance_timestamp(sender_ts);
            // A password login clears a forged request mark.
            client.last_req_timestamp = sender_ts;
            self.ts_flush.note(ctx.millis());
            if !shared {
                // The admin password makes the entry a saved admin.
                client.permissions &= !PERM_ACL_ROLE_MASK;
                client.permissions |= PERM_ACL_ADMIN;
                client.shared_login = false;
            } else if !client.is_saved() {
                // A shared password sets the role of an unsaved entry only: a saved one (an
                // admin, or a `setperm` role) keeps its role and stays saved.
                client.permissions &= !PERM_ACL_ROLE_MASK;
                client.permissions |= perms;
                client.shared_login = true;
            }
            client.shared_secret = *secret;
            if client.is_admin() && (client.permissions != prev_perms || secret_changed) {
                // Flush admin sessions now: the entry carries the session's secret.
                self.pending_save |= SaveMask::ACL;
            }
        } else {
            // A blank re-login of a known client proves no password, so it never moves
            // `last_timestamp` (the mark of login and CLI) and never lowers the request mark
            // (only a password login clears a forged one); a fresh one raises the request mark
            // to its own timestamp. One at or below the marks is a replay and gets no reply (so
            // no path return echoing its outer path). An admin's must also beat the clock floor.
            let floor = self.anchor.floor(now_rtc, ctx.millis());
            let Some(client) = self.acl.get_client_mut(&sender.pub_key) else {
                return 0;
            };
            // Blank re-logins keep their own mark too, so a recorded one cannot be replayed;
            // the request mark is never lowered by one.
            let newest = if client.is_admin() {
                admin_last(client.last_timestamp, floor)
            } else {
                client.last_timestamp
            }
            .max(client.last_blank_timestamp);
            if sender_ts <= newest {
                return 0; // possible replay
            }
            client.last_blank_timestamp = sender_ts;
            client.last_req_timestamp = client.last_req_timestamp.max(sender_ts);
            self.ts_flush.note(ctx.millis());
        }
        let Some(client) = self.acl.get_client_mut(&sender.pub_key) else {
            return 0;
        };
        // Every accepted login, a blank re-login included, marks the client active (MeshCore
        // 1.19), so an active client is not the first evicted.
        client.last_activity = now_rtc;
        if is_flood {
            client.out_path_len = OUT_PATH_UNKNOWN;
        }
        let now = self.unique.next(&*ctx.rtc());
        reply[..4].copy_from_slice(&now.to_le_bytes());
        reply[4] = 0; // RESP_SERVER_LOGIN_OK
        reply[5] = 0;
        reply[6] = u8::from(client.is_admin());
        reply[7] = client.permissions;
        ctx.rng().fill_bytes(&mut reply[8..12]);
        reply[12] = FIRMWARE_VER_LEVEL;
        13
    }

    /// The reply header shared by the three anonymous requests: the reply path, the echoed
    /// timestamp and the clock. Returns the path, or `None` (no reply at all) if the request is
    /// too short or its path length is badly encoded or runs past the received bytes.
    fn anon_header(
        ctx: &mut MeshCtx<'_>,
        sender_ts: u32,
        args: &[u8],
        reply: &mut [u8; MAX_PACKET_PAYLOAD],
    ) -> Option<([u8; MAX_PATH_SIZE], u8)> {
        let (&len, rest) = args.split_first()?;
        let mut path = [0u8; MAX_PATH_SIZE];
        // `copy_path` also returns 0 for a length byte of 0, which is a valid empty path.
        if len != 0 && copy_path(&mut path, rest, len) == 0 {
            return None;
        }
        reply[..4].copy_from_slice(&sender_ts.to_le_bytes());
        reply[4..8].copy_from_slice(&ctx.rtc().now().to_le_bytes());
        Some((path, len))
    }

    fn handle_anon(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        secret: &[u8; 32],
        sender: &Identity,
        data: &[u8],
    ) {
        if data.len() < 5 {
            return;
        }
        let ts = read_u32(data);
        let kind = data[4];
        let mut reply = [0u8; MAX_PACKET_PAYLOAD];
        let mut reply_path = [0u8; MAX_PATH_SIZE];
        let mut reply_path_len = OUT_PATH_UNKNOWN;
        let direct = p.is_route_direct();
        let len = if kind == 0 || kind >= b' ' {
            // A password is text, then zero padding; anything else is dropped before it can
            // move a client's timestamp.
            if is_text_then_padding(&data[4..], false) {
                self.handle_login(ctx, p, sender, secret, data, &mut reply)
            } else {
                0
            }
        } else if direct
            && matches!(
                kind,
                ANON_REQ_TYPE_REGIONS | ANON_REQ_TYPE_OWNER | ANON_REQ_TYPE_BASIC
            )
        {
            if !self.anon_limiter.allow(ctx.rtc().now()) {
                0
            } else if let Some((path, pl)) = Self::anon_header(ctx, ts, &data[5..], &mut reply) {
                reply_path = path;
                reply_path_len = pl;
                match kind {
                    ANON_REQ_TYPE_REGIONS => {
                        // Only a direct request gets here, answered in a datagram.
                        let room = MAX_DATAGRAM_DATA - 8;
                        8 + self.regions.map.export_names_to(
                            &mut reply[8..8 + room],
                            REGION_DENY_FLOOD,
                            false,
                        )
                    }
                    ANON_REQ_TYPE_OWNER => {
                        let mut n = 8;
                        for part in [
                            cstr_bytes(&self.prefs.node_name),
                            b"\n",
                            cstr_bytes(&self.prefs.owner_info),
                        ] {
                            reply[n..n + part.len()].copy_from_slice(part);
                            n += part.len();
                        }
                        n
                    }
                    _ => {
                        // The features byte: the bridge type, and 0x80 while forwarding is off.
                        reply[8] = B::FEATURE_BITS | if self.repeat_off() { 0x80 } else { 0 };
                        9
                    }
                }
            } else {
                0
            }
        } else {
            0
        };
        if len == 0 {
            reply.zeroize();
            return;
        }

        let scope = self.reply_scope(p);
        let hash_size = p.path_hash_size();
        let out_path = self.acl.get_client(&sender.pub_key).and_then(|c| {
            (c.out_path_len != OUT_PATH_UNKNOWN).then_some((c.out_path, c.out_path_len))
        });
        match choose_reply_route(
            p.is_route_flood(),
            reply_path_len != OUT_PATH_UNKNOWN,
            out_path.is_some(),
        ) {
            ReplyRoute::PathReturn => {
                // Tell the sender the path to here, answering in the same packet.
                if let Some(h) = ctx.create_path_return(
                    &sender.pub_key,
                    secret,
                    &p.path,
                    p.path_len,
                    PAYLOAD_TYPE_RESPONSE,
                    &reply[..len],
                    Envelope::V1,
                ) {
                    self.send_flood_reply(ctx, h, SERVER_RESPONSE_DELAY_MS, hash_size, &scope);
                }
            }
            route => {
                let path = match route {
                    ReplyRoute::DirectSupplied => Some((reply_path, reply_path_len)),
                    ReplyRoute::DirectOutPath => out_path,
                    _ => None,
                };
                if let Some(h) = ctx.create_datagram(
                    PAYLOAD_TYPE_RESPONSE,
                    sender,
                    secret,
                    &reply[..len],
                    Envelope::V1,
                ) {
                    self.send_to_client(ctx, h, path, SERVER_RESPONSE_DELAY_MS, hash_size, &scope);
                }
            }
        }
        reply.zeroize();
    }

    /// The telemetry mask of a telemetry job (MeshCore 1.19 `handleRequest` with
    /// `querySensors(perm_mask)`; see [`telemetry::telemetry_mask`]), or `None` for another job
    /// or an unknown client. The role then builds the reading into
    /// [`telemetry`](Self::telemetry) before it runs the job.
    pub(crate) fn telemetry_mask(&self, job: &Job) -> Option<u8> {
        if job.kind != JobKind::Req || job.data.first() != Some(&REQ_TYPE_GET_TELEMETRY_DATA) {
            return None;
        }
        let c = self.acl.get_client(&job.client.pub_key)?;
        Some(telemetry::telemetry_mask(c, &job.data))
    }

    /// Runs a REQ job's checks and builds the reply body into `reply[4..]`; returns the reply
    /// length (0 = nothing to send). `entropy` is two random bytes for an unsubscribe reply.
    pub(crate) fn handle_req_job(
        &mut self,
        job: &Job,
        rtc_now: u32,
        stats: &StatsInput,
        entropy: [u8; 2],
        reply: &mut [u8; MAX_PACKET_PAYLOAD],
    ) -> usize {
        let Some(client) = self.acl.get_client(&job.client.pub_key) else {
            return 0;
        };
        // The replay window was checked and advanced when the request arrived.
        let perms = if client.is_admin() {
            0xFF
        } else {
            client.permissions
        };
        if !Self::req_answerable(perms, &job.data) {
            return 0; // the role changed while the job waited
        }
        self.handle_request(perms, job, rtc_now, stats, entropy, reply)
    }

    /// Whether [`handle_request`](Self::handle_request) answers `payload` (the request after the
    /// timestamp) from a client with `perms` (`0xFF` for an admin). Only such a request moves the
    /// client's request mark, as ZephCore, which advances it only for a request it answers.
    fn req_answerable(perms: u8, payload: &[u8]) -> bool {
        let role = perms & PERM_ACL_ROLE_MASK;
        match payload.first() {
            Some(
                &(REQ_TYPE_GET_STATUS | REQ_TYPE_GET_TELEMETRY_DATA | REQ_TYPE_GET_OWNER_INFO),
            ) => true,
            Some(&REQ_TYPE_GET_ACCESS_LIST) => {
                role == PERM_ACL_ADMIN
                    && payload.get(1).is_none_or(|&b| b == 0)
                    && payload.get(2).is_none_or(|&b| b == 0)
            }
            Some(&REQ_TYPE_GET_NEIGHBOURS) => payload.get(1) == Some(&0) && payload.len() >= 7,
            // MeshCore 1.19: read-only and above; a subscribe has at least its 8-byte header.
            Some(&REQ_TYPE_SUBSCRIBE) => role >= PERM_ACL_READ_ONLY && payload.len() > 8,
            Some(&REQ_TYPE_UNSUBSCRIBE) => role >= PERM_ACL_READ_ONLY,
            _ => false,
        }
    }

    /// `handleRequest`; `job.data` is the request after the timestamp, from a client with
    /// `perms` (`0xFF` for an admin).
    fn handle_request(
        &mut self,
        perms: u8,
        job: &Job,
        rtc_now: u32,
        st: &StatsInput,
        entropy: [u8; 2],
        reply: &mut [u8; MAX_PACKET_PAYLOAD],
    ) -> usize {
        let (ts, payload) = (job.ts, &job.data[..]);
        let admin = perms & PERM_ACL_ROLE_MASK == PERM_ACL_ADMIN;
        reply[..4].copy_from_slice(&ts.to_le_bytes());
        let Some(&kind) = payload.first() else {
            return 0;
        };
        match kind {
            REQ_TYPE_GET_STATUS => {
                let b = &mut reply[4..4 + STATS_LEN];
                b[0..2].copy_from_slice(&st.battery_mv.to_le_bytes());
                b[2..4].copy_from_slice(&st.queue_len.to_le_bytes());
                b[4..6].copy_from_slice(&st.noise_floor.to_le_bytes());
                b[6..8].copy_from_slice(&st.last_rssi.to_le_bytes());
                b[8..12].copy_from_slice(&st.recv.to_le_bytes());
                b[12..16].copy_from_slice(&st.sent.to_le_bytes());
                b[16..20].copy_from_slice(&st.air_secs.to_le_bytes());
                b[20..24].copy_from_slice(&st.uptime_secs.to_le_bytes());
                b[24..28].copy_from_slice(&st.sent_flood.to_le_bytes());
                b[28..32].copy_from_slice(&st.sent_direct.to_le_bytes());
                b[32..36].copy_from_slice(&st.recv_flood.to_le_bytes());
                b[36..40].copy_from_slice(&st.recv_direct.to_le_bytes());
                b[40..42].copy_from_slice(&st.err_flags.to_le_bytes());
                b[42..44].copy_from_slice(&st.last_snr_q4.to_le_bytes());
                let dd = st.direct_dups.min(0xFFFF) as u16;
                let fd = st.flood_dups.min(0xFFFF) as u16;
                b[44..46].copy_from_slice(&dd.to_le_bytes());
                b[46..48].copy_from_slice(&fd.to_le_bytes());
                b[48..52].copy_from_slice(&st.rx_air_secs.to_le_bytes());
                b[52..56].copy_from_slice(&st.recv_errors.to_le_bytes());
                4 + STATS_LEN
            }
            REQ_TYPE_GET_TELEMETRY_DATA => {
                // The role built it into `telemetry` with this request's mask
                // ([`telemetry_mask`](Self::telemetry_mask)).
                let b = self.telemetry.as_bytes();
                reply[4..4 + b.len()].copy_from_slice(b);
                4 + b.len()
            }
            REQ_TYPE_GET_ACCESS_LIST if admin => {
                // Missing bytes are zero, as a v1 request's padding.
                if payload.get(1).is_some_and(|&b| b != 0)
                    || payload.get(2).is_some_and(|&b| b != 0)
                {
                    return 0;
                }
                let mut ofs = 4;
                for c in self.acl.iter() {
                    if ofs + 7 > job.reply_max {
                        break;
                    }
                    if c.permissions == 0 {
                        continue;
                    }
                    reply[ofs..ofs + 6].copy_from_slice(&c.id.pub_key[..6]);
                    ofs += 6;
                    reply[ofs] = c.permissions;
                    ofs += 1;
                }
                ofs
            }
            REQ_TYPE_GET_NEIGHBOURS => {
                self.neighbours_reply(payload, rtc_now, job.reply_max, reply)
            }
            REQ_TYPE_GET_OWNER_INFO => {
                owner_info_reply(self.fw_version(), &self.prefs, job.reply_max, reply)
            }
            REQ_TYPE_SUBSCRIBE => self.subscribe(job, rtc_now, &payload[1..], reply),
            REQ_TYPE_UNSUBSCRIBE => {
                if let Some(c) = self.acl.get_client_mut(&job.client.pub_key) {
                    c.extra.sensor = SensorExtra::default();
                    c.set_sensor_expiry(0);
                }
                reply[4..12].fill(0); // success
                // Entropy for a more unique packet hash.
                reply[12..14].copy_from_slice(&entropy);
                14
            }
            _ => 0,
        }
    }

    /// `REQ_TYPE_SUBSCRIBE` (MeshCore 1.19): see [`telemetry::subscribe`]. The scope is the
    /// request's region, else the default region; the timeout is capped at
    /// [`TELEM_SUBSCRIBE_MAX_SECS`].
    fn subscribe(
        &mut self,
        job: &Job,
        rtc_now: u32,
        payload: &[u8],
        reply: &mut [u8; MAX_PACKET_PAYLOAD],
    ) -> usize {
        let region = if job.region_id != 0 {
            self.regions.map.find_by_id(job.region_id).copied()
        } else {
            self.regions.map.default_region().copied()
        };
        telemetry::subscribe(
            &mut self.acl,
            &job.client,
            region,
            rtc_now,
            payload,
            TELEM_SUBSCRIBE_MAX_SECS,
            reply,
        )
    }

    /// Whether a client holds a subscription that has not expired at `curr` (the reading and
    /// its pushes run only then).
    pub(crate) fn has_subscribers(&self, curr: u32) -> bool {
        telemetry::has_subscribers(&self.acl, curr)
    }

    /// The pushes of `loop` (MeshCore 1.19) for the last reading: see
    /// [`telemetry::push_subscriptions`].
    pub(crate) fn push_subscriptions(&mut self, ctx: &mut MeshCtx<'_>, curr: u32) {
        let subs = telemetry::Subscribers {
            acl: &mut self.acl,
            regions: &self.regions.map,
            key_store: &mut self.key_store,
            unique: &mut self.unique,
        };
        telemetry::push_subscriptions(
            ctx,
            subs,
            self.telemetry.as_bytes(),
            self.prefs.path_hash_mode.wrapping_add(1),
            curr,
        );
    }

    fn neighbours_reply(
        &self,
        payload: &[u8],
        rtc_now: u32,
        reply_max: usize,
        reply: &mut [u8; MAX_PACKET_PAYLOAD],
    ) -> usize {
        if payload.get(1) != Some(&0) || payload.len() < 7 {
            return 0;
        }
        let count = usize::from(payload[2]);
        let offset = usize::from(u16::from_le_bytes([payload[3], payload[4]]));
        let order_by = payload[5];
        let prefix = usize::from(payload[6]).min(PUB_KEY_SIZE);

        let mut sorted: Vec<usize, MAX_NEIGHBOURS> = Vec::new();
        for (i, n) in self.neighbours.iter().enumerate() {
            if n.heard_timestamp > 0 {
                let _ = sorted.push(i);
            }
        }
        let nb = &self.neighbours;
        let less = |a: usize, b: usize| -> bool {
            let (a, b) = (&nb[a], &nb[b]);
            match order_by {
                0 => a.heard_timestamp > b.heard_timestamp,
                1 => a.heard_timestamp < b.heard_timestamp,
                2 => a.snr > b.snr,
                3 => a.snr < b.snr,
                _ => false,
            }
        };
        // `simple_sort`: not stable, so the same algorithm is kept for the same order.
        let total = sorted.len();
        for i in 0..total.saturating_sub(1) {
            for j in i + 1..total {
                if less(sorted[j], sorted[i]) {
                    sorted.swap(i, j);
                }
            }
        }

        let mut results = [0u8; 130];
        // Whole entries only, after the 8 bytes of timestamp and counts; the client pages on
        // from the count sent.
        let results_max = results.len().min(reply_max.saturating_sub(8));
        let mut results_len = 0;
        let mut results_count = 0u16;
        let mut index = 0;
        while index < count && index + offset < total {
            let entry = prefix + 5;
            if results_len + entry > results_max {
                break;
            }
            let n = &nb[sorted[index + offset]];
            results[results_len..results_len + prefix].copy_from_slice(&n.pub_key[..prefix]);
            results_len += prefix;
            let ago = rtc_now.wrapping_sub(n.heard_timestamp);
            results[results_len..results_len + 4].copy_from_slice(&ago.to_le_bytes());
            results_len += 4;
            results[results_len] = n.snr as u8;
            results_len += 1;
            results_count += 1;
            index += 1;
        }
        reply[4..6].copy_from_slice(&(total as i16).to_le_bytes());
        reply[6..8].copy_from_slice(&results_count.to_le_bytes());
        reply[8..8 + results_len].copy_from_slice(&results[..results_len]);
        8 + results_len
    }

    /// Sends the reply of a REQ job.
    pub(crate) fn send_req_reply(&mut self, ctx: &mut MeshCtx<'_>, job: &Job, body: &[u8]) {
        let Some(c) = self.acl.get_client(&job.client.pub_key) else {
            return;
        };
        let secret = Secret(c.shared_secret);
        let out = (c.out_path_len != OUT_PATH_UNKNOWN).then_some((c.out_path, c.out_path_len));
        if job.is_flood {
            // Let the sender know the path to here and answer in the same packet.
            if let Some(h) = ctx.create_path_return(
                &job.client.pub_key,
                &secret.0,
                &job.path,
                job.path_len,
                PAYLOAD_TYPE_RESPONSE,
                body,
                Envelope::V1,
            ) {
                self.send_flood_reply(ctx, h, SERVER_RESPONSE_DELAY_MS, job.hash_size, &job.scope);
            }
        } else if let Some(h) = ctx.create_datagram(
            PAYLOAD_TYPE_RESPONSE,
            &job.client,
            &secret.0,
            body,
            Envelope::V1,
        ) {
            self.send_to_client(
                ctx,
                h,
                out,
                SERVER_RESPONSE_DELAY_MS,
                job.hash_size,
                &job.scope,
            );
        }
    }

    /// Sends the reply text of a CLI job (`TXT_TYPE_CLI_DATA`), after [`reply_delay_ms`]. It is queued
    /// after its ACK, by the same route and so at the same priority, and is due no earlier.
    pub(crate) fn send_cli_reply(&mut self, ctx: &mut MeshCtx<'_>, job: &Job, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(c) = self.acl.get_client(&job.client.pub_key) else {
            return;
        };
        let secret = Secret(c.shared_secret);
        let direct = c.out_path_len != OUT_PATH_UNKNOWN && !job.flood_ack;
        let out = direct.then_some((c.out_path, c.out_path_len));
        let mut ts = self.unique.next(&*ctx.rtc());
        if ts == job.ts {
            ts = ts.wrapping_add(1); // the CLI view needs two different timestamps
        }
        let mut temp = [0u8; 5 + 160];
        temp[..4].copy_from_slice(&ts.to_le_bytes());
        temp[4] = TXT_TYPE_CLI_DATA << 2;
        let n = text.len().min(160);
        temp[5..5 + n].copy_from_slice(&text.as_bytes()[..n]);
        // Remembered node-wide and as one of the client's reply marks. A reply that reads as a
        // state-changing command (`password now: ...`) has its mark written at once, so a power
        // loss before the lazy flush cannot forget it.
        // A running `region load` takes every line, so any reply sent back would become region
        // data: then every reply counts as a command.
        let loading = self.regions.load.is_active();
        let client = self.acl.get_client_mut(&job.client.pub_key);
        if note_reply(&mut self.reply_echo, client, ts, &temp[..5 + n], loading) {
            self.pending_save |= SaveMask::ACL;
        }
        self.ts_flush.note(ctx.millis());
        if let Some(h) = ctx.create_datagram(
            PAYLOAD_TYPE_TXT_MSG,
            &job.client,
            &secret.0,
            &temp[..5 + n],
            Envelope::V1,
        ) {
            let delay = reply_delay_ms(job.is_flood, out.is_none());
            self.send_to_client(ctx, h, out, delay, job.hash_size, &job.scope);
        }
        temp.zeroize();
    }

    /// A REQ or CLI text from a known client; queues it for the role.
    fn on_peer_data(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        ty: u8,
        sender: u16,
        _secret: &[u8; 32],
        data: &[u8],
    ) {
        let Some(client) = self.acl.get_by_idx(usize::from(sender)) else {
            return;
        };
        let id = client.id;
        let admin = client.is_admin();
        let perms = if admin { 0xFF } else { client.permissions };
        let now_rtc = ctx.rtc().now();
        // Admin messages must also beat the clock floor; a client of another role is held to its
        // own last timestamp only. Requests keep their own mark, so a request (perhaps forged,
        // by guessing the 16-bit MAC) cannot lock the admin out of login and CLI.
        let floor = if admin {
            self.anchor.floor(now_rtc, ctx.millis())
        } else {
            0
        };
        let last_ts = admin_last(client.last_timestamp, floor);
        let last_req = admin_last(client.last_req_timestamp, floor);
        let raw_last = client.last_timestamp;
        // One of our own CLI replies sent back: as a command with the hash bytes swapped, or
        // relabelled as a request.
        let own_reply = is_own_reply(&self.reply_echo, client, data);
        let out = (client.out_path_len != OUT_PATH_UNKNOWN)
            .then_some((client.out_path, client.out_path_len));
        if data.len() < 5 || self.jobs.is_full() {
            return; // full queue: the sender retries with the same timestamp
        }
        let ts = read_u32(data);
        let (scope, region_id) = self.reply_scope_and_region(p);
        let mut job = Job {
            kind: JobKind::Req,
            client: id,
            ts,
            is_flood: p.is_route_flood(),
            hash_size: p.path_hash_size(),
            path: [0; MAX_PATH_SIZE],
            path_len: p.path_len,
            flood_ack: false,
            reply_max: max_reply_len(p),
            scope,
            region_id,
            data: Vec::new(),
        };
        let pl = p.path_byte_len().min(MAX_PATH_SIZE);
        job.path[..pl].copy_from_slice(&p.path[..pl]);

        if ty == PAYLOAD_TYPE_REQ {
            // Replay check and mark update happen here, in arrival order. Only a request the
            // repeater answers moves the request mark, as ZephCore.
            // One of our own CLI replies relabelled as a request is refused too.
            if ts <= last_req || !Self::req_answerable(perms, &data[4..]) || own_reply {
                return;
            }
            if let Some(c) = self.acl.get_by_idx_mut(usize::from(sender)) {
                c.last_req_timestamp = ts;
                c.last_activity = now_rtc;
                self.ts_flush.note(ctx.millis());
            }
            let _ = job.data.extend_from_slice(&data[4..]);
            let _ = self.jobs.push_back(job);
        } else if ty == PAYLOAD_TYPE_TXT_MSG && data.len() > 5 && admin {
            let flags = data[4] >> 2;
            if !matches!(
                flags,
                TXT_TYPE_PLAIN | TXT_TYPE_CLI_DATA | TXT_TYPE_CLI_COMMAND
            ) {
                return;
            }
            // A command is valid UTF-8 text, then zero padding (MeshCore 1.19; the byte after
            // the NUL may be the attempt number, and a plain text may carry ZephCore's padding
            // hint); anything else is dropped before it can move the mark, and raises
            // ERR_EVENT_DIAG1 for the next status reply.
            if !is_valid_utf8_text_and_padding(&data[5..], flags == TXT_TYPE_PLAIN) {
                ctx.add_err_flags(ERR_EVENT_DIAG1);
                return;
            }
            if own_reply {
                return;
            }
            if ts < last_ts {
                return; // possible replay
            }
            let is_retry = ts == raw_last;
            if let Some(c) = self.acl.get_by_idx_mut(usize::from(sender)) {
                c.advance_timestamp(ts);
                c.last_activity = now_rtc;
                self.ts_flush.note(ctx.millis());
            }
            let text = c_str(&data[5..]);
            if flags == TXT_TYPE_PLAIN {
                // A legacy CLI sender wants an ACK proving we got the message.
                let mut hash = [0u8; 4];
                sha256_into(&mut hash, &[&data[..5 + text.len()], &id.pub_key]);
                if let Some(h) = ctx.create_ack(u32::from_le_bytes(hash)) {
                    self.send_to_client(ctx, h, out, TXT_ACK_DELAY_MS, job.hash_size, &job.scope);
                    job.flood_ack = out.is_none();
                }
            }
            if !is_retry {
                job.kind = JobKind::Cli;
                let _ = job.data.extend_from_slice(text);
                let _ = self.jobs.push_back(job);
            }
        }
    }
}

/// Whether `line` is `get twin.guard` or `set twin.guard ...`.
pub(crate) fn is_twin_cmd(line: &[u8]) -> bool {
    line.starts_with(b"get twin.guard") || line.starts_with(b"set twin.guard ")
}

impl<A: UplinkHook, B: BridgeHook, X: RepeaterExt> RepeaterMesh<A, B, X> {
    /// `get twin.guard` and `set twin.guard on|off|default` (ZephCore 1.19.1), for a line that
    /// [`is_twin_cmd`] accepted. Answered with the `filter` commands, so the other roles' images
    /// do not carry them. A change is saved with the prefs and applies at once (the switch is
    /// read per packet). The default is on.
    pub(crate) fn twin_cli(&mut self, line: &[u8]) -> (SaveMask, &str) {
        use core::fmt::Write as _;
        let mut save = SaveMask::NONE;
        let out = self.dead_pair.reply_buf();
        match line.strip_prefix(b"set twin.guard ") {
            None => {
                let on = if self.prefs.twin_guard != 0 {
                    "on"
                } else {
                    "off"
                };
                let _ = write!(out, "> {on}, {} refused", self.twins_refused);
            }
            Some(arg) => {
                let on = cli_on_off(arg, 1);
                if on >= 0 {
                    self.prefs.twin_guard = on as u8;
                    save |= SaveMask::PREFS;
                    let _ = out.push_str("OK");
                } else {
                    let _ = out.push_str("Error: must be on, off or default");
                }
            }
        }
        (save, out.as_str())
    }
}

/// Whether this node's hash is anywhere in the packet's path.
fn path_has_self(me: &Identity, p: &Packet) -> bool {
    let hs = usize::from(p.path_hash_size());
    p.path[..p.path_byte_len().min(MAX_PATH_SIZE)]
        .chunks_exact(hs)
        .any(|h| me.is_hash_match(h))
}

impl<A: UplinkHook, B: BridgeHook, X: RepeaterExt> MeshHandler for RepeaterMesh<A, B, X> {
    fn allow_packet_forward(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> bool {
        if self.repeat_off() {
            return false;
        }
        let flood = p.is_route_flood();
        if flood
            && hop_limit_exceeded(
                p,
                self.eff_u8(OverlayKey::FloodMax, self.prefs.flood_max),
                self.eff_u8(OverlayKey::FloodMaxUnscoped, self.prefs.flood_max_unscoped),
                self.eff_u8(OverlayKey::FloodMaxAdvert, self.prefs.flood_max_advert),
            )
        {
            self.flood_filter.note_hops();
            return false;
        }
        if flood && self.recv_region(p).is_none() {
            return false; // unknown transport code, or wildcard not allowed for a flood
        }
        let loop_detect = self.eff_u8(OverlayKey::LoopDetect, self.prefs.loop_detect);
        if flood && loop_detect != 0 {
            let max = match loop_detect {
                LOOP_DETECT_MINIMAL => &MAX_LOOP_MINIMAL,
                LOOP_DETECT_MODERATE => &MAX_LOOP_MODERATE,
                _ => &MAX_LOOP_STRICT,
            };
            let hs = usize::from(p.path_hash_size());
            if let Some(&limit) = max.get(hs) {
                let me = ctx.self_id().identity();
                let n = p.path[..p.path_byte_len().min(MAX_PATH_SIZE)]
                    .chunks_exact(hs)
                    .filter(|h| me.is_hash_match(h))
                    .count();
                if n >= usize::from(limit) {
                    self.flood_filter.note_loop();
                    return false; // loop detected
                }
            }
        }
        // Last, so only floods every other rule lets through are booked.
        if !flood {
            return !self.ext_active() || self.ext.allow_forward(p);
        }
        let now = ctx.millis();
        // ZephCore 1.19.1: the twin guard comes before the other rules and the dead-pair
        // filter, so a refused twin leaves no record anywhere.
        let twin_guard = self.prefs.twin_guard != 0;
        if twin_guard && self.twins.twin_bits(p, now) > 0 {
            self.twins_refused = self.twins_refused.wrapping_add(1);
            return false;
        }
        let advert_gap = self.eff(OverlayKey::FloodAdvertGap, self.prefs.flood_advert_gap);
        let rate = self.eff_u8(OverlayKey::FloodRate, self.prefs.flood_rate);
        let trusted = if advert_gap != 0 {
            self.anchor.trusted_peek(ctx.rtc().now(), now)
        } else {
            None
        };
        if self.flood_filter.check(p, now, trusted, advert_gap, rate) != Verdict::Forward {
            return false;
        }
        // After the filter, which books the packet as it does without an extension, and before
        // the two rules that count what this node forwards. No drop counter: it is none of their
        // reasons.
        if self.ext_active() && !self.ext.allow_forward(p) {
            return false;
        }
        let self_hash = ctx.self_id().identity().pub_key[0];
        // The rate limiter is before the dead-pair filter, so a request it drops never burns the
        // dead pair's hourly probe, and after every other rule, so a request those refuse costs
        // no token.
        let limit = self.prefs.req_limit != 0;
        if limit && self.req_limit.take(p, self.req_limit_s, self_hash) {
            return false;
        }
        // Last of all (ZephCore): a packet an earlier rule refused is not counted as a
        // request of its pair. Off still tracks, and only stops refusing.
        let refused = self.dead_pair.on_request(
            p,
            self.dead_pair_min,
            self.prefs.fwd_filter != 0,
            self_hash,
            self.prefs.fwd_sweep != 0,
        );
        if refused && limit {
            // A dead pair's or a sweeper's refusal costs no token.
            self.req_limit.refund();
        }
        if !refused && twin_guard {
            let via_self = path_has_self(ctx.self_id().identity(), p);
            self.twins.note_forward(p, via_self, now);
        }
        !refused
    }

    /// Counts every flood copy for the twin guard, before the seen table; refuses nothing.
    fn filter_recv_flood(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> bool {
        if self.prefs.twin_guard != 0 {
            let via_self = path_has_self(ctx.self_id().identity(), p);
            self.twins.note_reception(p, via_self, ctx.millis());
        }
        false
    }

    fn extra_ack_transmit_count(&self) -> u8 {
        self.prefs.multi_acks
    }

    /// A server budgets failed datagrams per source hash (ZephCore `MacFailThrottle`): its
    /// clients' requests and commands are what a 16-bit MAC search targets.
    fn mac_fail_throttle(&self) -> bool {
        true
    }

    fn search_peers_by_hash(
        &mut self,
        _self_id: &LocalIdentity,
        hash: u8,
        out: &mut Vec<u16, MAX_SEARCH_RESULTS>,
    ) {
        for (i, c) in self.acl.iter().enumerate() {
            // An entry without a secret (a refused login) cannot be a sender.
            if c.id.is_hash_match(&[hash])
                && c.shared_secret != [0u8; 32]
                && out.push(i as u16).is_err()
            {
                break;
            }
        }
    }

    fn peer_shared_secret(&mut self, _self_id: &LocalIdentity, idx: u16, out: &mut [u8; 32]) {
        if let Some(c) = self.acl.get_by_idx(usize::from(idx)) {
            out.copy_from_slice(&c.shared_secret);
        }
    }

    fn on_peer_data_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        ty: u8,
        sender: u16,
        secret: &[u8; 32],
        data: &[u8],
    ) {
        self.on_peer_data(ctx, p, ty, sender, secret, data);
    }

    fn on_peer_path_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        _p: &Packet,
        sender: u16,
        _secret: &[u8; 32],
        path: &[u8],
        path_len: u8,
        _extra_type: u8,
        _extra: &[u8],
    ) -> bool {
        let now = ctx.rtc().now();
        if let Some(c) = self.acl.get_by_idx_mut(usize::from(sender)) {
            c.out_path_len = copy_path(&mut c.out_path, path, path_len);
            c.last_activity = now;
        }
        false // no reciprocal path
    }

    fn search_channels_by_hash(&mut self, hash: u8, out: &mut Vec<GroupChannel, MAX_HASH_MATCHES>) {
        if self.ext_active() {
            self.ext.channels(hash, out);
        }
    }

    /// A packet on a channel of the extension. A text is dropped; both are still forwarded.
    fn on_group_data_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        ty: u8,
        ch: &GroupChannel,
        data: &[u8],
    ) {
        if !self.ext_active() || ty != PAYLOAD_TYPE_GRP_DATA {
            return;
        }
        let now_ms = ctx.millis();
        let (clock, clock_trusted) = self.ext_clock(ctx.rtc().now(), now_ms);
        let flood = p.is_route_flood();
        let rssi = self.pktlog.last_rssi();
        let rx = GroupRx {
            channel: ch,
            ty,
            flood,
            hops: if flood { p.path_hash_count() } else { 0 },
            path: &p.path[..p.path_byte_len().min(MAX_PATH_SIZE)],
            path_len: p.path_len,
            snr_q4: p.snr_q4,
            // 0 dBm is what a radio without a reading reports.
            rssi: (rssi != 0).then_some(rssi),
            now_ms,
            clock,
            clock_trusted,
        };
        self.ext.on_group_data(&rx, data);
    }

    fn on_advert_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        id: &Identity,
        ts: u32,
        app_data: &[u8],
    ) {
        let share = p.has_transport_codes() && p.transport_codes == [0, 0];
        if self.ext_active() {
            let route = if p.is_route_flood() {
                RouteType::Flood
            } else {
                RouteType::Direct
            };
            let hop = HopInfo {
                route,
                path_len: p.path_len,
            };
            self.ext.on_advert(
                id,
                &AdvertRx {
                    ts,
                    hop,
                    shared: share,
                },
            );
        }
        // The signature was verified before this hook. Share rebroadcasts replay stale stored
        // adverts and would churn the sender's tenure.
        if !share {
            let now = ctx.millis();
            self.timesync
                .note_advert(&id.pub_key, ts, p.path_hash_count(), now);
        }
        if p.path_hash_count() == 0
            && !share
            && AdvertDataParser::parse(app_data).is_some_and(|a| a.adv_type() == ADV_TYPE_REPEATER)
        {
            let now = ctx.rtc().now();
            self.put_neighbour(id, p.snr_q4, now);
        }
    }

    fn on_anon_data_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        secret: &[u8; 32],
        sender: &Identity,
        data: &[u8],
    ) {
        if p.payload_type() == PAYLOAD_TYPE_ANON_REQ {
            self.handle_anon(ctx, p, secret, sender, data);
        }
    }

    fn on_control_data_recv(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        let len = usize::from(p.payload_len);
        if len == 0 {
            return;
        }
        let kind = p.payload[0] & 0xF0;
        if kind == CTL_TYPE_NODE_DISCOVER_REQ
            && len >= 6
            && !self.repeat_off()
            && self.discover_limiter.allow(ctx.rtc().now())
            && !self.hidden()
        {
            let filter = p.payload[1];
            let tag = read_u32(&p.payload[2..6]);
            let since = if len >= 10 {
                read_u32(&p.payload[6..10])
            } else {
                0
            };
            if filter & (1 << ADV_TYPE_REPEATER) != 0 && self.prefs.discovery_mod_timestamp >= since
            {
                let prefix_only = p.payload[0] & 1 != 0;
                let mut data = [0u8; 6 + PUB_KEY_SIZE];
                data[0] = CTL_TYPE_NODE_DISCOVER_RESP | ADV_TYPE_REPEATER;
                data[1] = p.snr_q4 as u8;
                data[2..6].copy_from_slice(&tag.to_le_bytes());
                data[6..].copy_from_slice(&ctx.self_id().identity().pub_key);
                let n = if prefix_only { 6 + 8 } else { 6 + PUB_KEY_SIZE };
                if let Some(h) = ctx.create_control_data(&data[..n]) {
                    // Several nodes answer the same request.
                    let airtime = ctx.airtime_ms(2 + n);
                    let delay = discover_reply_delay_ms(ctx.rng(), airtime);
                    ctx.send_zero_hop(h, None, delay);
                }
            }
        } else if kind == CTL_TYPE_NODE_DISCOVER_RESP && len >= 6 {
            if p.payload[0] & 0x0F != ADV_TYPE_REPEATER || len < 6 + PUB_KEY_SIZE {
                return;
            }
            if self.pending_discover_tag == 0 || is_due(ctx.millis(), self.pending_discover_until) {
                self.pending_discover_tag = 0;
                return;
            }
            if read_u32(&p.payload[2..6]) != self.pending_discover_tag {
                return;
            }
            let mut key = [0u8; PUB_KEY_SIZE];
            key.copy_from_slice(&p.payload[6..6 + PUB_KEY_SIZE]);
            let id = Identity::new(key);
            if id == *ctx.self_id().identity() {
                return;
            }
            let now = ctx.rtc().now();
            self.put_neighbour(&id, p.snr_q4, now);
        }
    }

    /// `logRxRaw`: the uplink keeps the frame for the decoded call that follows.
    fn log_rx_raw(&mut self, snr: f32, rssi: f32, raw: &[u8]) {
        self.pktlog.note_rssi(rssi);
        self.uplink.on_rx_raw(snr, rssi, raw);
    }

    /// `logRx`: the uplink publishes the frame (`publishUplinkPacket`), stamped with the wall
    /// clock the role handed it before the poll.
    fn log_rx(&mut self, p: &Packet, len: usize, score: f32) {
        // Every received packet, flood or direct, for anyone: a reply from a request's target to
        // its requester revives the pair (ZephCore does it in `onRecvPacket`).
        self.dead_pair.note_reply(p, self.dead_pair_min);
        self.pktlog.push_rx(p, len, score);
        self.bridge.on_mesh_packet(p, BridgeSrc::Rx, &self.prefs);
        let epoch = self.uplink.rx_clock();
        self.uplink.on_rx(p, score, epoch);
    }

    /// `logTx`: the packet log records it, and the bridge sends what the radio sent when
    /// `bridge.source` is `logTx`.
    fn log_tx(&mut self, p: &Packet, len: usize) {
        self.pktlog.push_tx(p, len);
        self.bridge.on_mesh_packet(p, BridgeSrc::Tx, &self.prefs);
    }

    /// `logTxFail`.
    fn log_tx_fail(&mut self, p: &Packet, len: usize) {
        self.pktlog.push_tx_fail(p, len);
    }
}
