//! `RoomMesh`: the room server's mesh handler (ZephCore `app/RoomServerMesh.cpp`).
//!
//! It holds the prefs, ACL, regions, post ring, login limiter and timers, answers logins and
//! requests, takes posts and runs the push engine. It runs inside `ZcPolicy`. Anything that
//! needs the mesh, the board or the radio (status, telemetry, the CLI) is queued as a [`Job`]
//! and run by the role after `mesh.poll`.
//!
//! Logging: nothing here logs frame bytes, keys, passwords or post text.
//!
//! Every received frame goes to the uplink hook `A` (raw, then decoded), as the repeater's do.
//! [`NoUplink`] makes both calls nothing.

use heapless::{Deque, Vec};
use meshcore::acl::{
    ClientAcl, OUT_PATH_UNKNOWN, PERM_ACL_ADMIN, PERM_ACL_GUEST, PERM_ACL_READ_WRITE,
    PERM_ACL_ROLE_MASK,
};
use meshcore::advert::{ADV_TYPE_ROOM, AdvertDataBuilder};
use meshcore::consts::{
    MAX_ADVERT_DATA_SIZE, MAX_PACKET_PAYLOAD, MAX_PATH_SIZE, PAYLOAD_TYPE_ACK,
    PAYLOAD_TYPE_ANON_REQ, PAYLOAD_TYPE_REQ, PAYLOAD_TYPE_RESPONSE, PAYLOAD_TYPE_TXT_MSG,
    ROUTE_TYPE_TRANSPORT_FLOOD,
};
use meshcore::crypto::sha256_into;
use meshcore::dispatcher::ERR_EVENT_DIAG1;
use meshcore::envelope::Envelope;
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::mesh::{MAX_SEARCH_RESULTS, MeshCtx, MeshHandler, max_reply_len};
use meshcore::packet::Packet;
use meshcore::pool::PacketHandle;
use meshcore::region::{MAX_REGION_ENTRIES, REGION_DENY_FLOOD, RegionEntry, RegionMap};
use meshcore::time::{RtcClock, UniqueTime};
use meshcore::transport_key::{TRANSPORT_KEY_SIZE, TransportKey, TransportKeyStore};
use meshcore::txt::{
    TXT_TYPE_CLI_COMMAND, TXT_TYPE_CLI_DATA, TXT_TYPE_PLAIN, TXT_TYPE_SIGNED_PLAIN, c_str,
    is_text_then_padding, is_valid_utf8_text_and_padding, is_zero_padding,
};
use zeroize::Zeroize;

use super::posts::Posts;
use super::{
    FIRMWARE_VER_LEVEL, JOB_QUEUE_DEPTH, LAZY_ACL_WRITE_DELAY_MS, MAX_PUSH_FAILURES,
    POST_SYNC_DELAY_SECS, PUSH_ACK_TIMEOUT_FACTOR_MS, PUSH_ACK_TIMEOUT_FLOOD_MS,
    PUSH_NOTIFY_DELAY_MS, PUSH_TIMEOUT_BASE_MS, SYNC_PUSH_INTERVAL_MS,
};
use crate::board::{Board, TelemetryLpp};
use crate::cli::{CliCaps, RegionState};
use crate::effects::{ModemConfig, SaveMask};
use crate::ext::rate_limiter::RateLimiter;
use crate::ext::timesync::MeshTimeSync;
use crate::policy::{ZcConfigSource, ZcPolicyConfig};
use crate::prefs::{NodePrefs, cstr_bytes};
use crate::role::Slot;
use crate::roles::repeater::{SERVER_RESPONSE_DELAY_MS, TXT_ACK_DELAY_MS};
use crate::roles::server::low_batt::LowBattery;
use crate::roles::server::owner::owner_info_reply;
use crate::roles::server::pktlog::PacketLog;
use crate::roles::server::scope::{reply_delay_ms, send_flood_scoped};
use crate::roles::server::{
    ClockAnchor, PwMatch, ReplyEchoGuard, ReplyScope, ScopeChoice, Secret, StatsInput, TsFlush,
    admin_last, choose_reply_scope, copy_path, is_due, is_own_reply, is_unscoped_flood,
    match_password, note_reply, read_u32,
};
use crate::uplink::addon::{NoUplink, UplinkHook};

const REQ_TYPE_GET_STATUS: u8 = 0x01;
const REQ_TYPE_KEEP_ALIVE: u8 = 0x02;
const REQ_TYPE_GET_TELEMETRY_DATA: u8 = 0x03;
const REQ_TYPE_GET_ACCESS_LIST: u8 = 0x05;
const REQ_TYPE_GET_OWNER_INFO: u8 = 0x07;

const TELEM_CHANNEL_SELF: u8 = 1;
/// `sizeof(ServerStats)`.
const STATS_LEN: usize = 52;
/// `RESP_SERVER_LOGIN_OK`.
const RESP_SERVER_LOGIN_OK: u8 = 0;
/// Delay between the multi-ack and the ack that follows it.
const MULTI_ACK_SPACING_MS: u32 = 300;

/// What a queued job is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobKind {
    /// A `REQ` (status, telemetry, ACL, owner info).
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
    /// Most bytes the reply to a REQ may have ([`max_reply_len`] of the request).
    pub(crate) reply_max: usize,
    pub(crate) scope: ReplyScope,
    /// REQ: the payload after the timestamp. CLI: the command text.
    pub(crate) data: Vec<u8, MAX_PACKET_PAYLOAD>,
}

impl Drop for Job {
    fn drop(&mut self) {
        // A command can carry a password.
        self.data.as_mut_slice().zeroize();
    }
}

/// Milliseconds from `now` until `deadline` (0 if it has passed).
fn until(now: u32, deadline: u32) -> u32 {
    if is_due(now, deadline) {
        0
    } else {
        deadline.wrapping_sub(now)
    }
}

/// The room server's mesh handler; `A` is the uplink it feeds.
#[derive(Debug)]
pub struct RoomMesh<A = NoUplink> {
    pub(crate) prefs: NodePrefs,
    /// The low-battery mode; its eco lies over the prefs.
    pub(crate) low_batt: LowBattery,
    /// Set by [`init`](Self::init); a [`Slot`] because `CliCaps` has niches.
    caps: Slot<CliCaps>,
    fw_version: Option<&'static str>,
    build_date: Option<&'static str>,
    manufacturer: Option<&'static str>,
    pub(crate) acl: ClientAcl,
    pub(crate) regions: RegionState,
    key_store: TransportKeyStore,
    default_scope: TransportKey,
    pub(crate) posts: Posts,
    next_client_idx: usize,
    pub(crate) next_push: u32,
    num_posted: u16,
    num_post_pushes: u16,
    /// The lazy ACL write (`dirty_contacts_expiry`).
    pub(crate) dirty_acl_at: Option<u32>,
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
    /// Admin timestamps not yet in the sidecar file.
    pub(crate) ts_flush: TsFlush,
    login_fail_limiter: RateLimiter,
    /// Logins whose password was not compared because the failed-login limit was spent (ZephCore
    /// only logs them): refused, or let in as a guest by an open room.
    pub(crate) login_rate_limited: u32,
    /// The last CLI replies, refused when they come back as commands.
    pub(crate) reply_echo: ReplyEchoGuard,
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
    /// Mesh time sync, forward-only: post timestamps order the clients' sync.
    pub(crate) timesync: MeshTimeSync,
    /// The uplink: every received frame is offered to it.
    pub(crate) uplink: A,
}

impl<A> ZcConfigSource for RoomMesh<A> {
    fn zc_config(&self) -> ZcPolicyConfig {
        ZcPolicyConfig::from_prefs(&self.prefs, None)
    }
    // Half the pool: a room pushes posts to every client, and repeats nothing for others. Its only
    // forwards are the `flood.retry` resends of its own packets.
    fn forward_reserve(&self, pool: usize) -> usize {
        pool / 2
    }
}

impl<A: UplinkHook> RoomMesh<A> {
    /// A handler of which every byte is zero (but for what `uplink` holds), so a role holding
    /// it can live in `.bss`. Not usable until [`init`](Self::init) has run.
    pub(crate) const fn blank(uplink: A) -> Self {
        Self {
            prefs: NodePrefs::BLANK,
            low_batt: LowBattery::new(),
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
            posts: Posts::new(),
            next_client_idx: 0,
            next_push: 0,
            num_posted: 0,
            num_post_pushes: 0,
            dirty_acl_at: None,
            anchor: ClockAnchor::new(),
            sign_anchor: ClockAnchor::new(),
            live_lat: 0.0,
            live_lon: 0.0,
            ts_flush: TsFlush::new(),
            login_fail_limiter: RateLimiter::new(0, 0),
            login_rate_limited: 0,
            reply_echo: ReplyEchoGuard::new(),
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
            uplink,
        }
    }

    /// Sets the non-zero state of a [`blank`](Self::blank) handler (build facts, region
    /// wildcard, the login limit), in place. Prefs, ACL and regions are loaded by the caller.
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
        self.login_fail_limiter = RateLimiter::new(4, 180);
    }

    /// Moves the wall-clock-anchored bookkeeping by a clock step of `delta` seconds
    /// (`timeSyncTick`): the clients' `last_activity` (0 is the unset sentinel and stays; a
    /// result at or below 0 becomes 1), and the failed-login window is forgotten. Post
    /// timestamps stay: the sync is forward-only and they order the clients' sync.
    pub(crate) fn shift_clock_bookkeeping(&mut self, delta: i64) {
        let mut i = 0;
        while let Some(c) = self.acl.get_by_idx_mut(i) {
            if c.last_activity != 0 {
                let shifted = i64::from(c.last_activity) + delta;
                c.last_activity = if shifted > 0 {
                    u32::try_from(shifted).unwrap_or(u32::MAX)
                } else {
                    1
                };
            }
            i += 1;
        }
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

    /// Logins whose password was not compared, the failed-login limit being spent, so far.
    pub fn login_rate_limited(&self) -> u32 {
        self.login_rate_limited
    }

    /// Posts stored so far, wrapping (`n_posted`).
    pub fn num_posted(&self) -> u16 {
        self.num_posted
    }

    /// Posts pushed so far, wrapping (`n_post_push`).
    pub fn num_post_pushes(&self) -> u16 {
        self.num_post_pushes
    }

    /// A strictly increasing wall-clock timestamp (`getCurrentTimeUnique`).
    pub(crate) fn next_unique(&mut self, rtc: &dyn RtcClock) -> u32 {
        self.unique.next(rtc)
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

    /// Arms the lazy ACL write unless one is already pending
    /// (`if (!dirty_contacts_expiry) dirty_contacts_expiry = futureMillis(5000)`).
    pub(crate) fn arm_acl_write(&mut self, now_ms: u32) {
        if self.dirty_acl_at.is_none() {
            self.dirty_acl_at = Some(now_ms.wrapping_add(LAZY_ACL_WRITE_DELAY_MS));
        }
    }

    /// Whether the ACL files on flash are behind: a lazy ACL write (a `setperm`, a login) is
    /// pending, or a client timestamp changed. A halt must not lose either.
    pub(crate) fn acl_owed(&self) -> bool {
        self.dirty_acl_at.is_some() || self.ts_flush.is_dirty()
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

    fn reply_scope(&mut self, p: &Packet) -> ReplyScope {
        let key = self
            .recv_region(p)
            .filter(|r| !r.is_wildcard())
            .and_then(|r| {
                let mut k = [TransportKey::default(); 1];
                (RegionMap::<MAX_REGION_ENTRIES>::transport_keys_for(
                    &mut self.key_store,
                    &r,
                    &mut k,
                ) > 0)
                    .then_some(k[0])
            });
        ReplyScope {
            key,
            unscoped_flood: is_unscoped_flood(p),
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

    // ---- adverts -------------------------------------------------------------------------

    fn advert_data(&self, out: &mut [u8; MAX_ADVERT_DATA_SIZE]) -> usize {
        let b = AdvertDataBuilder::new(ADV_TYPE_ROOM).name(cstr_bytes(&self.prefs.node_name));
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

    // ---- posts and the push engine -------------------------------------------------------

    fn store_post(&mut self, author: &[u8; 32], text: &[u8], rtc_unique: u32, now_ms: u32) {
        self.posts.store(author, text, rtc_unique);
        self.next_push = now_ms.wrapping_add(PUSH_NOTIFY_DELAY_MS);
        self.num_posted = self.num_posted.wrapping_add(1);
    }

    /// `addSystemPost`: a post by the room itself. Empty text is ignored. `rtc_unique` is
    /// [`next_unique`](Self::next_unique) of the wall clock.
    pub(crate) fn add_system_post(
        &mut self,
        self_id: &Identity,
        text: &str,
        rtc_unique: u32,
        now_ms: u32,
    ) {
        if text.is_empty() {
            return;
        }
        self.store_post(&self_id.pub_key, text.as_bytes(), rtc_unique, now_ms);
    }

    /// `processAck`: the client whose pushed post this ACK confirms moves on.
    fn process_ack(&mut self, ack: u32) -> bool {
        let mut i = 0;
        while let Some(c) = self.acl.get_by_idx_mut(i) {
            let room = &mut c.extra.room;
            if room.pending_ack != 0 && room.pending_ack == ack {
                room.pending_ack = 0; // so the next push can happen
                room.push_failures = 0;
                room.sync_since = room.push_post_timestamp;
                return true;
            }
            i += 1;
        }
        false
    }

    /// How long to wait for the ACK of a push along a stored path of this encoded length.
    fn push_ack_timeout_ms(out_path_len: u8) -> u32 {
        if out_path_len == OUT_PATH_UNKNOWN {
            PUSH_ACK_TIMEOUT_FLOOD_MS
        } else {
            let hops = u32::from(out_path_len & 63);
            PUSH_TIMEOUT_BASE_MS + PUSH_ACK_TIMEOUT_FACTOR_MS * (hops + 1)
        }
    }

    /// Whether a text from this node to `to` is still in the send queue. Pushes are encrypted, so
    /// a CLI reply to that client, or a text to one with the same first key byte, counts too: the
    /// push then only waits for that packet to leave as well. So does a `flood.retry` resend, which
    /// is queued as a forward but is a copy of the push. Texts of others are never in the queue: a
    /// room does not repeat them (`allow_packet_forward`).
    fn text_queued_for(ctx: &MeshCtx<'_>, to: &Identity) -> bool {
        let addr = [to.pub_key[0], ctx.self_id().identity().pub_key[0]];
        (0..ctx.outbound_total())
            .filter_map(|i| ctx.outbound_packet(i))
            .any(|p| p.payload_type() == PAYLOAD_TYPE_TXT_MSG && p.payload[..2] == addr)
    }

    /// `pushPostToClient` for the client at `idx`.
    fn push_post(&mut self, ctx: &mut MeshCtx<'_>, idx: usize, post: &super::PostInfo) {
        let Some(c) = self.acl.get_by_idx(idx) else {
            return;
        };
        let (id, secret) = (c.id, Secret(c.shared_secret));
        let out = (c.out_path_len != OUT_PATH_UNKNOWN).then_some((c.out_path, c.out_path_len));

        let mut buf = [0u8; MAX_PACKET_PAYLOAD];
        buf[..4].copy_from_slice(&post.post_timestamp.to_le_bytes());
        let mut attempt = [0u8; 1];
        // A different byte per retry makes the packet hash, and so the ACK, different.
        ctx.rng().fill_bytes(&mut attempt);
        buf[4] = (TXT_TYPE_SIGNED_PLAIN << 2) | (attempt[0] & 3);
        buf[5..9].copy_from_slice(&post.author[..4]);
        let text = post.text_bytes();
        buf[9..9 + text.len()].copy_from_slice(text);
        let len = 9 + text.len();

        let mut ack = [0u8; 4];
        sha256_into(&mut ack, &[&buf[..len], &id.pub_key]);
        let now = ctx.millis();
        let Some(h) = ctx.create_datagram(
            PAYLOAD_TYPE_TXT_MSG,
            &id,
            &secret.0,
            &buf[..len],
            Envelope::V1,
        ) else {
            if let Some(c) = self.acl.get_by_idx_mut(idx) {
                c.extra.room.pending_ack = 0;
            }
            return;
        };
        match out {
            None => {
                let scope = self.default_scope;
                send_flood_scoped(ctx, &scope, h, 0, self.prefs.path_hash_mode.wrapping_add(1));
            }
            Some((path, path_len)) => ctx.send_direct(h, &path, path_len, 0),
        }
        if let Some(c) = self.acl.get_by_idx_mut(idx) {
            let timeout = Self::push_ack_timeout_ms(c.out_path_len);
            c.extra.room.pending_ack = u32::from_le_bytes(ack);
            c.extra.room.push_post_timestamp = post.post_timestamp;
            c.extra.room.ack_timeout = now.wrapping_add(timeout);
        }
        self.num_post_pushes = self.num_post_pushes.wrapping_add(1);
    }

    /// The push engine of `loop()`: once `next_push` has passed, expire unACKed pushes and
    /// serve one client round-robin. Unlike ZephCore's, it never queues a push to a client while
    /// one is still in the send queue: on a busy channel the copies would fill the packet pool.
    pub(crate) fn run_push(&mut self, ctx: &mut MeshCtx<'_>) {
        let now = ctx.millis();
        let n = self.acl.len();
        if !is_due(now, self.next_push) || n == 0 {
            return;
        }
        let mut i = 0;
        while let Some(c) = self.acl.get_by_idx_mut(i) {
            if c.extra.room.pending_ack != 0 && is_due(now, c.extra.room.ack_timeout) {
                if Self::text_queued_for(ctx, &c.id) {
                    // The client cannot have heard it yet: wait again, and it is no failure.
                    let timeout = Self::push_ack_timeout_ms(c.out_path_len);
                    c.extra.room.ack_timeout = now.wrapping_add(timeout);
                } else {
                    let room = &mut c.extra.room;
                    room.push_failures = room.push_failures.saturating_add(1);
                    room.pending_ack = 0;
                }
            }
            i += 1;
        }
        // The list can have shrunk since the last tick (a `setperm` removal).
        let idx = self.next_client_idx % n;
        let mut did_push = false;
        if let Some(c) = self.acl.get_by_idx(idx)
            && c.extra.room.pending_ack == 0
            && c.last_activity != 0
            && c.extra.room.push_failures < MAX_PUSH_FAILURES
            // A login or keep-alive clears `pending_ack` with the push still queued.
            && !Self::text_queued_for(ctx, &c.id)
        {
            let rtc_now = ctx.rtc().now();
            let post = self
                .posts
                .next_for(
                    &c.id.pub_key,
                    c.extra.room.sync_since,
                    rtc_now,
                    POST_SYNC_DELAY_SECS,
                )
                .copied();
            if let Some(post) = post {
                self.push_post(ctx, idx, &post);
                did_push = true;
            }
        }
        self.next_client_idx = (idx + 1) % n;
        let wait = if did_push {
            SYNC_PUSH_INTERVAL_MS
        } else {
            SYNC_PUSH_INTERVAL_MS / 8
        };
        self.next_push = now.wrapping_add(wait);
    }

    /// `msUntilNextPush`: when the push engine next has work. It acts only once `next_push` has
    /// passed, so this is the later of that and the moment some client has something for it: a
    /// push can go now, an in-flight push reaches its timeout, or a post clears the
    /// [`POST_SYNC_DELAY_SECS`] gate. `None` when no client has anything.
    pub(crate) fn ms_until_next_push(&self, now_ms: u32, rtc_now: u32) -> Option<u32> {
        let mut work: Option<u32> = None;
        let mut sooner = |t: u32| work = Some(work.map_or(t, |w| w.min(t)));
        'clients: for c in self.acl.iter() {
            let room = &c.extra.room;
            if room.pending_ack != 0 {
                sooner(until(now_ms, room.ack_timeout));
                continue;
            }
            if c.last_activity == 0 || room.push_failures >= MAX_PUSH_FAILURES {
                continue;
            }
            for p in self.posts.iter() {
                if p.post_timestamp == 0
                    || p.post_timestamp <= room.sync_since
                    || p.author == c.id.pub_key
                {
                    continue;
                }
                let eligible_at = p.post_timestamp.saturating_add(POST_SYNC_DELAY_SECS);
                if rtc_now >= eligible_at {
                    sooner(0);
                    break 'clients;
                }
                sooner((eligible_at - rtc_now).saturating_mul(1000));
            }
        }
        let w = work?;
        Some(w.max(until(now_ms, self.next_push)))
    }

    // ---- login ---------------------------------------------------------------------------

    /// The login of an `ANON_REQ`: `[ts u32][sync_since u32][password..NUL]`.
    fn handle_login(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        sender: &Identity,
        secret: &[u8; 32],
        data: &[u8],
    ) {
        // A password is text, then zero padding; anything else is dropped before it can move a
        // client's timestamp.
        if data.len() < 8 || !is_text_then_padding(&data[8..], false) {
            return;
        }
        let (sender_ts, sender_sync_since) = (read_u32(data), read_u32(&data[4..]));
        let text = c_str(&data[8..]);
        let now_rtc = ctx.rtc().now();
        let now_ms = ctx.millis();

        // A blank password: the sender must already be a known client.
        let known = text.is_empty() && self.acl.get_client(&sender.pub_key).is_some();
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
            let blocked = self.login_fail_limiter.blocked(now_rtc) && !admin_entry;
            // An open room (`allow.read.only`) lets everyone in as a guest, so it refuses nobody
            // while the limit is spent: no password is compared, and the sender is a guest.
            let open = self.prefs.allow_read_only != 0;
            // A guest without a password loses nothing, so only the others count.
            if blocked && !(open && text.is_empty()) {
                self.login_rate_limited = self.login_rate_limited.saturating_add(1);
            }
            if blocked && !open {
                return;
            }
            // Zero-padded, full-width constant-time compare (strnlen caps at 15).
            let mut admin_pw = [0u8; 16];
            let mut guest_pw = [0u8; 16];
            let a = cstr_bytes(&self.prefs.password);
            admin_pw[..a.len().min(15)].copy_from_slice(&a[..a.len().min(15)]);
            let g = cstr_bytes(&self.prefs.guest_password);
            guest_pw[..g.len().min(15)].copy_from_slice(&g[..g.len().min(15)]);
            // An empty admin password disables admin login (in `match_password`). An empty
            // guest password disables guest access instead of matching an empty request
            // (`guest_password[0] == 0`); `allow_read_only` is the way to run an open room.
            let guest_set = guest_pw[0] != 0;
            let matched = if blocked {
                PwMatch::None
            } else {
                match_password(text, &admin_pw, &guest_pw)
            };
            admin_pw.zeroize();
            guest_pw.zeroize();
            let perms = match matched {
                PwMatch::Admin => PERM_ACL_ADMIN,
                PwMatch::Guest if guest_set => PERM_ACL_READ_WRITE,
                // No password is no guess.
                _ if open && (blocked || text.is_empty()) => PERM_ACL_GUEST,
                _ => {
                    // A wrong password counts against the limit, in an open room too, where the
                    // reply says whether a guess was right; once it is spent, `blocked` above
                    // keeps every password from being compared until the window ends.
                    if !self.login_fail_limiter.allow(now_rtc) {
                        self.login_rate_limited = self.login_rate_limited.saturating_add(1);
                    }
                    if !open {
                        return;
                    }
                    PERM_ACL_GUEST
                }
            };

            // The replay check comes before the entry is added, so a refused login evicts
            // nobody. An admin login must also beat the trusted clock floor. A key with no
            // entry is held to the marks it left when it was evicted.
            let last = self.acl.get_client(&sender.pub_key).map_or_else(
                || self.acl.forgotten_timestamp(&sender.pub_key),
                |c| c.last_timestamp,
            );
            let is_admin_login = perms == PERM_ACL_ADMIN
                || self
                    .acl
                    .get_client(&sender.pub_key)
                    .is_some_and(|c| c.is_admin());
            let newest = if is_admin_login {
                admin_last(last, self.anchor.floor(now_rtc, now_ms))
            } else {
                last
            };
            if sender_ts <= newest {
                return; // possible replay
            }
            // A guest (read-only) login may only evict another guest, never a member or an
            // admin; with no guest to evict it is refused.
            let entry = if perms == PERM_ACL_GUEST {
                self.acl.put_guest_client(sender)
            } else {
                self.acl.put_client(sender, 0)
            };
            let Some(client) = entry else {
                return;
            };
            // What a save stores that a login can change: the role, sync_since, the secret.
            let prev_perms = client.permissions;
            let prev_sync_since = client.extra.room.sync_since;
            let secret_changed = client.shared_secret != *secret;

            client.advance_timestamp(sender_ts);
            // A password login clears a forged request mark.
            client.last_req_timestamp = sender_ts;
            if perms == PERM_ACL_ADMIN || client.is_admin() {
                self.ts_flush.note(now_ms);
            }
            client.extra.room.sync_since = sender_sync_since;
            client.extra.room.pending_ack = 0;
            client.extra.room.push_failures = 0;
            client.last_activity = now_rtc;
            // The role only ever escalates (guest < read-only < read-write < admin): a login
            // with a weaker password, or any password under `allow.read.only`, must not demote
            // an existing member or admin. Lowering a role is `setperm`'s job.
            if perms & PERM_ACL_ROLE_MASK > client.permissions & PERM_ACL_ROLE_MASK {
                client.permissions &= !PERM_ACL_ROLE_MASK;
                client.permissions |= perms;
            }
            client.shared_secret = *secret;

            // A member logging in again with nothing new would rewrite an identical ACL, and a
            // guest is never saved.
            if perms != PERM_ACL_GUEST
                && (client.permissions != prev_perms
                    || client.extra.room.sync_since != prev_sync_since
                    || secret_changed)
            {
                self.arm_acl_write(now_ms);
            }
        } else {
            // A blank re-login of a known client proves no password, so it never moves
            // `last_timestamp` (the mark of posts, CLI and login) and never lowers the request
            // mark (only a password login clears a forged one); a fresh one raises the request
            // mark to its own timestamp. One at or below the marks is a replay and gets no reply
            // (so no path return echoing its outer path). An admin's must also beat the clock
            // floor.
            let floor = self.anchor.floor(now_rtc, now_ms);
            let Some(client) = self.acl.get_client_mut(&sender.pub_key) else {
                return;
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
                return; // possible replay
            }
            client.last_blank_timestamp = sender_ts;
            client.last_req_timestamp = client.last_req_timestamp.max(sender_ts);
            if client.is_admin() {
                self.ts_flush.note(now_ms);
            }
        }

        let is_flood = p.is_route_flood();
        let Some(client) = self.acl.get_client_mut(&sender.pub_key) else {
            return;
        };
        // Every accepted login, a blank re-login included, marks the client active (MeshCore
        // 1.19): pushes skip a client never active, so after a reboot a blank re-login resumes
        // them at once.
        client.last_activity = now_rtc;
        if is_flood {
            client.out_path_len = OUT_PATH_UNKNOWN; // need to rediscover the path
        }
        let (perms, admin) = (client.permissions, client.is_admin());
        let csecret = Secret(client.shared_secret);
        let out = (client.out_path_len != OUT_PATH_UNKNOWN)
            .then_some((client.out_path, client.out_path_len));

        let now = self.unique.next(&*ctx.rtc());
        let mut reply = [0u8; 13];
        reply[..4].copy_from_slice(&now.to_le_bytes());
        reply[4] = RESP_SERVER_LOGIN_OK;
        reply[5] = 0; // legacy: recommended keep-alive interval
        reply[6] = if admin {
            1
        } else if perms == 0 {
            2
        } else {
            0
        };
        reply[7] = perms;
        ctx.rng().fill_bytes(&mut reply[8..12]);
        reply[12] = FIRMWARE_VER_LEVEL;

        // Let the RESPONSE land before pushing.
        self.next_push = now_ms.wrapping_add(PUSH_NOTIFY_DELAY_MS);

        let scope = self.reply_scope(p);
        let hash_size = p.path_hash_size();
        if is_flood {
            if let Some(h) = ctx.create_path_return(
                &sender.pub_key,
                &csecret.0,
                &p.path,
                p.path_len,
                PAYLOAD_TYPE_RESPONSE,
                &reply,
                Envelope::V1,
            ) {
                self.send_flood_reply(ctx, h, SERVER_RESPONSE_DELAY_MS, hash_size, &scope);
            }
        } else if let Some(h) = ctx.create_datagram(
            PAYLOAD_TYPE_RESPONSE,
            sender,
            &csecret.0,
            &reply,
            Envelope::V1,
        ) {
            self.send_to_client(ctx, h, out, SERVER_RESPONSE_DELAY_MS, hash_size, &scope);
        }
        reply.zeroize();
    }

    // ---- requests --------------------------------------------------------------------------

    /// Runs a REQ job's checks and builds the reply body into `reply[4..]`; returns the reply
    /// length (0 = nothing to send).
    pub(crate) fn handle_req_job(
        &mut self,
        job: &Job,
        stats: &StatsInput,
        board: &mut dyn Board,
        reply: &mut [u8; MAX_PACKET_PAYLOAD],
    ) -> usize {
        let Some(client) = self.acl.get_client(&job.client.pub_key) else {
            return 0;
        };
        // The replay window was checked and advanced when the request arrived.
        let (admin, perms) = (client.is_admin(), client.permissions);
        self.handle_request(admin, perms, job, stats, board, reply)
    }

    /// `handleRequest`; `job.data` is the request after the timestamp.
    fn handle_request(
        &mut self,
        admin: bool,
        perms: u8,
        job: &Job,
        st: &StatsInput,
        board: &mut dyn Board,
        reply: &mut [u8; MAX_PACKET_PAYLOAD],
    ) -> usize {
        let (ts, payload) = (job.ts, &job.data[..]);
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
                // Saturated, as upstream 26e43890.
                let dd = st.direct_dups.min(0xFFFF) as u16;
                let fd = st.flood_dups.min(0xFFFF) as u16;
                b[44..46].copy_from_slice(&dd.to_le_bytes());
                b[46..48].copy_from_slice(&fd.to_le_bytes());
                b[48..50].copy_from_slice(&self.num_posted.to_le_bytes());
                b[50..52].copy_from_slice(&self.num_post_pushes.to_le_bytes());
                4 + STATS_LEN
            }
            REQ_TYPE_GET_TELEMETRY_DATA => {
                // The first reserved byte is the inverse mask to apply to the permissions.
                let mut mask = !payload.get(1).copied().unwrap_or(0);
                // Whole records that fit the reply after its timestamp.
                let mut lpp = TelemetryLpp::with_max(job.reply_max.saturating_sub(4));
                let _ = lpp.add_voltage(TELEM_CHANNEL_SELF, f32::from(st.battery_mv) / 1000.0);
                if perms & PERM_ACL_ROLE_MASK == PERM_ACL_GUEST {
                    mask = 0; // just the base telemetry
                }
                let _ = board.query_sensors(mask, &mut lpp);
                if let Some(t) = st.temperature_c.filter(|t| !t.is_nan()) {
                    let _ = lpp.add_temperature(TELEM_CHANNEL_SELF, t);
                }
                let b = lpp.as_bytes();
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
            REQ_TYPE_GET_OWNER_INFO => {
                owner_info_reply(self.fw_version(), &self.prefs, job.reply_max, reply)
            }
            _ => 0,
        }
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

    /// Sends the reply text of a CLI job (`TXT_TYPE_CLI_DATA`). The command got no ACK. The
    /// reply goes out after [`reply_delay_ms`].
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
            self.send_to_client(
                ctx,
                h,
                out,
                reply_delay_ms(job.is_flood, out.is_none()),
                job.hash_size,
                &job.scope,
            );
        }
        temp.zeroize();
    }

    /// The ACK of a post: flood when no path is known, else (multi-ack and) ACK direct.
    fn send_post_ack(
        &self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        ack: u32,
        out: Option<([u8; MAX_PATH_SIZE], u8)>,
        scope: &ReplyScope,
    ) {
        match out {
            None => {
                if let Some(h) = ctx.create_ack(ack) {
                    self.send_flood_reply(ctx, h, TXT_ACK_DELAY_MS, p.path_hash_size(), scope);
                }
            }
            Some((path, len)) => {
                let mut d = TXT_ACK_DELAY_MS;
                if self.extra_ack_transmit_count() > 0 {
                    if let Some(h) = ctx.create_multi_ack(ack, 1) {
                        ctx.send_direct(h, &path, len, d);
                    }
                    d += MULTI_ACK_SPACING_MS;
                }
                if let Some(h) = ctx.create_ack(ack) {
                    ctx.send_direct(h, &path, len, d);
                }
            }
        }
    }

    /// A text message from a client: a post, or a CLI command from an admin.
    fn on_text(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        idx: usize,
        data: &[u8],
        job_template: Job,
    ) {
        let Some(client) = self.acl.get_by_idx(idx) else {
            return;
        };
        let (id, admin, raw_last) = (client.id, client.is_admin(), client.last_timestamp);
        // Admin messages must also beat the clock floor.
        let last_ts = if admin {
            admin_last(raw_last, self.anchor.floor(ctx.rtc().now(), ctx.millis()))
        } else {
            raw_last
        };
        let guest = client.permissions & PERM_ACL_ROLE_MASK == PERM_ACL_GUEST;
        // One of our own CLI replies coming back with the hash bytes swapped.
        let own_reply = is_own_reply(&self.reply_echo, client, data);
        let out = (client.out_path_len != OUT_PATH_UNKNOWN)
            .then_some((client.out_path, client.out_path_len));
        let flags = data[4] >> 2;
        let ts = read_u32(data);
        if !matches!(
            flags,
            TXT_TYPE_PLAIN | TXT_TYPE_CLI_DATA | TXT_TYPE_CLI_COMMAND
        ) {
            return;
        }
        // A command or post is valid UTF-8 text, then zero padding (MeshCore 1.19; the byte
        // after the NUL may be the attempt number, and a post may carry ZephCore's padding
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
        let is_cli = flags != TXT_TYPE_PLAIN;
        let is_retry = ts == raw_last;
        // A full queue: the sender retries with the same timestamp, so the window stays.
        if is_cli && admin && !is_retry && self.jobs.is_full() {
            return;
        }
        let now_rtc = ctx.rtc().now();
        let now_ms = ctx.millis();
        if let Some(c) = self.acl.get_by_idx_mut(idx) {
            c.advance_timestamp(ts);
            c.last_activity = now_rtc;
            c.extra.room.push_failures = 0; // the peer is alive: resume pushes
            if admin {
                self.ts_flush.note(now_ms);
            }
        }
        let text = c_str(&data[5..]);

        if is_cli {
            // Admin CLI over the air; CLI replies are sent as text, not ACKed.
            if admin && !is_retry {
                let mut job = job_template;
                job.kind = JobKind::Cli;
                let _ = job.data.extend_from_slice(text);
                let _ = self.jobs.push_back(job);
            }
        } else if !guest {
            // A post. A read-only guest cannot post and gets no ACK.
            if !is_retry {
                let unique = self.unique.next(&*ctx.rtc());
                self.store_post(&id.pub_key, text, unique, now_ms);
            }
            let mut ack = [0u8; 4];
            sha256_into(&mut ack, &[&data[..5 + text.len()], &id.pub_key]);
            self.send_post_ack(ctx, p, u32::from_le_bytes(ack), out, &job_template.scope);
        }
    }

    /// A keep-alive: re-syncs the client and, if a path is known, ACKs with the unsynced count.
    fn on_keep_alive(&mut self, ctx: &mut MeshCtx<'_>, idx: usize, data: &[u8]) {
        // The optional `forceSince`; absent bytes are zero, as the ACK hash below needs.
        let head = keep_alive_head(data);
        let force_since = read_u32(&head[5..9]);
        let Some(c) = self.acl.get_by_idx_mut(idx) else {
            return;
        };
        if force_since > 0 {
            c.extra.room.sync_since = force_since;
        }
        c.extra.room.pending_ack = 0;
        // Only answered over a known path, with the unsynced count appended so the client knows
        // posts are waiting.
        if c.out_path_len == OUT_PATH_UNKNOWN {
            return;
        }
        let (id, sync_since) = (c.id, c.extra.room.sync_since);
        let (path, path_len) = (c.out_path, c.out_path_len);
        let mut ack = [0u8; 4];
        sha256_into(&mut ack, &[&head, &id.pub_key]);
        let count = self.posts.unsynced_count(&id.pub_key, sync_since);
        if let Some(h) = ctx.create_ack(u32::from_le_bytes(ack)) {
            let pk = ctx.packet_mut(&h);
            let at = usize::from(pk.payload_len);
            if at < MAX_PACKET_PAYLOAD {
                pk.payload[at] = count;
                pk.payload_len += 1;
            }
            ctx.send_direct(h, &path, path_len, SERVER_RESPONSE_DELAY_MS);
        }
    }

    /// A REQ or text from a known client.
    fn on_peer_data(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        ty: u8,
        sender: u16,
        data: &[u8],
    ) {
        let idx = usize::from(sender);
        let Some(client) = self.acl.get_by_idx(idx) else {
            return;
        };
        let id = client.id;
        let admin = client.is_admin();
        let last_req = client.last_req_timestamp;
        let is_text = ty == PAYLOAD_TYPE_TXT_MSG && data.len() > 5;
        let is_req = ty == PAYLOAD_TYPE_REQ && data.len() >= 5;
        let own_reply = is_req && is_own_reply(&self.reply_echo, client, data);
        if !is_text && !is_req {
            return;
        }
        let mut job = Job {
            kind: JobKind::Req,
            client: id,
            ts: read_u32(data),
            is_flood: p.is_route_flood(),
            hash_size: p.path_hash_size(),
            path: [0; MAX_PATH_SIZE],
            path_len: p.path_len,
            reply_max: max_reply_len(p),
            scope: self.reply_scope(p),
            data: Vec::new(),
        };
        let pl = p.path_byte_len().min(MAX_PATH_SIZE);
        job.path[..pl].copy_from_slice(&p.path[..pl]);

        if is_text {
            self.on_text(ctx, p, idx, data, job);
            return;
        }
        let ts = job.ts;
        // A request or keep-alive must be newer than the last request (see below). Requests
        // keep their own mark, so a request (perhaps forged,
        // by guessing the 16-bit MAC) cannot lock a member out of posting, login or CLI. An
        // admin's must also beat the clock floor. One of our own CLI replies relabelled as a
        // request is refused.
        let newest = if admin {
            admin_last(last_req, self.anchor.floor(ctx.rtc().now(), ctx.millis()))
        } else {
            last_req
        };
        // A request must be strictly newer than the mark (ZephCore 1.19.0: a repeated one was
        // taken twice before, so it is now answered once). That also keeps a replayed keep-alive
        // with `forceSince` from rewinding the client's sync point.
        // A keep-alive of 6 to 8 bytes (a cut `forceSince`) is refused before the mark moves:
        // only a bare 5-byte one or one with the whole 4-byte value is taken.
        let is_ka = data[4] == REQ_TYPE_KEEP_ALIVE;
        if is_ka && data.len() != 5 && data.len() < 9 {
            return; // neither a bare keep-alive nor one with a whole `forceSince`
        }
        if ts <= newest || own_reply {
            return; // possible replay
        }
        // A keep-alive is 9 bytes, then zero padding; anything else is dropped before it can
        // set sync_since or the mark.
        if data[4] == REQ_TYPE_KEEP_ALIVE && data.len() > 9 && !is_zero_padding(&data[9..]) {
            return;
        }
        let keep_alive = data[4] == REQ_TYPE_KEEP_ALIVE && p.is_route_direct();
        if !keep_alive && self.jobs.is_full() {
            return; // the sender retries
        }
        let now_rtc = ctx.rtc().now();
        if let Some(c) = self.acl.get_by_idx_mut(idx) {
            c.last_req_timestamp = ts;
            c.last_activity = now_rtc;
            c.extra.room.push_failures = 0;
            if admin {
                self.ts_flush.note(ctx.millis());
            }
        }
        if keep_alive {
            self.on_keep_alive(ctx, idx, data);
        } else {
            let _ = job.data.extend_from_slice(&data[4..]);
            let _ = self.jobs.push_back(job);
        }
    }
}

/// A keep-alive's first 9 bytes (type, `forceSince`), zero-extended when the plaintext is
/// shorter. The ACK hash covers all 9 bytes, and `forceSince` is read from `[5..9]`.
pub(super) fn keep_alive_head(data: &[u8]) -> [u8; 9] {
    let mut head = [0u8; 9];
    let n = data.len().min(9);
    head[..n].copy_from_slice(&data[..n]);
    head
}

impl<A: UplinkHook> MeshHandler for RoomMesh<A> {
    /// A room server is an endpoint: it never forwards transit traffic.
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
            // An entry without a secret (a refused login) cannot be a sender: a zero key would
            // make its MAC forgeable.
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
        extra_type: u8,
        extra: &[u8],
    ) -> bool {
        let now = ctx.rtc().now();
        if let Some(c) = self.acl.get_by_idx_mut(usize::from(sender)) {
            c.out_path_len = copy_path(&mut c.out_path, path, path_len);
            c.last_activity = now;
        }
        // The PATH carried an ACK as well.
        if extra_type == PAYLOAD_TYPE_ACK && extra.len() >= 4 {
            self.process_ack(read_u32(extra));
        }
        false // no reciprocal path
    }

    fn on_ack_recv(&mut self, _ctx: &mut MeshCtx<'_>, _p: &Packet, ack: u32) -> bool {
        // True: the ACK was for this node, so it is not retransmitted.
        self.process_ack(ack)
    }

    fn on_advert_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        id: &Identity,
        ts: u32,
        _app_data: &[u8],
    ) {
        // The signature was verified before this hook. Share rebroadcasts replay stale stored
        // adverts and would churn the sender's tenure.
        if p.has_transport_codes() && p.transport_codes == [0, 0] {
            return;
        }
        let now = ctx.millis();
        self.timesync
            .note_advert(&id.pub_key, ts, p.path_hash_count(), now);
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
            self.handle_login(ctx, p, sender, secret, data);
        }
    }

    /// The uplink keeps the frame for the decoded call that follows.
    fn log_rx_raw(&mut self, snr: f32, rssi: f32, raw: &[u8]) {
        self.pktlog.note_rssi(rssi);
        self.uplink.on_rx_raw(snr, rssi, raw);
    }

    /// The uplink publishes the frame, stamped with the wall clock the role handed it before
    /// the poll.
    fn log_rx(&mut self, p: &Packet, len: usize, score: f32) {
        self.pktlog.push_rx(p, len, score);
        let epoch = self.uplink.rx_clock();
        self.uplink.on_rx(p, score, epoch);
    }

    /// `logTx`.
    fn log_tx(&mut self, p: &Packet, len: usize) {
        self.pktlog.push_tx(p, len);
    }

    /// `logTxFail`.
    fn log_tx_fail(&mut self, p: &Packet, len: usize) {
        self.pktlog.push_tx_fail(p, len);
    }
}
