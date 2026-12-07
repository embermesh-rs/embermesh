//! `SensorMesh`: the sensor's mesh handler (upstream `examples/simple_sensor/SensorMesh.cpp`).
//!
//! It holds the prefs, ACL, regions, the battery time series, the alert queue and the timers,
//! answers logins and requests, and never forwards. It runs inside `ZcPolicy`, which owns the
//! dispatcher policy and the adaptive delays. Anything that needs the board (telemetry
//! requests) or the CLI is queued as a [`Job`] and run by the role after `mesh.poll`.
//!
//! Logging: nothing here logs frame bytes, keys or passwords.

use heapless::{Deque, Vec};
use meshcore::acl::{
    ClientAcl, OUT_PATH_UNKNOWN, PERM_ACL_ADMIN, PERM_ACL_GUEST, PERM_ACL_READ_ONLY,
    PERM_ACL_ROLE_MASK, PERM_RECV_ALERTS_HI, PERM_RECV_ALERTS_LO, SensorExtra,
};
use meshcore::advert::{ADV_TYPE_SENSOR, AdvertDataBuilder};
use meshcore::consts::{
    MAX_ADVERT_DATA_SIZE, MAX_PACKET_PAYLOAD, MAX_PATH_SIZE, PAYLOAD_TYPE_ANON_REQ,
    PAYLOAD_TYPE_REQ, PAYLOAD_TYPE_RESPONSE, PAYLOAD_TYPE_TXT_MSG, PUB_KEY_SIZE,
    ROUTE_TYPE_TRANSPORT_FLOOD,
};
use meshcore::crypto::sha256_into;
use meshcore::dispatcher::ERR_EVENT_DIAG1;
use meshcore::envelope::Envelope;
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::lpp::{LPP_GPS, LPP_VOLTAGE, LppData};
use meshcore::mesh::{MAX_SEARCH_RESULTS, MeshCtx, MeshHandler};
use meshcore::packet::Packet;
use meshcore::pool::PacketHandle;
use meshcore::region::{MAX_REGION_ENTRIES, REGION_DENY_FLOOD, RegionEntry, RegionMap};
use meshcore::time::UniqueTime;
use meshcore::transport_key::{TRANSPORT_KEY_SIZE, TransportKey, TransportKeyStore};
use meshcore::txt::{
    TXT_TYPE_CLI_COMMAND, TXT_TYPE_CLI_DATA, TXT_TYPE_PLAIN, c_str, is_text_then_padding,
    is_valid_utf8_text_and_padding,
};
use zeroize::Zeroize;

use super::alerts::{AlertPriority, Alerts, CRITICAL, LOW, MAX_ATTEMPTS};
use super::series::{MinMaxAvg, TimeSeries, put_rounded};
use crate::board::TelemetryLpp;
use crate::cli::{CliCaps, RegionState};
use crate::effects::{ModemConfig, SaveMask};
use crate::ext::contention::flood_jitter_max_ms;
use crate::ext::rate_limiter::RateLimiter;
use crate::ext::timesync::MeshTimeSync;
use crate::gps::TELEM_PERM_LOCATION;
use crate::policy::{ZcConfigSource, ZcPolicyConfig};
use crate::prefs::{NodePrefs, cstr_bytes};
use crate::role::Slot;
use crate::roles::server::{
    ClockAnchor, PwMatch, ReplyEchoGuard, ReplyScope, ScopeChoice, Secret, TsFlush, admin_last,
    choose_reply_scope, copy_path, is_due, is_own_reply, is_unscoped_flood, match_server_password,
    note_reply, read_u32,
};

/// Seconds between sensor readings (`SENSOR_READ_INTERVAL_SECS`).
pub const SENSOR_READ_INTERVAL_SECS: u32 = 60;
/// Delay of a CLI reply (`CLI_REPLY_DELAY_MILLIS`).
pub const SENSOR_CLI_REPLY_DELAY_MS: u32 = 1000;
/// Remote requests and commands queued between two polls.
pub const JOB_QUEUE_DEPTH: usize = 4;
/// Slots of the battery time series: 24 hours at 5 minutes.
pub const BATTERY_SERIES_SLOTS: usize = 288;
/// Seconds between battery readings kept in the series.
pub const BATTERY_SERIES_INTERVAL_SECS: u32 = 300;
/// Below this the battery is critical (high-priority alert), volts.
pub const ALERT_CRITICAL_V: f32 = 3.4;
/// Below this the battery is low (low-priority alert), volts.
pub const ALERT_LOW_V: f32 = 3.6;
/// Delay of a reply to a request (`SERVER_RESPONSE_DELAY`).
pub const SERVER_RESPONSE_DELAY_MS: u32 = 300;
/// How long after a change the ACL is written (`LAZY_CONTACTS_WRITE_DELAY`).
pub const LAZY_ACL_WRITE_DELAY_MS: u32 = 5000;
/// `FIRMWARE_VER_LEVEL` in the login reply (the upstream sensor's).
const FIRMWARE_VER_LEVEL: u8 = 1;

const REQ_TYPE_GET_TELEMETRY_DATA: u8 = 0x03;
const REQ_TYPE_GET_AVG_MIN_MAX: u8 = 0x04;
const REQ_TYPE_GET_ACCESS_LIST: u8 = 0x05;
const REQ_TYPE_SUBSCRIBE: u8 = 0x08;
const REQ_TYPE_UNSUBSCRIBE: u8 = 0x09;

const CTL_TYPE_NODE_DISCOVER_REQ: u8 = 0x80;
const CTL_TYPE_NODE_DISCOVER_RESP: u8 = 0x90;

/// The telemetry channel of this node.
pub const TELEM_CHANNEL_SELF: u8 = 1;

/// Alert text of the critical-battery trigger.
const TEXT_CRITICAL: &str = "Battery is critical!";
/// Alert text of the low-battery trigger.
const TEXT_LOW: &str = "Battery is low";

/// What a queued job is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobKind {
    /// A `REQ` (telemetry, series, ACL, subscribe, unsubscribe).
    Req,
    /// A remote CLI command (text message from an admin).
    Cli,
}

/// A remote request or command, run after `mesh.poll`.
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
    pub(crate) scope: ReplyScope,
    /// The id of the request's region when it arrived in a non-wildcard one, else 0.
    pub(crate) region_id: u16,
    /// REQ: the request type then its payload. CLI: the command text.
    pub(crate) data: Vec<u8, MAX_PACKET_PAYLOAD>,
}

impl Drop for Job {
    fn drop(&mut self) {
        // A command can carry a password.
        self.data.as_mut_slice().zeroize();
    }
}

/// The byte at `i`, 0 past the end. A decrypted request is zero-padded, so a field the sender
/// left out reads as 0.
fn at(b: &[u8], i: usize) -> u8 {
    b.get(i).copied().unwrap_or(0)
}

/// The sensor's mesh handler.
#[derive(Debug)]
pub struct SensorMesh {
    pub(crate) prefs: NodePrefs,
    /// Set by [`init`](Self::init); a [`Slot`] because `CliCaps` has niches.
    caps: Slot<CliCaps>,
    fw_version: Option<&'static str>,
    build_date: Option<&'static str>,
    manufacturer: Option<&'static str>,
    pub(crate) acl: ClientAcl,
    pub(crate) regions: RegionState,
    key_store: TransportKeyStore,
    default_scope: TransportKey,
    login_fail_limiter: RateLimiter,
    /// Logins refused by the failed-login limit (ZephCore only logs them).
    pub(crate) login_rate_limited: u32,
    /// The last CLI replies, refused when they come back as commands.
    pub(crate) reply_echo: ReplyEchoGuard,
    unique: UniqueTime,
    pub(crate) jobs: Deque<Job, JOB_QUEUE_DEPTH>,
    /// Stores the mesh hooks asked to write, drained by the role.
    pub(crate) pending_save: SaveMask,
    /// When the ACL is due to be written (`dirty_contacts_expiry`).
    pub(crate) dirty_acl_at: Option<u32>,
    /// The clock as trusted sources set it; the admin replay floor follows it.
    pub(crate) anchor: ClockAnchor,
    /// The live GPS position in degrees (ZephCore `sensors.node_lat/lon`): what `gps advert share`
    /// advertises and `gps setloc` copies; 0, 0 until the first fix. Never saved.
    pub(crate) live_lat: f64,
    /// See `live_lat`.
    pub(crate) live_lon: f64,
    /// Client timestamps not yet in the sidecar file.
    pub(crate) ts_flush: TsFlush,
    pub(crate) staged_identity: Option<LocalIdentity>,
    /// The contention tracker's flood-delay factor, refreshed by the role before each poll.
    pub(crate) flood_factor: f32,
    pub(crate) next_local_advert: Option<u32>,
    pub(crate) next_flood_advert: Option<u32>,
    pub(crate) initial_advert_at: Option<u32>,
    pub(crate) set_radio_at: Option<u32>,
    pub(crate) revert_radio_at: Option<u32>,
    pub(crate) pending_radio: Option<ModemConfig>,
    /// Mesh time sync, fed by [`on_advert_recv`](MeshHandler::on_advert_recv) and
    /// ticked by the role. Forward-only: the time series cannot survive a backward step.
    pub(crate) timesync: MeshTimeSync,
    /// The telemetry built by the last reading.
    pub(crate) telemetry: TelemetryLpp,
    /// RTC second of the last reading.
    pub(crate) last_read_rtc: u32,
    /// Monotonic time the role wakes for the next reading; the RTC decides whether it is due.
    pub(crate) next_read_ms: Option<u32>,
    pub(crate) battery: TimeSeries<BATTERY_SERIES_SLOTS>,
    pub(crate) alerts: Alerts,
}

impl ZcConfigSource for SensorMesh {
    fn zc_config(&self) -> ZcPolicyConfig {
        ZcPolicyConfig::from_prefs(&self.prefs, None)
    }
}

impl SensorMesh {
    /// A handler of which every byte is zero, so a role holding it can live in `.bss`.
    /// Not usable until [`init`](Self::init) has run.
    pub(crate) const fn blank() -> Self {
        Self {
            prefs: NodePrefs::BLANK,
            caps: Slot::Empty,
            fw_version: None,
            build_date: None,
            manufacturer: None,
            acl: ClientAcl::new(),
            regions: RegionState::blank(),
            key_store: TransportKeyStore::new(),
            default_scope: TransportKey {
                key: [0; TRANSPORT_KEY_SIZE],
            },
            login_fail_limiter: RateLimiter::new(0, 0),
            login_rate_limited: 0,
            reply_echo: ReplyEchoGuard::new(),
            unique: UniqueTime::new(),
            jobs: Deque::new(),
            pending_save: SaveMask::NONE,
            dirty_acl_at: None,
            anchor: ClockAnchor::new(),
            live_lat: 0.0,
            live_lon: 0.0,
            ts_flush: TsFlush::new(),
            staged_identity: None,
            flood_factor: 0.0,
            next_local_advert: None,
            next_flood_advert: None,
            initial_advert_at: None,
            set_radio_at: None,
            revert_radio_at: None,
            pending_radio: None,
            timesync: MeshTimeSync::new(false),
            telemetry: TelemetryLpp::with_max(0),
            last_read_rtc: 0,
            next_read_ms: None,
            battery: TimeSeries::blank(),
            alerts: Alerts::blank(),
        }
    }

    /// Sets the non-zero state of a [`blank`](Self::blank) handler (build facts, region
    /// wildcard, rate limit, flood factor, series interval, telemetry size, forward-only time
    /// sync), in place. Prefs, ACL and regions are loaded by the caller.
    pub(crate) fn init(
        &mut self,
        caps: CliCaps,
        fw_version: &'static str,
        build_date: &'static str,
        manufacturer: &'static str,
        build_epoch: u32,
    ) {
        self.caps = Slot::Full(caps);
        self.fw_version = Some(fw_version);
        self.build_date = Some(build_date);
        self.manufacturer = Some(manufacturer);
        self.regions.init();
        self.login_fail_limiter = RateLimiter::new(4, 180);
        self.flood_factor = 0.5;
        self.timesync = MeshTimeSync::new(true).with_build_epoch(build_epoch);
        self.telemetry = TelemetryLpp::new();
        self.battery.set_interval(BATTERY_SERIES_INTERVAL_SECS);
    }

    /// Moves the wall-clock-anchored bookkeeping by a clock step of `delta` seconds
    /// (`RepeaterMesh::timeSyncTick`): the unsigned "seconds ago" arithmetic would otherwise
    /// see readings, clients and subscriptions older (or, after a backward manual step, in the
    /// future). 0 is the unset sentinel and stays; a result at or below 0 becomes 1.
    pub(crate) fn shift_clock_bookkeeping(&mut self, delta: i64) {
        let shift = |t: u32| -> u32 {
            let shifted = i64::from(t) + delta;
            if shifted > 0 {
                u32::try_from(shifted).unwrap_or(u32::MAX)
            } else {
                1
            }
        };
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
        self.battery.shift(delta);
        // The failed-login window moves with the clock: a backward step does not wedge it shut,
        // and a step does not reopen guessing.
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

    /// The default flood scope's transport key (null when there is no default region).
    pub fn default_scope(&self) -> &TransportKey {
        &self.default_scope
    }

    /// The battery time series.
    pub fn battery_series(&self) -> &TimeSeries<BATTERY_SERIES_SLOTS> {
        &self.battery
    }

    /// The alert queue.
    pub fn alerts(&self) -> &Alerts {
        &self.alerts
    }

    /// Wrong-password attempts beyond the failed-login limit so far.
    pub fn login_rate_limited(&self) -> u32 {
        self.login_rate_limited
    }

    // ---- timers --------------------------------------------------------------------------

    /// `updateAdvertTimer`.
    pub(crate) fn update_advert_timer(&mut self, now: u32) {
        let iv = u32::from(self.prefs.advert_interval);
        self.next_local_advert = (iv > 0).then(|| now.wrapping_add(iv * 2 * 60 * 1000));
    }

    /// `updateFloodAdvertTimer`.
    pub(crate) fn update_flood_advert_timer(&mut self, now: u32) {
        let iv = u32::from(self.prefs.flood_advert_interval);
        self.next_flood_advert = (iv > 0).then(|| now.wrapping_add(iv * 60 * 60 * 1000));
    }

    /// Arms the lazy ACL write (`dirty_contacts_expiry = futureMillis(5000)`).
    pub(crate) fn arm_acl_save(&mut self, now: u32) {
        self.dirty_acl_at = Some(now.wrapping_add(LAZY_ACL_WRITE_DELAY_MS));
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

    fn reply_scope(&mut self, p: &Packet) -> (ReplyScope, u16) {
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

    /// `sendFloodScoped`.
    fn send_flood_scoped(
        ctx: &mut MeshCtx<'_>,
        scope: &TransportKey,
        h: PacketHandle,
        delay: u32,
        hash_size: u8,
    ) {
        if scope.is_null() {
            ctx.send_flood(h, None, delay, hash_size);
        } else {
            let code = scope.calc_packet_code(ctx.packet(&h));
            ctx.send_flood(h, Some([code, 0]), delay, hash_size);
        }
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
        Self::send_flood_scoped(ctx, &key, h, delay, hash_size);
    }

    /// Sends `h` along the stored path, else as a flooded reply in the request's scope.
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

    // ---- adverts -------------------------------------------------------------------------

    fn advert_data(&self, out: &mut [u8; MAX_ADVERT_DATA_SIZE]) -> usize {
        let b = AdvertDataBuilder::new(ADV_TYPE_SENSOR).name(cstr_bytes(&self.prefs.node_name));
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

    /// `sendSelfAdvertisement(delay, flood)`.
    pub(crate) fn send_self_advert(&mut self, ctx: &mut MeshCtx<'_>, delay_ms: u32, flood: bool) {
        let mut app = [0u8; MAX_ADVERT_DATA_SIZE];
        let n = self.advert_data(&mut app);
        let Some(h) = ctx.create_advert(&app[..n]) else {
            return;
        };
        if flood {
            let scope = self.default_scope;
            Self::send_flood_scoped(
                ctx,
                &scope,
                h,
                delay_ms,
                self.prefs.path_hash_mode.wrapping_add(1),
            );
        } else {
            ctx.send_zero_hop(h, None, delay_ms);
        }
    }

    /// The loop's periodic adverts (flood first, else local), re-arming both timers after a
    /// flood and the local one after a local advert.
    pub(crate) fn run_advert_timers(&mut self, ctx: &mut MeshCtx<'_>) {
        let now = ctx.millis();
        if self.next_flood_advert.is_some_and(|t| is_due(now, t)) {
            self.send_self_advert(ctx, 0, true);
            self.update_flood_advert_timer(now);
            self.update_advert_timer(now);
        } else if self.next_local_advert.is_some_and(|t| is_due(now, t)) {
            self.send_self_advert(ctx, 0, false);
            self.update_advert_timer(now);
        }
    }

    // ---- login ---------------------------------------------------------------------------

    /// `handleLoginReq` of MeshCore 1.19, hardened as the ZephCore servers: a constant-time
    /// compare over zero padded buffers, an empty admin password never matches, no password is
    /// compared while the failed-login limit is spent, and a blank re-login at or below the
    /// mark is a replay.
    ///
    /// The admin password gives an admin (a new or unsaved entry also gets both alert
    /// permissions); the read-only password (when set) role 1; the guest password (when set: a
    /// blank one disables guests) role 0. Read-only and guest logins are shared logins: RAM-only,
    /// never saved, they never change a saved entry's role and never evict a saved entry.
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
        if text.first() == Some(&0) {
            // A blank password only re-attaches a sender already in the ACL. It proves no
            // password, so it never moves `last_timestamp` and never lowers the request mark
            // (only a password login clears a forged one); a fresh one raises the request mark
            // to its own timestamp. One at or below the marks is a replay and gets no reply.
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
        } else {
            // While the failed-login limit is spent no password is compared, the right one
            // included: otherwise guessing is limited by airtime only.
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
            let matched = match_server_password(
                c_str(text),
                &self.prefs.password,
                &self.prefs.ro_password,
                &self.prefs.guest_password,
                true,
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
            let shared = perms != PERM_ACL_ADMIN;
            // Check the replay window before adding the sender, so a refused login leaves no
            // entry (upstream would keep one with the alert permissions and no secret). An
            // admin login (the admin password, or an entry that is already admin) must also
            // beat the trusted clock floor; shared logins only their own last timestamp.
            let existing = self
                .acl
                .get_client(&sender.pub_key)
                .map(|c| (c.last_timestamp, c.is_admin()));
            let last = existing.map_or(0, |e| e.0);
            let newest = if !shared || existing.is_some_and(|e| e.1) {
                admin_last(last, self.anchor.floor(now_rtc, ctx.millis()))
            } else {
                last
            };
            if sender_ts <= newest {
                return 0; // possible replay
            }
            let entry = if shared {
                self.acl.put_shared_client(sender, 0)
            } else {
                self.acl
                    .put_client(sender, PERM_RECV_ALERTS_HI | PERM_RECV_ALERTS_LO)
            };
            let Some(client) = entry else {
                return 0;
            };
            client.advance_timestamp(sender_ts);
            // A password login clears a forged request mark.
            client.last_req_timestamp = sender_ts;
            let saved = client.is_saved();
            if !shared {
                if !saved {
                    // The same defaults as a new admin.
                    client.permissions |= PERM_RECV_ALERTS_HI | PERM_RECV_ALERTS_LO;
                }
                client.permissions |= PERM_ACL_ADMIN;
                client.shared_login = false;
            } else if !saved {
                // A shared password sets the role of an unsaved entry only.
                client.permissions = perms;
                client.shared_login = true;
            }
            client.shared_secret = *secret;
            let now = ctx.millis();
            self.ts_flush.note(now);
            if !shared {
                self.arm_acl_save(now);
            }
        }
        let Some(client) = self.acl.get_client_mut(&sender.pub_key) else {
            return 0;
        };
        // Every accepted login, a blank re-login included, marks the client active (MeshCore
        // 1.19).
        client.last_activity = now_rtc;
        if is_flood {
            client.out_path_len = OUT_PATH_UNKNOWN; // need to rediscover the out path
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
        let kind = data[4];
        // Only a login (a password, or none) exists; other type codes are for the future. A
        // password is text, then zero padding; anything else is dropped before it can move a
        // client's timestamp.
        if (kind != 0 && kind < b' ') || !is_text_then_padding(&data[4..], false) {
            return;
        }
        let mut reply = [0u8; MAX_PACKET_PAYLOAD];
        let len = self.handle_login(ctx, p, sender, secret, data, &mut reply);
        if len == 0 {
            reply.zeroize();
            return;
        }
        let (scope, _) = self.reply_scope(p);
        let hash_size = p.path_hash_size();
        if p.is_route_flood() {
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
        } else if let Some(h) = ctx.create_datagram(
            PAYLOAD_TYPE_RESPONSE,
            sender,
            secret,
            &reply[..len],
            Envelope::V1,
        ) {
            // Upstream floods this reply even when it knows a path.
            self.send_flood_reply(ctx, h, SERVER_RESPONSE_DELAY_MS, hash_size, &scope);
        }
        reply.zeroize();
    }

    // ---- requests ------------------------------------------------------------------------

    /// The telemetry mask of a telemetry job (`~payload[0]`: the sender sends the permissions
    /// to leave out), or `None` for another job or an unknown client. MeshCore 1.19: a guest
    /// gets the base telemetry only (mask 0), a shared (read-only) login no location.
    pub(crate) fn telemetry_mask(&self, job: &Job) -> Option<u8> {
        if job.kind != JobKind::Req || job.data.first() != Some(&REQ_TYPE_GET_TELEMETRY_DATA) {
            return None;
        }
        let c = self.acl.get_client(&job.client.pub_key)?;
        let perms = if c.is_admin() { 0xFF } else { c.permissions };
        let mask = !at(&job.data, 1);
        Some(if perms & PERM_ACL_ROLE_MASK == PERM_ACL_GUEST {
            0
        } else if c.shared_login {
            mask & !TELEM_PERM_LOCATION
        } else {
            mask
        })
    }

    /// Whether `handleRequest` has a reply for this request. `data` is the request type then
    /// its payload.
    fn req_answerable(perms: u8, data: &[u8]) -> bool {
        let role = perms & PERM_ACL_ROLE_MASK;
        match data.first().copied() {
            Some(REQ_TYPE_GET_TELEMETRY_DATA) => true,
            Some(REQ_TYPE_GET_AVG_MIN_MAX | REQ_TYPE_UNSUBSCRIBE) => role >= PERM_ACL_READ_ONLY,
            Some(REQ_TYPE_GET_ACCESS_LIST) => {
                role == PERM_ACL_ADMIN && at(data, 1) == 0 && at(data, 2) == 0
            }
            Some(REQ_TYPE_SUBSCRIBE) => role >= PERM_ACL_READ_ONLY && data.len() > 8,
            _ => false,
        }
    }

    /// Runs a REQ job and builds the reply body into `reply[4..]` (the first four bytes
    /// reflect the sender's timestamp); returns the reply length (0 = nothing to send).
    /// `telemetry` is the live reading a telemetry request asked for
    /// ([`telemetry_mask`](Self::telemetry_mask)); `entropy` is two random bytes for an
    /// unsubscribe reply.
    pub(crate) fn handle_req_job(
        &mut self,
        job: &Job,
        rtc_now: u32,
        telemetry: Option<&TelemetryLpp>,
        entropy: [u8; 2],
        reply: &mut [u8; MAX_PACKET_PAYLOAD],
    ) -> usize {
        let Some(client) = self.acl.get_client(&job.client.pub_key) else {
            return 0;
        };
        let perms = if client.is_admin() {
            0xFF
        } else {
            client.permissions
        };
        let data = &job.data[..];
        if !Self::req_answerable(perms, data) {
            return 0;
        }
        reply[..4].copy_from_slice(&job.ts.to_le_bytes());
        let payload = data.get(1..).unwrap_or_default();
        match data[0] {
            REQ_TYPE_GET_TELEMETRY_DATA => {
                let Some(t) = telemetry else {
                    return 0;
                };
                let b = t.as_bytes();
                reply[4..4 + b.len()].copy_from_slice(b);
                4 + b.len()
            }
            REQ_TYPE_GET_AVG_MIN_MAX => {
                let start = read_u32(payload);
                let end = read_u32(payload.get(4..).unwrap_or_default());
                // res1 and res2 are reserved for more query parameters.
                let n_series = usize::from(at(payload, 8) == 0 && at(payload, 9) == 0);
                reply[4..8].copy_from_slice(&rtc_now.to_le_bytes());
                let mut ofs = 8;
                for _ in 0..n_series {
                    let d = self.query_series(rtc_now, start, end);
                    ofs += write_min_max_avg(&mut reply[ofs..], &d);
                }
                ofs
            }
            REQ_TYPE_GET_ACCESS_LIST => {
                let mut ofs = 4;
                for c in self.acl.iter() {
                    if ofs + 7 > MAX_PACKET_PAYLOAD - 4 {
                        break;
                    }
                    if c.permissions == 0 {
                        continue; // deleted entry
                    }
                    reply[ofs..ofs + 6].copy_from_slice(&c.id.pub_key[..6]);
                    ofs += 6;
                    reply[ofs] = c.permissions;
                    ofs += 1;
                }
                ofs
            }
            REQ_TYPE_SUBSCRIBE => self.subscribe(job, rtc_now, payload, reply),
            _ => {
                // REQ_TYPE_UNSUBSCRIBE
                if let Some(c) = self.acl.get_client_mut(&job.client.pub_key) {
                    c.extra.sensor = SensorExtra::default();
                    c.set_sensor_expiry(0);
                }
                reply[4..12].fill(0); // success
                // Entropy for a more unique packet hash.
                reply[12..14].copy_from_slice(&entropy);
                14
            }
        }
    }

    /// `querySeriesData` of the example `MyMesh`: the battery.
    fn query_series(&self, rtc_now: u32, start: u32, end: u32) -> MinMaxAvg {
        self.battery
            .min_max_avg(rtc_now, start, end, TELEM_CHANNEL_SELF, LPP_VOLTAGE)
    }

    /// `REQ_TYPE_SUBSCRIBE`: `[push_tag u32][timeout u16][res][min_deltas_len][min_deltas..]`.
    fn subscribe(
        &mut self,
        job: &Job,
        rtc_now: u32,
        payload: &[u8],
        reply: &mut [u8; MAX_PACKET_PAYLOAD],
    ) -> usize {
        let push_tag = read_u32(payload);
        let timeout = u16::from_le_bytes([at(payload, 4), at(payload, 5)]);
        let n = usize::from(at(payload, 7));
        // The request's region unless it came in un-scoped, then the default region.
        let region = if job.region_id != 0 {
            self.regions.map.find_by_id(job.region_id).copied()
        } else {
            self.regions.map.default_region().copied()
        };
        let Some(c) = self.acl.get_client_mut(&job.client.pub_key) else {
            return 0;
        };
        c.extra.sensor.push_tag = push_tag;
        // No movement alerts without location access (MeshCore 1.19).
        let given = payload.get(8..).unwrap_or_default();
        let gps_refused = c.shared_login && has_gps_delta(&given[..given.len().min(n)]);
        match region {
            Some(r) if (3..=c.extra.sensor.min_deltas.len()).contains(&n) && !gps_refused => {
                let s = &mut c.extra.sensor;
                s.scope_region_id = r.id;
                s.min_deltas_len = n as u8;
                s.min_deltas = [0; 14];
                // A short request keeps zeros for what it left out.
                let k = given.len().min(n);
                s.min_deltas[..k].copy_from_slice(&given[..k]);
                s.prev_telem = [0; 14];
                c.set_sensor_expiry(rtc_now.wrapping_add(u32::from(timeout)));
                // The actual expiry in seconds (the sensor could impose a limit), then the name
                // of the scope that will be used.
                reply[4..6].copy_from_slice(&timeout.to_le_bytes());
                reply[6..8].fill(0);
                let name = r.name_bytes();
                reply[8..8 + name.len()].copy_from_slice(name);
                8 + name.len()
            }
            _ => {
                reply[4..8].fill(0); // expiry seconds, 0 for an error
                8
            }
        }
    }

    /// The reply to a REQ job: a path return when it came by flood, else along the stored path
    /// or as a flooded reply.
    pub(crate) fn send_req_reply(&mut self, ctx: &mut MeshCtx<'_>, job: &Job, body: &[u8]) {
        let Some(c) = self.acl.get_client(&job.client.pub_key) else {
            return;
        };
        let secret = Secret(c.shared_secret);
        let out = (c.out_path_len != OUT_PATH_UNKNOWN).then_some((c.out_path, c.out_path_len));
        if job.is_flood {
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

    /// Sends the reply text of a CLI job (`TXT_TYPE_CLI_DATA`), after
    /// [`SENSOR_CLI_REPLY_DELAY_MS`].
    pub(crate) fn send_cli_reply(&mut self, ctx: &mut MeshCtx<'_>, job: &Job, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(c) = self.acl.get_client(&job.client.pub_key) else {
            return;
        };
        let secret = Secret(c.shared_secret);
        let out = (c.out_path_len != OUT_PATH_UNKNOWN).then_some((c.out_path, c.out_path_len));
        let mut ts = self.unique.next(&*ctx.rtc());
        if ts == job.ts {
            ts = ts.wrapping_add(1); // the CLI view needs two different timestamps
        }
        // The reply can echo a password or key: wiped when dropped.
        let mut temp = zeroize::Zeroizing::new([0u8; 5 + 160]);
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
            self.send_to_client(
                ctx,
                h,
                out,
                SENSOR_CLI_REPLY_DELAY_MS,
                job.hash_size,
                &job.scope,
            );
        }
    }

    /// A REQ or CLI text from a known client; queues it for the role.
    fn on_peer_data(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        ty: u8,
        sender: u16,
        data: &[u8],
    ) {
        let Some(client) = self.acl.get_by_idx(usize::from(sender)) else {
            return;
        };
        let id = client.id;
        let admin = client.is_admin();
        let perms = if admin { 0xFF } else { client.permissions };
        let now_rtc = ctx.rtc().now();
        // Admin messages must also beat the clock floor. Requests keep their own mark, so a
        // request (perhaps forged, by guessing the 16-bit MAC) cannot lock the admin out of
        // login and CLI.
        let floor = if admin {
            self.anchor.floor(now_rtc, ctx.millis())
        } else {
            0
        };
        let last_ts = admin_last(client.last_timestamp, floor);
        let last_req = admin_last(client.last_req_timestamp, floor);
        // One of our own CLI replies sent back: as a command with the hash bytes swapped, or
        // relabelled as a request (its flags byte reads as request type 0x04).
        let own_reply = is_own_reply(&self.reply_echo, client, data);
        if data.len() < 5 || self.jobs.is_full() {
            return; // full queue: the sender retries with the same timestamp
        }
        let ts = read_u32(data);
        // Replay: strictly newer than the last accepted request, or command.
        let kind = if ty == PAYLOAD_TYPE_REQ {
            // Only a request the sensor can answer moves the request mark.
            if ts <= last_req || !Self::req_answerable(perms, &data[4..]) || own_reply {
                return;
            }
            JobKind::Req
        } else if ty == PAYLOAD_TYPE_TXT_MSG && data.len() > 5 && admin {
            let flags = data[4] >> 2;
            // Any text from an admin is valid UTF-8 text, then zero padding (MeshCore 1.19,
            // checked before the type as upstream); anything else is dropped and raises
            // ERR_EVENT_DIAG1.
            if !is_valid_utf8_text_and_padding(&data[5..], flags == TXT_TYPE_PLAIN) {
                ctx.add_err_flags(ERR_EVENT_DIAG1);
                return;
            }
            // A plain text goes to `handleIncomingMsg`, which the sensor leaves unhandled: no
            // ACK, and the window does not move.
            if flags != TXT_TYPE_CLI_DATA && flags != TXT_TYPE_CLI_COMMAND {
                return;
            }
            // A command is not one of our own replies, and newer than the last.
            if own_reply || ts <= last_ts {
                return;
            }
            JobKind::Cli
        } else {
            return;
        };
        let (scope, region_id) = self.reply_scope(p);
        let mut job = Job {
            kind,
            client: id,
            ts,
            is_flood: p.is_route_flood(),
            hash_size: p.path_hash_size(),
            path: [0; MAX_PATH_SIZE],
            path_len: p.path_len,
            scope,
            region_id,
            data: Vec::new(),
        };
        let pl = p.path_byte_len().min(MAX_PATH_SIZE);
        job.path[..pl].copy_from_slice(&p.path[..pl]);
        let _ = if kind == JobKind::Req {
            job.data.extend_from_slice(&data[4..])
        } else {
            job.data.extend_from_slice(c_str(&data[5..]))
        };
        if let Some(c) = self.acl.get_by_idx_mut(usize::from(sender)) {
            c.last_activity = now_rtc;
            if kind == JobKind::Req {
                c.last_req_timestamp = ts;
            } else {
                c.advance_timestamp(ts);
            }
            self.ts_flush.note(ctx.millis());
        }
        // Cannot fail: the queue was checked for room.
        let _ = self.jobs.push_back(job);
    }

    // ---- telemetry, subscriptions and the series --------------------------------------------

    /// `getTelemValue`: the value of `channel` and `ty` in the last reading.
    pub(crate) fn telem_value(&self, channel: u8, ty: u8) -> Option<f32> {
        find_telem_value(self.telemetry.as_bytes(), channel, ty)
    }

    /// `onSensorDataRead` of the example `MyMesh`: records the battery and evaluates the
    /// alerts. Without a battery reading (the board cannot measure one) there is nothing to
    /// record and no alert: upstream would read 0 V and raise a critical alert.
    pub(crate) fn on_sensor_data_read(&mut self, rtc_now: u32) {
        let Some(v) = self.telem_value(TELEM_CHANNEL_SELF, LPP_VOLTAGE) else {
            return;
        };
        self.battery.record(rtc_now, v);
        self.alerts.alert_if(
            CRITICAL,
            v < ALERT_CRITICAL_V,
            AlertPriority::High,
            TEXT_CRITICAL,
        );
        self.alerts
            .alert_if(LOW, v < ALERT_LOW_V, AlertPriority::Low, TEXT_LOW);
    }

    /// Pushes the new reading to every subscriber whose watched values moved by more than
    /// their minimum delta. A push is a RESPONSE `[push_tag][timestamp][telemetry]`, direct
    /// when a path is known, else a flood in the subscription's scope.
    pub(crate) fn push_subscriptions(&mut self, ctx: &mut MeshCtx<'_>, curr: u32) {
        for i in 0..self.acl.len() {
            let Some(c) = self.acl.get_by_idx(i) else {
                break;
            };
            if c.permissions == 0
                || c.extra.sensor.scope_region_id == 0
                || c.extra.sensor.min_deltas_len == 0
            {
                continue; // deleted, or not subscribed to deltas
            }
            let Some(r) = self
                .regions
                .map
                .find_by_id(c.extra.sensor.scope_region_id)
                .copied()
            else {
                continue; // unknown region scope
            };
            if curr > c.sensor_expiry() {
                continue; // subscription expired
            }
            let Some(c) = self.acl.get_by_idx_mut(i) else {
                break;
            };
            if !telem_has_changed(&mut c.extra.sensor, self.telemetry.as_bytes()) {
                continue;
            }
            let (id, push_tag, shared) = (c.id, c.extra.sensor.push_tag, c.shared_login);
            let secret = Secret(c.shared_secret);
            let out = (c.out_path_len != OUT_PATH_UNKNOWN).then_some((c.out_path, c.out_path_len));
            let mut k = [TransportKey::default(); 1];
            if RegionMap::<MAX_REGION_ENTRIES>::transport_keys_for(&mut self.key_store, &r, &mut k)
                == 0
            {
                continue;
            }
            let mut buf = [0u8; 8 + MAX_PACKET_PAYLOAD];
            buf[..4].copy_from_slice(&push_tag.to_le_bytes());
            let ts = self.unique.next(&*ctx.rtc());
            buf[4..8].copy_from_slice(&ts.to_le_bytes());
            let t = self.telemetry.as_bytes();
            // A shared read-only login gets no location (MeshCore 1.19).
            let tlen = if shared {
                copy_telem_without_gps(&mut buf[8..], t)
            } else {
                buf[8..8 + t.len()].copy_from_slice(t);
                t.len()
            };
            if let Some(h) = ctx.create_datagram(
                PAYLOAD_TYPE_RESPONSE,
                &id,
                &secret.0,
                &buf[..8 + tlen],
                Envelope::V1,
            ) {
                match out {
                    Some((path, len)) => ctx.send_direct(h, &path, len, 0),
                    None => Self::send_flood_scoped(
                        ctx,
                        &k[0],
                        h,
                        0,
                        self.prefs.path_hash_mode.wrapping_add(1),
                    ),
                }
            }
        }
    }

    // ---- alerts --------------------------------------------------------------------------

    /// `sendAlert`: one attempt to `contact`; records the ACK to expect and the next deadline.
    fn send_alert(&mut self, ctx: &mut MeshCtx<'_>, slot: usize, contact: usize) {
        let Some(c) = self.acl.get_by_idx(contact) else {
            return;
        };
        let (id, secret) = (c.id, Secret(c.shared_secret));
        let out = (c.out_path_len != OUT_PATH_UNKNOWN).then_some((c.out_path, c.out_path_len));
        let t = self.alerts.trigger(slot);
        let text = t.text();
        let mut data = [0u8; MAX_PACKET_PAYLOAD];
        data[..4].copy_from_slice(&t.timestamp.to_le_bytes());
        data[4] = (TXT_TYPE_PLAIN << 2) | t.attempt;
        let n = text.len().min(MAX_PACKET_PAYLOAD - 5);
        data[5..5 + n].copy_from_slice(&text[..n]);
        let mut hash = [0u8; 4];
        sha256_into(
            &mut hash,
            &[&data[..5 + n], &ctx.self_id().identity().pub_key],
        );
        let now = ctx.millis();
        self.alerts.sent(slot, u32::from_le_bytes(hash), now);
        if let Some(h) = ctx.create_datagram(
            PAYLOAD_TYPE_TXT_MSG,
            &id,
            &secret.0,
            &data[..5 + n],
            Envelope::V1,
        ) {
            match out {
                Some((path, len)) => ctx.send_direct(h, &path, len, 0),
                None => {
                    let scope = self.default_scope;
                    Self::send_flood_scoped(
                        ctx,
                        &scope,
                        h,
                        0,
                        self.prefs.path_hash_mode.wrapping_add(1),
                    );
                }
            }
        }
    }

    /// One pass of the alert queue (the end of `SensorMesh::loop`): serves the head alert when
    /// its next attempt is due. Returns true if the pass only moved on (to the next contact or
    /// alert) and the head may be due again at once.
    fn alert_step(&mut self, ctx: &mut MeshCtx<'_>) -> bool {
        let Some(slot) = self.alerts.head() else {
            return false;
        };
        let now = ctx.millis();
        if !self.alerts.head_is_due(now) {
            return false;
        }
        let n = self.acl.len();
        let t = self.alerts.trigger_mut(slot);
        if t.attempt >= MAX_ATTEMPTS {
            // Attempts used up (or answered): try the next contact.
            t.curr_contact_idx += 1;
            let idx = t.curr_contact_idx;
            let pri = t.pri;
            let Some(contact) = usize::try_from(idx).ok().filter(|&i| i < n) else {
                self.alerts.pop_head(); // no more contacts to try
                return true;
            };
            let mask = if pri == AlertPriority::High {
                PERM_RECV_ALERTS_HI
            } else {
                PERM_RECV_ALERTS_LO
            };
            if self
                .acl
                .get_by_idx(contact)
                .is_some_and(|c| c.permissions & mask != 0)
            {
                // A unique timestamp per contact.
                let ts = self.unique.next(&*ctx.rtc());
                self.alerts.begin_contact(slot, ts);
                self.send_alert(ctx, slot, contact);
                return false;
            }
            return true; // this contact does not want it: the next one is tried at once
        }
        match usize::try_from(t.curr_contact_idx).ok().filter(|&i| i < n) {
            Some(contact) => self.send_alert(ctx, slot, contact),
            // The contact list changed while waiting for the ACK: cancel, the next pass moves on.
            None => t.attempt = MAX_ATTEMPTS,
        }
        false
    }

    /// Serves the alert queue until nothing more is due.
    pub(crate) fn run_alerts(&mut self, ctx: &mut MeshCtx<'_>) {
        // Each step that returns true consumes a contact or an alert, so this ends.
        while self.alert_step(ctx) {}
    }
}

/// Writes `[ch][type][min][max][avg]`; returns the bytes written (0 if it does not fit).
fn write_min_max_avg(dest: &mut [u8], d: &MinMaxAvg) -> usize {
    let sz = LppData::data_size(d.lpp_type);
    if dest.len() < 2 + 3 * sz {
        return 0;
    }
    dest[0] = d.channel;
    dest[1] = d.lpp_type;
    let mut ofs = 2;
    for v in [d.min, d.max, d.avg] {
        ofs += put_rounded(&mut dest[ofs..], v, d.lpp_type);
    }
    ofs
}

/// `copyTelemWithoutGPS` (MeshCore 1.19): copies the LPP records of `lpp` but the `LPP_GPS`
/// ones into `dest`; returns the bytes written. A truncated last record ends the copy.
pub(crate) fn copy_telem_without_gps(dest: &mut [u8], lpp: &[u8]) -> usize {
    let (mut i, mut n) = (0, 0);
    while i + 2 < lpp.len() {
        let sz = 2 + LppData::data_size(lpp[i + 1]);
        if i + sz > lpp.len() || n + sz > dest.len() {
            break; // truncated record (or no room, which a packet-sized buffer never hits)
        }
        if lpp[i + 1] != LPP_GPS {
            dest[n..n + sz].copy_from_slice(&lpp[i..i + sz]);
            n += sz;
        }
        i += sz;
    }
    n
}

/// `hasGPSDelta` (MeshCore 1.19): whether a subscription's min-delta list watches `LPP_GPS`.
pub(crate) fn has_gps_delta(deltas: &[u8]) -> bool {
    let mut i = 0;
    while i + 2 < deltas.len() {
        if deltas[i + 1] == LPP_GPS {
            return true;
        }
        i += 2 + LppData::data_size(deltas[i + 1]);
    }
    false
}

/// `findTelemValue`: the first value of `channel` and `ty` in an LPP buffer.
pub(crate) fn find_telem_value(buf: &[u8], channel: u8, ty: u8) -> Option<f32> {
    let mut i = 0;
    while i + 2 < buf.len() {
        let (ch, t) = (buf[i], buf[i + 1]);
        i += 2;
        let sz = LppData::data_size(t);
        if ch == channel && t == ty {
            return LppData::get_float(
                buf.get(i..).unwrap_or_default(),
                sz,
                LppData::multiplier(t),
                LppData::is_signed(t),
            );
        }
        i += sz;
    }
    None
}

/// `telemHasChanged`: whether any value a subscriber watches moved by more than its minimum
/// delta since the snapshot. When one did, the snapshot is replaced by the current values of
/// all watched channels.
///
/// `min_deltas` is a list of `[channel][type][delta]` records, the delta in the type's own
/// encoding. A record that does not fit in `min_deltas_len` ends the list (upstream would read
/// past it).
pub(crate) fn telem_has_changed(s: &mut SensorExtra, lpp: &[u8]) -> bool {
    let len = usize::from(s.min_deltas_len).min(s.min_deltas.len());
    let mut changed = false;
    let mut i = 0;
    while i + 2 < len {
        let (ch, t) = (s.min_deltas[i], s.min_deltas[i + 1]);
        let sz = LppData::data_size(t);
        if i + 2 + sz > len {
            break;
        }
        let (mult, signed) = (LppData::multiplier(t), LppData::is_signed(t));
        let min_delta = LppData::get_float(&s.min_deltas[i + 2..len], sz, mult, signed);
        let prev = LppData::get_float(&s.prev_telem[i + 2..len], sz, mult, signed);
        if let (Some(min_delta), Some(pv)) = (min_delta, prev) {
            let v = find_telem_value(lpp, ch, t).unwrap_or(0.0);
            if (v - pv).abs() > min_delta {
                changed = true;
            }
        }
        i += 2 + sz;
    }
    if changed {
        // Snapshot the watched values for the next reading.
        let mut i = 0;
        while i + 2 < len {
            let (ch, t) = (s.min_deltas[i], s.min_deltas[i + 1]);
            let sz = LppData::data_size(t);
            if i + 2 + sz > len {
                break;
            }
            s.prev_telem[i] = ch;
            s.prev_telem[i + 1] = t;
            let v = find_telem_value(lpp, ch, t).unwrap_or(0.0);
            // The same rounding as the telemetry itself.
            put_rounded(&mut s.prev_telem[i + 2..len], v, t);
            i += 2 + sz;
        }
    }
    changed
}

impl MeshHandler for SensorMesh {
    /// The sensor never forwards, whatever `disable_fwd` holds.
    fn allow_packet_forward(&mut self, _ctx: &mut MeshCtx<'_>, _p: &Packet) -> bool {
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
            // An entry without a secret cannot be a sender.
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
        _secret: &[u8; 32],
        data: &[u8],
    ) {
        self.on_peer_data(ctx, p, ty, sender, data);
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
        let ms = ctx.millis();
        if let Some(c) = self.acl.get_by_idx_mut(usize::from(sender)) {
            let mut new_path = [0u8; MAX_PATH_SIZE];
            let new_len = copy_path(&mut new_path, path, path_len);
            let bytes = usize::from(new_len & 0x3F) * (usize::from(new_len >> 6) + 1);
            let changed = new_len != c.out_path_len || new_path[..bytes] != c.out_path[..bytes];
            c.out_path_len = new_len;
            c.out_path[..bytes].copy_from_slice(&new_path[..bytes]);
            c.last_activity = now;
            // Only a changed admin path is worth a flash write.
            if c.is_admin() && changed {
                self.arm_acl_save(ms);
            }
        }
        false // no reciprocal path
    }

    fn on_ack_recv(&mut self, _ctx: &mut MeshCtx<'_>, _p: &Packet, ack: u32) -> bool {
        // An ACK for an alert is for this node: it is not retransmitted.
        self.alerts.on_ack(ack)
    }

    fn on_advert_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        id: &Identity,
        ts: u32,
        _app_data: &[u8],
    ) {
        // The sensor keeps no neighbour table: adverts only feed the time sync.
        let share = p.has_transport_codes() && p.transport_codes == [0, 0];
        // The signature was verified before this hook. Share rebroadcasts replay stale stored
        // adverts and would churn the sender's tenure.
        if !share {
            let now = ctx.millis();
            self.timesync
                .note_advert(&id.pub_key, ts, p.path_hash_count(), now);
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
        if len < 6 || p.payload[0] & 0xF0 != CTL_TYPE_NODE_DISCOVER_REQ {
            return;
        }
        let filter = p.payload[1];
        let tag = read_u32(&p.payload[2..6]);
        let since = if len >= 10 {
            read_u32(&p.payload[6..10])
        } else {
            0
        };
        if filter & (1 << ADV_TYPE_SENSOR) != 0 && self.prefs.discovery_mod_timestamp >= since {
            let prefix_only = p.payload[0] & 1 != 0;
            let mut data = [0u8; 6 + PUB_KEY_SIZE];
            data[0] = CTL_TYPE_NODE_DISCOVER_RESP | ADV_TYPE_SENSOR;
            data[1] = p.snr_q4 as u8;
            data[2..6].copy_from_slice(&tag.to_le_bytes());
            data[6..].copy_from_slice(&ctx.self_id().identity().pub_key);
            let n = if prefix_only { 6 + 8 } else { 6 + PUB_KEY_SIZE };
            if let Some(h) = ctx.create_control_data(&data[..n]) {
                // Widened x4: several nodes answer the same request.
                let airtime = ctx.airtime_ms(2 + n);
                let max = flood_jitter_max_ms(airtime, self.flood_factor);
                let delay = (20 + ctx.rng().next_int(0, max + 1)) * 4;
                ctx.send_zero_hop(h, None, delay);
            }
        }
    }
}
