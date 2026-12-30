//! The room server role: `Mesh<R>` plus `ZcPolicy<RoomMesh>` (ZephCore `app/RoomServerMesh.cpp`
//! and `src/main_room_server.cpp`).
//!
//! One [`Role::on_event`] pass services, in ZephCore's order: console lines, the mesh poll, the
//! post push engine, the advert, radio and lazy ACL timers, the maintenance pass and the queued
//! remote requests and commands. Requests that need the mesh, board or radio (status,
//! telemetry) and remote CLI commands are queued by the mesh hooks (depth 4) and run after the
//! poll.
//!
//! Posts live in RAM only: they are lost on reboot, as in both
//! references. Files are the repeater's (`/lfs/repeater/`): a repeater and a room server on one
//! board share identity, prefs and ACL.
//!
//! The uplink is a hook `A` ([`UplinkHook`]), wired as the repeater's: every received frame
//! goes to it, it reads and writes its settings with the role's storage
//! ([`SaveMask::UPLINK`]), it gets the `uplink.*` and `mqtt*` console commands first, and its
//! periodic work runs after the maintenance pass with the trusted clock. Its status says
//! `repeat` off: a room server never forwards. ZephCore has no room-server uplink. The
//! default, [`NoUplink`], compiles all of that out.
//!
//! Not in this role: GPS and the packet log file.

mod handler;
mod host;
mod posts;
#[cfg(test)]
mod tests;

use heapless::String;
use meshcore::dispatcher::{ERR_EVENT_STARTRX_TIMEOUT, Wake};
use meshcore::identity::Identity;
use meshcore::mesh::Mesh;
use meshcore::radio::Radio;
use meshcore::rng::CryptoRng;
use meshcore::time::TimeSource;
use zeroize::{Zeroize, Zeroizing};

pub use self::handler::RoomMesh;
pub use self::posts::{MAX_POST_TEXT_LEN, MAX_UNSYNCED_POSTS, PostInfo};

use self::handler::JobKind;
use self::host::Host;
use crate::cli::{self, Role as CliRole};
use crate::cli_console::{CliConsole, ConsoleInput, begin_reply, finish_reply};
use crate::datastore::ServerStore;
use crate::effects::{Effects, ModemConfig, RadioChange, RebootKind, SaveMask};
use crate::ext::timesync::MeshTimeSync;
use crate::policy::ZcPolicy;
use crate::prefs::{NodePrefs, cstr_bytes};
use crate::radio_ctl::CadVisit;
use crate::role::{
    BootCfg, BootInPlace, BootReport, DumpSink, MeshEvent, Persist, Role, RoleInfo, RoleKind,
    SaveFailed, Slot, Sys,
};
use crate::roles::radio_glue::{CadSync, boot_radio_policy};
use crate::roles::server::uplink as server_uplink;
use crate::roles::server::{
    boot_server_identity, boot_server_prefs, boot_tx_guard, clear_stale_marker, gather_stats,
    is_due, publish_tx_gate, warn_default_password,
};
use crate::storage::{Storage, StoreError};
use crate::tx_guard::TxGuard;
use crate::uplink::addon::{NoUplink, UplinkHook};
use crate::uplink::below_sign_ceiling;

/// Remote requests and commands queued between two polls.
pub const JOB_QUEUE_DEPTH: usize = 4;
/// Most posts kept is [`MAX_UNSYNCED_POSTS`]; a push waits this long after a post or a login so
/// the RESPONSE or ACK lands first (`PUSH_NOTIFY_DELAY_MILLIS`; upstream 2000).
pub const PUSH_NOTIFY_DELAY_MS: u32 = 1000;
/// Time between two pushes that sent something (`SYNC_PUSH_INTERVAL`); an idle tick waits an
/// eighth of it.
pub const SYNC_PUSH_INTERVAL_MS: u32 = 1200;
/// How long a flooded push waits for its ACK (`PUSH_ACK_TIMEOUT_FLOOD`).
pub const PUSH_ACK_TIMEOUT_FLOOD_MS: u32 = 12_000;
/// Fixed part of a direct push's ACK timeout (`PUSH_TIMEOUT_BASE`).
pub const PUSH_TIMEOUT_BASE_MS: u32 = 4000;
/// Per-hop part of a direct push's ACK timeout (`PUSH_ACK_TIMEOUT_FACTOR`).
pub const PUSH_ACK_TIMEOUT_FACTOR_MS: u32 = 2000;
/// A post is pushed only this many wall-clock seconds after it was stored
/// (`POST_SYNC_DELAY_SECS`; upstream 6).
pub const POST_SYNC_DELAY_SECS: u32 = 2;
/// The lazy ACL write delay (`LAZY_CONTACTS_WRITE_DELAY`).
pub const LAZY_ACL_WRITE_DELAY_MS: u32 = 5000;
/// Consecutive unACKed pushes after which a client is skipped until it is active again.
pub const MAX_PUSH_FAILURES: u8 = 3;
/// `FIRMWARE_VER_LEVEL` in the login reply.
const FIRMWARE_VER_LEVEL: u8 = 2;

/// The first advert after boot is sent this long after it (ZephCore waits for a GPS fix).
const INITIAL_ADVERT_DELAY_MS: u32 = 10_000;
/// Its own delay (`sendSelfAdvertisement(500, false)`).
const INITIAL_ADVERT_SEND_DELAY_MS: u32 = 500;
/// `tempradio` is applied after this, so the CLI reply can leave first.
const TEMP_RADIO_DELAY_MS: u32 = 2000;
/// Longest `tempradio` timeout, in minutes (the CLI refuses a longer one).
const MAX_TEMP_RADIO_MINS: u32 = crate::effects::TEMPRADIO_MAX_MINS;

/// A room server; `A` is its uplink ([`NoUplink`] for none).
#[derive(Debug)]
pub struct RoomServerRole<R: Radio, A = NoUplink> {
    mesh: Mesh<R>,
    zc: ZcPolicy<RoomMesh<A>>,
    console: CliConsole,
    wake: Wake,
    last_ms: u32,
    /// The wall clock at the end of the last step, to estimate "now" in `next_deadline`.
    last_rtc: u32,
    uptime_ms: u64,
    /// The role-side effects collected since the last step, kept as separate fields because
    /// `Effects` holds niche-encoded options and so is not all-zero when empty. Taken (and reset)
    /// at the end of [`Role::on_event`].
    out_save: SaveMask,
    out_reboot: Slot<RebootKind>,
    out_power_off: bool,
    /// Restart to wait for the battery (the low-battery mode).
    out_hibernate: bool,
    out_factory_reset: bool,
    /// Stream the packet log after the saves (a local `log`).
    out_dump_log: bool,
    /// The transmit guard (\"no preset = no transmit\").
    tx: TxGuard,
    /// The CAD offset and base last seen (the shadow `Dispatcher::maintenance` keeps).
    cad: CadSync,
}

/// Overwrites the text of a CLI reply (it can echo a password or key) before it is dropped.
fn wipe<const N: usize>(reply: String<N>) {
    reply.into_bytes().as_mut_slice().zeroize();
}

fn modem_of(p: &NodePrefs) -> ModemConfig {
    ModemConfig {
        freq_mhz: p.freq,
        bw_khz: p.bw,
        sf: p.sf,
        cr: p.cr,
    }
}

/// `save` without the ACL bit (the ACL write is lazy, see [`RoomMesh::arm_acl_write`]).
fn without_acl(save: SaveMask) -> SaveMask {
    [
        SaveMask::PREFS,
        SaveMask::CONTACTS,
        SaveMask::CHANNELS,
        SaveMask::IDENTITY,
        SaveMask::BONDS,
        SaveMask::REGIONS,
        SaveMask::BLOBS,
        SaveMask::UPLINK,
    ]
    .into_iter()
    .filter(|b| save.contains(*b))
    .fold(SaveMask::NONE, SaveMask::union)
}

impl<R: Radio> RoomServerRole<R> {
    /// A role without an uplink of which every byte is zero, `const` so a platform can place
    /// it in `.bss` and fill it with [`BootInPlace::boot_in_place`]. Does not touch `radio`.
    pub const fn blank(radio: R) -> Self {
        Self::with_uplink(radio, NoUplink)
    }

    /// Loads (or generates and saves) the identity, loads prefs, ACL and regions, applies the
    /// radio settings via `sys.radio`, sets the CLI caps from `cfg` and arms the advert timers.
    ///
    /// A node still named `Room` (or `Repeater`, or unnamed) gets `Room-XXXXXXXX` from the first
    /// four bytes of its public key (ZephCore uses the hardware device id). A damaged regions
    /// file keeps the records read before the damage.
    ///
    /// `id_rng` is used only to generate a new identity.
    ///
    /// This builds the role on the stack; firmware uses [`blank`](Self::blank) and
    /// [`BootInPlace::boot_in_place`] instead.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] only on a device error, or [`StoreError::Io`] if the random source
    /// cannot produce a usable key in 100 tries.
    pub async fn boot<S: Storage>(
        radio: R,
        s: &mut S,
        cfg: &BootCfg,
        sys: &mut Sys<'_>,
        id_rng: &mut dyn CryptoRng,
    ) -> Result<(Self, BootReport), StoreError> {
        let mut role = Self::blank(radio);
        let report = role.boot_in_place(s, cfg, sys, id_rng).await?;
        Ok((role, report))
    }
}

impl<R: Radio, A: UplinkHook> RoomServerRole<R, A> {
    /// [`blank`](RoomServerRole::blank) with an uplink: every byte zero but for what `radio`
    /// and `uplink` hold.
    pub const fn with_uplink(radio: R, uplink: A) -> Self {
        Self {
            mesh: Mesh::blank(radio),
            zc: ZcPolicy::new(RoomMesh::blank(uplink)),
            console: CliConsole::new(),
            wake: Wake::Now,
            last_ms: 0,
            last_rtc: 0,
            uptime_ms: 0,
            out_save: SaveMask::NONE,
            out_reboot: Slot::Empty,
            out_power_off: false,
            out_hibernate: false,
            out_factory_reset: false,
            out_dump_log: false,
            tx: TxGuard::new(),
            cad: CadSync::new(),
        }
    }

    /// The mesh handler (ACL, posts, regions, timers).
    pub fn handler(&self) -> &RoomMesh<A> {
        self.zc.inner()
    }

    /// The uplink.
    pub fn uplink(&self) -> &A {
        &self.zc.inner().uplink
    }

    /// The uplink, mutably (for example to set the broker cap before boot).
    pub fn uplink_mut(&mut self) -> &mut A {
        &mut self.zc.inner_mut().uplink
    }

    /// The mesh.
    pub fn mesh(&self) -> &Mesh<R> {
        &self.mesh
    }

    /// The mesh, mutably.
    pub fn mesh_mut(&mut self) -> &mut Mesh<R> {
        &mut self.mesh
    }

    /// The policy wrapper (contention tracker and handler).
    pub fn policy(&self) -> &ZcPolicy<RoomMesh<A>> {
        &self.zc
    }

    fn tick_uptime(&mut self, now: u32) {
        self.uptime_ms += u64::from(now.wrapping_sub(self.last_ms));
        self.last_ms = now;
    }

    fn uptime_secs(&self) -> u32 {
        (self.uptime_ms / 1000) as u32
    }

    fn poll(&mut self, sys: &mut Sys<'_>) {
        if A::PRESENT {
            // The time of the frames this poll receives.
            let now = sys.env.rtc.now();
            self.zc.inner_mut().uplink.set_rx_clock(now);
        }
        // The clocks of the packet log's lines and flush timer, as in the repeater.
        let now_ms = sys.env.ms.millis();
        let epoch = sys.env.rtc.now();
        self.zc.inner_mut().pktlog.set_clock(epoch, now_ms);
        self.wake = self.mesh.poll(&mut self.zc, &mut sys.env);
    }

    /// Takes the role-side fields of `fx` and keeps the rest for the driver.
    fn apply_fx(&mut self, fx: Effects, sys: &mut Sys<'_>) {
        let now = sys.env.ms.millis();
        // `setperm` asks for an ACL write; ZephCore defers it by 5 s (`dirty_contacts_expiry`).
        let mut save = fx.save;
        if save.contains(SaveMask::ACL) {
            self.zc.inner_mut().arm_acl_write(now);
            save = without_acl(save);
        }
        self.out_save |= save;
        if let Some(r) = fx.reboot.or(self.out_reboot.as_ref().copied()) {
            self.out_reboot = Slot::Full(r);
        }
        self.out_power_off |= fx.power_off;
        self.out_factory_reset |= fx.factory_reset;

        if let Some(a) = fx.advert {
            self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
                zc.inner_mut().send_self_advert(ctx, a.delay_ms, a.flood);
            });
        }
        // `discover_neighbors` is a repeater command; the room's CLI never sets it.
        match fx.radio_reconfigure {
            Some(RadioChange::TxPower(dbm)) => sys.radio.set_tx_power(dbm),
            Some(RadioChange::Temporary {
                config,
                timeout_mins,
            }) => {
                let h = self.zc.inner_mut();
                let at = now.wrapping_add(TEMP_RADIO_DELAY_MS);
                h.set_radio_at = Some(at);
                h.pending_radio = Some(config);
                h.revert_radio_at =
                    Some(at.wrapping_add(timeout_mins.min(MAX_TEMP_RADIO_MINS) * 60 * 1000));
            }
            // The prefs hold the new preset for the next boot; the radio keeps running.
            Some(RadioChange::KeepRunning(_)) => self.tx.mark_configured(),
            None => {}
        }
        self.publish_tx_gate(sys);
    }

    /// `timeSyncTick`: evaluates the sync when it is due, steps the clock forward and moves the
    /// wall-clock-anchored bookkeeping with it.
    fn time_sync_tick(&mut self, sys: &mut Sys<'_>) {
        let now_ms = sys.env.ms.millis();
        let h = self.zc.inner_mut();
        // Keeps the uptime counted while the sync is off or quiet.
        h.timesync.touch(now_ms);
        if h.prefs.meshtimesync == 0 {
            return;
        }
        let Some(t) = h.timesync.run_tick(now_ms, sys.env.rtc.now()).new_time else {
            return;
        };
        let delta = h.timesync.last_step_delta();
        if sys.env.rtc.set(t, TimeSource::MeshConsensus).is_err() {
            return;
        }
        // Only a step the clock took, and shows, may end the advert hold.
        h.timesync.note_mesh_step_taken(now_ms, sys.env.rtc.now());
        // A backward verdict is slewed: the clock does not jump, so nothing moves with it.
        if delta > 0 {
            h.shift_clock_bookkeeping(delta);
        }
    }

    /// A validated GPS fix and the device's own GPS switch: the fix sets the wall clock (a
    /// trusted source: it re-anchors the admin replay floor and arms the mesh time sync's
    /// suppression, like a manual set) and becomes the live position; the switch goes to the prefs.
    fn gps_step(&mut self, sys: &mut Sys<'_>) {
        let p = crate::gps::poll(sys, &self.zc.inner().timesync);
        let now_ms = sys.env.ms.millis();
        let h = self.zc.inner_mut();
        let clock = sys.env.rtc.now();
        crate::gps::track_unvouched(&*sys.board, &mut h.timesync, now_ms, clock);
        if let Some(f) = p.fix {
            h.live_lat = f.lat;
            h.live_lon = f.lon;
            if let Some(t) = f.clock {
                // A time set on an unset clock and not vouched for yet (`AppliedFix::vouched`)
                // moves neither the admin replay floor nor what is signed, and leaves the mesh
                // time sync free to correct it.
                if f.vouched {
                    h.anchor.set(t, now_ms);
                    // An earlier time is slewed to: what is signed never goes back with it.
                    // Signed with only up to two years after the build, as on a warm reset.
                    if below_sign_ceiling(t, h.timesync.build_epoch()) {
                        h.sign_anchor.set_slewed(t, now_ms, f.step_secs < 0);
                    }
                    h.timesync.note_manual_sync(now_ms);
                }
                // As the mesh time sync does: a real forward step moves the clock-anchored
                // bookkeeping with it. A second of drift does not (it would reset the login
                // limiters), and an earlier time is slewed to, so the clock does not jump.
                if f.step_secs > 2 {
                    h.shift_clock_bookkeeping(f.step_secs);
                }
            }
        }
        if let Some(on) = p.toggled {
            h.prefs.gps_enabled = u8::from(on);
            self.out_save |= SaveMask::PREFS;
        }
    }

    /// The low-battery mode, at the end of a step.
    fn low_batt_step(&mut self, sys: &mut Sys<'_>) {
        let now = sys.env.ms.millis();
        let h = self.zc.inner_mut();
        let cells = h.caps().battery_cells();
        let r = h.low_batt.step(now, cells, &mut h.prefs, &mut *sys.board);
        if r.save_prefs {
            h.pending_save |= SaveMask::PREFS;
        }
        self.out_hibernate |= r.hibernate;
    }

    /// The node goes down on purpose after this step: what is saved lazily is saved now.
    fn halting(&self) -> bool {
        self.out_reboot.as_ref().is_some() || self.out_power_off || self.out_hibernate
    }

    fn service_console(&mut self, sys: &mut Sys<'_>) {
        loop {
            let paste = server_uplink::pasting(&self.zc.inner().uplink);
            let Some(input) = self.console.poll_input(&mut *sys.console, paste) else {
                break;
            };
            begin_reply(&mut *sys.console);
            let mut reply = String::<{ cli::LOCAL_REPLY_MAX }>::new();
            let fx = match input {
                ConsoleInput::Abort => {
                    server_uplink::abort_paste(&mut self.zc.inner_mut().uplink, &mut reply)
                        .unwrap_or(Effects::NONE)
                }
                ConsoleInput::Line(mut line) => {
                    let uptime = self.uptime_secs();
                    let fx = match self.uplink_command(&line, 0, &mut reply, sys) {
                        Some(fx) => fx,
                        None => {
                            let mut host = Host::new(&mut self.mesh, &mut self.zc, sys, uptime, 0);
                            cli::handle_bytes_no_filter(&line, 0, &mut reply, &mut host)
                        }
                    };
                    line.as_mut_slice().zeroize();
                    fx
                }
            };
            self.apply_fx(fx, sys);
            // A `log` reply waits for the file, which is streamed after the saves.
            if self.zc.inner_mut().pktlog.hold_reply(&reply) {
                self.out_dump_log = true;
                // The file must hold the buffered lines before it is read.
                self.out_save |= SaveMask::PKTLOG;
            } else {
                finish_reply(&mut *sys.console, &reply);
            }
            wipe(reply);
        }
    }

    fn run_push(&mut self, sys: &mut Sys<'_>) {
        self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
            zc.inner_mut().run_push(ctx);
        });
    }

    /// Offers a command to the uplink first (see [`server_uplink::command`]).
    fn uplink_command<const N: usize>(
        &mut self,
        cmd: &[u8],
        sender_ts: u32,
        reply: &mut String<N>,
        sys: &mut Sys<'_>,
    ) -> Option<Effects> {
        if !A::PRESENT {
            return None;
        }
        let h = self.zc.inner_mut();
        let loading = h.regions.load.is_active();
        server_uplink::command(
            &mut h.uplink,
            loading,
            cmd,
            sender_ts,
            reply,
            &mut *sys.console,
        )
    }

    /// The uplink's periodic work: the status timer, the brokers that came up, the login
    /// tokens, and a network time reading, which sets the clock as a trusted source.
    fn service_uplink(&mut self, sys: &mut Sys<'_>) {
        if !A::PRESENT || !self.zc.inner().uplink.enabled() {
            return;
        }
        let now = sys.env.ms.millis();
        let wall = sys.env.rtc.now();
        let uptime = self.uptime_secs();
        let h = self.zc.inner();
        let (model, version) = (h.manufacturer(), h.fw_version());
        // A room server never forwards.
        let f = server_uplink::status_facts(
            &mut self.mesh,
            sys,
            &h.prefs,
            model,
            version,
            false,
            uptime,
            wall,
        );
        let h = self.zc.inner_mut();
        let trusted = h.sign_anchor.trusted_now(wall, now);
        h.uplink.set_name(cstr_bytes(&h.prefs.node_name));
        let (sntp, _next) = h.uplink.service(now, trusted, self.mesh.self_id(), &f);
        if let Some(s) = sntp
            && let Some(step) = server_uplink::apply_network_time(
                s,
                now,
                sys,
                &mut h.uplink,
                &mut h.anchor,
                &mut h.sign_anchor,
                &mut h.timesync,
            )
            && step > 2
        {
            // As a GPS fix does: a real forward step moves the clock-anchored bookkeeping with it.
            h.shift_clock_bookkeeping(step);
        }
    }

    /// Publishes the transmit gate to the radio (see [`crate::tx_guard`]).
    fn publish_tx_gate(&self, sys: &mut Sys<'_>) {
        let h = self.zc.inner();
        let temp_running = h.revert_radio_at.is_some() && h.set_radio_at.is_none();
        publish_tx_gate(&self.tx, &h.prefs, temp_running, &mut *sys.radio);
    }

    /// After the dispatch: relaxes CAD once TX starvation was reported, and saves the prefs when
    /// the radio's CAD offset or base changed (`onCadOffsetChanged`).
    fn cad_step(&mut self, sys: &mut Sys<'_>) {
        if self.cad.radio_restarted(&*sys.radio) {
            self.mesh.add_err_flags(ERR_EVENT_STARTRX_TIMEOUT);
        }
        let relax = self.zc.take_cad_relax();
        let h = self.zc.inner_mut();
        if self.cad.step(relax, &mut h.prefs, &mut *sys.radio) {
            h.pending_save |= SaveMask::PREFS;
        }
    }

    fn run_timers(&mut self, sys: &mut Sys<'_>) {
        let now = sys.env.ms.millis();
        let h = self.zc.inner_mut();
        if h.set_radio_at.is_some_and(|t| is_due(now, t)) {
            h.set_radio_at = None;
            if let Some(cfg) = h.pending_radio.take() {
                // The base peak is per preset: a different one starts at its own base, the same
                // one keeps the learned offset (`setRadioOverride`).
                let new_preset = sys.radio.modem().is_some_and(|(c, _)| c != cfg);
                sys.radio.set_modem(cfg);
                sys.radio.cad_visit(CadVisit::Begin { new_preset });
            }
        }
        if h.revert_radio_at.is_some_and(|t| is_due(now, t)) {
            h.revert_radio_at = None;
            sys.radio.set_modem(modem_of(&h.prefs));
            sys.radio.cad_visit(CadVisit::End);
        }
        if h.dirty_acl_at.is_some_and(|t| is_due(now, t)) {
            h.dirty_acl_at = None;
            h.pending_save |= SaveMask::ACL;
        }
        let initial = h.initial_advert_at.is_some_and(|t| is_due(now, t));
        if initial {
            h.initial_advert_at = None;
        }
        let periodic = h.next_flood_advert.is_some_and(|t| is_due(now, t))
            || h.next_local_advert.is_some_and(|t| is_due(now, t));
        // No automatic advert while the clock's GPS time is not vouched for: it would date the
        // node's identity with a time nobody confirmed. Not for more than a day, though, nor
        // once the mesh stepped the clock to agree with it (`advert_hold_released`).
        let held = crate::gps::time_unvouched(&*sys.board) && !h.timesync.advert_hold_released(now);
        let release = !held && h.advert_held;
        if initial || periodic || release {
            let initial = initial.then_some(INITIAL_ADVERT_SEND_DELAY_MS);
            self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
                zc.inner_mut().run_advert_timers(ctx, initial, held);
            });
        }
    }

    fn run_jobs(&mut self, sys: &mut Sys<'_>) {
        while let Some(job) = self.zc.inner_mut().jobs.pop_front() {
            match job.kind {
                JobKind::Req => {
                    let uptime = self.uptime_secs();
                    let st = gather_stats(&mut self.mesh, sys, uptime);
                    let mut reply = Zeroizing::new([0u8; meshcore::consts::MAX_PACKET_PAYLOAD]);
                    let n =
                        self.zc
                            .inner_mut()
                            .handle_req_job(&job, &st, &mut *sys.board, &mut reply);
                    if n > 0 {
                        self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
                            zc.inner_mut().send_req_reply(ctx, &job, &reply[..n]);
                        });
                    }
                }
                JobKind::Cli => {
                    // An earlier command in the queue may have revoked this admin.
                    let admin = self
                        .zc
                        .inner()
                        .acl
                        .get_client(&job.client.pub_key)
                        .is_some_and(|c| c.is_admin());
                    // Admin commands also need a timestamp inside the clock floor.
                    let (rtc_now, now_ms) = (sys.env.rtc.now(), sys.env.ms.millis());
                    let floor = self.zc.inner_mut().anchor.floor(rtc_now, now_ms);
                    if !admin || job.ts < floor {
                        continue;
                    }
                    let mut reply = String::<{ cli::REMOTE_REPLY_MAX }>::new();
                    let uptime = self.uptime_secs();
                    // Timestamp 0 would run as a local command; a remote one never is.
                    let ts = job.ts.max(1);
                    let fx = match self.uplink_command(&job.data, ts, &mut reply, sys) {
                        Some(fx) => fx,
                        None => {
                            let mut host = Host::new(&mut self.mesh, &mut self.zc, sys, uptime, ts);
                            cli::handle_bytes_no_filter(&job.data, ts, &mut reply, &mut host)
                        }
                    };
                    self.apply_fx(fx, sys);
                    self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
                        zc.inner_mut().send_cli_reply(ctx, &job, &reply);
                    });
                    // An admin command is rare: write the timestamps now, so a recorded command
                    // cannot be replayed after a reboot.
                    // (A lazy ACL write already pending carries them.)
                    let h = self.zc.inner();
                    if h.ts_flush.is_dirty() && h.dirty_acl_at.is_none() {
                        self.out_save |= SaveMask::ACL;
                    }
                    wipe(reply);
                }
            }
        }
    }
}

impl<R: Radio, A: UplinkHook, S: Storage> BootInPlace<S> for RoomServerRole<R, A> {
    /// See [`RoomServerRole::boot`]. On an error the role is left half-filled and must not be run.
    async fn boot_in_place(
        &mut self,
        storage: &mut S,
        cfg: &BootCfg,
        sys: &mut Sys<'_>,
        id_rng: &mut dyn CryptoRng,
    ) -> Result<BootReport, StoreError> {
        crate::storage::warn_unmountable(&*storage, &mut *sys.console);
        let mut store = ServerStore::new(&mut *storage, cfg.build);
        let (id, source) = boot_server_identity(&mut store, &mut *id_rng).await?;

        let mut caps = cfg.cli_caps;
        caps.role = CliRole::RoomServer;
        let handler = self.zc.inner_mut();
        handler.init(caps, cfg.firmware_version, cfg.build_date, cfg.manufacturer);
        // Forward-only: post timestamps order the clients' sync, so the clock never steps back.
        // A wall clock before the build time counts as dead.
        handler.timesync = MeshTimeSync::new(true).with_build_epoch(cfg.build_epoch);

        handler.prefs = NodePrefs::room(&cfg.build);
        let load = boot_server_prefs(&mut store, &mut handler.prefs, "Room", id.identity()).await?;
        boot_tx_guard(&mut store, &load, &mut self.tx, &mut *sys.console).await;

        warn_default_password(&handler.prefs, &mut *sys.console);
        // The reply-echo guard is saved with the ACL, so a reboot does not forget the replies.
        let mut echo = [0u8; crate::roles::server::ReplyEchoGuard::BYTES];
        if let (_, Some(n)) = store
            .load_acl_with(&mut handler.acl, &id, &mut echo)
            .await?
            && let Some(g) = crate::roles::server::ReplyEchoGuard::from_bytes(&echo[..n])
        {
            handler.reply_echo = g;
        }
        match store.load_regions(&mut handler.regions.map).await {
            Ok(_) | Err(StoreError::Corrupt) => {}
            Err(e) => return Err(e),
        }
        handler.refresh_default_scope();

        let now = sys.env.ms.millis();
        handler.update_advert_timer(now);
        handler.update_flood_advert_timer(now);
        handler.initial_advert_at = Some(now.wrapping_add(INITIAL_ADVERT_DELAY_MS));

        sys.radio.set_modem(modem_of(&handler.prefs));
        sys.radio.set_tx_power(handler.prefs.tx_power_dbm);
        sys.radio.set_rx_boosted_gain(handler.prefs.rx_boost != 0);
        boot_radio_policy(&mut handler.prefs, RoleKind::RoomServer, &mut *sys.radio);

        self.publish_tx_gate(sys);
        self.mesh.start(id, now);
        self.wake = Wake::Now;
        self.last_ms = now;
        self.uptime_ms = 0;
        if A::PRESENT {
            // ZephCore loads the uplink settings and starts the uplink at the end of `begin()`.
            // A settings file that cannot be read keeps its defaults in RAM and is never
            // written over; the room server runs on either way. Read through `store`, last, so the
            // boot future holds nothing more across this wait.
            let h = self.zc.inner_mut();
            let key = &self.mesh.self_id().identity().pub_key;
            let name = cstr_bytes(&h.prefs.node_name);
            let _ = h
                .uplink
                .load(store.storage(), key, name, cfg.build_epoch)
                .await;
            h.uplink.start(now);
        }
        Ok(BootReport {
            identity: source,
            prefs: load,
        })
    }
}

impl<R: Radio, A: UplinkHook> Role for RoomServerRole<R, A> {
    fn on_event(&mut self, _ev: MeshEvent, sys: &mut Sys<'_>) -> Effects {
        let now = sys.env.ms.millis();
        self.tick_uptime(now);
        self.gps_step(sys);
        self.service_console(sys);
        self.poll(sys);
        self.run_push(sys);
        self.run_timers(sys);
        self.publish_tx_gate(sys);
        let now = sys.env.ms.millis();
        if self.mesh.ms_until_maintenance(&self.zc, now) == Some(0) {
            self.mesh.maintenance(&mut self.zc, &mut sys.env);
        }
        self.run_jobs(sys);
        self.service_uplink(sys);
        self.time_sync_tick(sys);
        // Start what the push engine, the timers and replies queued.
        self.poll(sys);
        self.cad_step(sys);
        self.low_batt_step(sys);

        self.last_rtc = sys.env.rtc.now();
        let mut pending = core::mem::replace(&mut self.zc.inner_mut().pending_save, SaveMask::NONE);
        // The admin timestamps and a `setperm` go to flash lazily, and before a deliberate reboot
        // or halt.
        let halting = self.halting();
        let h = self.zc.inner_mut();
        if h.ts_flush.take_due(now) || (halting && h.acl_owed()) {
            pending |= SaveMask::ACL;
        }
        // The packet log is written in batches, and before a deliberate reboot or halt.
        if h.pktlog.save_wanted(now, halting) {
            pending |= SaveMask::PKTLOG;
        }
        // The lazy ACL write that came due is not deferred again.
        self.out_save |= pending;
        Effects {
            save: core::mem::replace(&mut self.out_save, SaveMask::NONE),
            reboot: self.out_reboot.take(),
            power_off: core::mem::take(&mut self.out_power_off),
            hibernate: core::mem::take(&mut self.out_hibernate),
            factory_reset: core::mem::take(&mut self.out_factory_reset),
            dump_log: core::mem::take(&mut self.out_dump_log),
            ..Effects::NONE
        }
    }

    fn trust_clock(&mut self, rtc_now: u32, now_ms: u32) {
        self.trust_clock_slewing(rtc_now, rtc_now, now_ms);
    }

    /// The admin floor follows `target`, the true time; what the uplink signs follows `shown`.
    fn trust_clock_slewing(&mut self, shown: u32, target: u32, now_ms: u32) {
        let h = self.zc.inner_mut();
        h.anchor.set_restored(target, now_ms);
        // The uplink signs with it only up to two years after the build.
        if below_sign_ceiling(shown, h.timesync.build_epoch()) {
            h.sign_anchor.set(shown, now_ms);
        }
    }

    fn next_deadline(&self, now_ms: u32) -> Option<u32> {
        let mut best: Option<u32> = None;
        let mut consider = |t: u32| {
            best = Some(match best {
                Some(b) if (b.wrapping_sub(now_ms) as i32) <= (t.wrapping_sub(now_ms) as i32) => b,
                _ => t,
            });
        };
        match self.wake {
            Wake::Now => consider(now_ms),
            Wake::At(t) => consider(t),
            Wake::Idle => {}
        }
        if let Some(ms) = self.mesh.ms_until_maintenance(&self.zc, now_ms) {
            consider(now_ms.wrapping_add(ms));
        }
        let h = self.zc.inner();
        for t in [
            h.next_local_advert,
            h.next_flood_advert,
            h.initial_advert_at,
            h.set_radio_at,
            h.revert_radio_at,
            h.dirty_acl_at,
            h.ts_flush.deadline(),
            h.pktlog.next_deadline(),
            h.uplink.next_service_at(),
        ]
        .into_iter()
        .flatten()
        {
            consider(t);
        }
        if !h.jobs.is_empty() {
            consider(now_ms);
        }
        // The post push engine is deadline-driven (`msUntilNextPush`).
        let rtc_now = self
            .last_rtc
            .saturating_add(now_ms.wrapping_sub(self.last_ms) / 1000);
        if let Some(ms) = h.ms_until_next_push(now_ms, rtc_now) {
            consider(now_ms.wrapping_add(ms));
        }
        // The mesh time sync evaluates at most every 15 minutes, and only when enabled.
        if h.prefs.meshtimesync != 0 {
            consider(now_ms.wrapping_add(h.timesync.ms_until_next_eval(now_ms)));
        }
        best
    }
}

impl<R: Radio, A: UplinkHook, S: Storage> Persist<S> for RoomServerRole<R, A> {
    async fn save(&mut self, mask: SaveMask, storage: &mut S) -> Result<(), SaveFailed> {
        let mut store = ServerStore::new(&mut *storage, self.zc.inner().caps().build)
            .with_radio_unset(self.tx.is_unset());
        let mut failed = SaveMask::NONE;
        let mut first: Option<StoreError> = None;
        let h = self.zc.inner();
        let mut note = |bit: SaveMask, r: Result<(), StoreError>| {
            if let Err(e) = r {
                failed |= bit;
                first.get_or_insert(e);
            }
        };
        if mask.contains(SaveMask::PREFS) {
            let r = store.save_prefs(&h.prefs).await.map(|_| ());
            let saved = r.is_ok();
            note(SaveMask::PREFS, r);
            if saved {
                clear_stale_marker(&mut store, &mut self.tx).await;
            }
        }
        let acl_wanted = mask.contains(SaveMask::ACL);
        if acl_wanted {
            // Only admins are saved (`saveFilter`): guests and read-write members re-login.
            note(
                SaveMask::ACL,
                store
                    .save_acl_with(&h.acl, |c| c.is_admin(), &h.reply_echo.to_bytes())
                    .await,
            );
        }
        if mask.contains(SaveMask::REGIONS) {
            note(SaveMask::REGIONS, store.save_regions(&h.regions.map).await);
        }
        if A::PRESENT && mask.contains(SaveMask::UPLINK) {
            // Through `store`, which already holds the volume: no other local is kept across
            // this wait, so the future is no larger for it.
            note(
                SaveMask::UPLINK,
                self.zc.inner_mut().uplink.save(store.storage()).await,
            );
        }
        let mut identity_saved = false;
        if mask.contains(SaveMask::IDENTITY)
            && let Some(id) = self.zc.inner().staged_identity.as_ref()
        {
            let r = store.save_identity(id).await;
            identity_saved = r.is_ok();
            note(SaveMask::IDENTITY, r);
        }
        // Last, so the log never takes space a store above still needed.
        if mask.contains(SaveMask::PKTLOG) {
            note(
                SaveMask::PKTLOG,
                self.zc.inner_mut().pktlog.save(&mut *storage).await,
            );
        }
        if acl_wanted && !failed.contains(SaveMask::ACL) {
            // The files hold the whole list now, a change still waiting for its 5 s included.
            let h = self.zc.inner_mut();
            h.ts_flush.clear();
            h.dirty_acl_at = None;
        }
        if identity_saved {
            // The private key does not stay in RAM once it is stored.
            self.zc.inner_mut().staged_identity = None;
        }
        // CONTACTS and CHANNELS belong to the companion, BONDS to the application.
        match first {
            None => Ok(()),
            Some(error) => Err(SaveFailed { failed, error }),
        }
    }

    /// What a halt must not lose: the lazy ACL write, the client timestamps and the buffered
    /// packet log. Covers a halt the platform asked for (the UI's power-off, the reboot after an
    /// update) and a change made after the command that asked for the halt, while it runs down.
    async fn flush_pending(&mut self, storage: &mut S) -> Result<(), SaveFailed> {
        let h = self.zc.inner();
        let mut mask = SaveMask::NONE;
        if h.acl_owed() {
            mask |= SaveMask::ACL;
        }
        if h.pktlog.save_wanted(self.last_ms, true) {
            mask |= SaveMask::PKTLOG;
        }
        if mask.is_empty() {
            return Ok(());
        }
        self.save(mask, storage).await
    }

    async fn dump_log<K: DumpSink + ?Sized>(&mut self, storage: &mut S, out: &mut K) {
        self.zc.inner_mut().pktlog.dump(storage, out).await;
    }
}

impl<R: Radio, A: UplinkHook> RoleInfo for RoomServerRole<R, A> {
    const KIND: RoleKind = RoleKind::RoomServer;
    fn identity(&self) -> &Identity {
        self.mesh.self_id().identity()
    }
    fn prefs(&self) -> &NodePrefs {
        &self.zc.inner().prefs
    }
}
