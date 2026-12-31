//! The repeater role: `Mesh<R>` plus `ZcPolicy<RepeaterMesh>` (ZephCore
//! `app/RepeaterMesh.cpp`, `app/RepeaterDataStore.cpp`, `src/main_repeater.cpp` and
//! `src/server_main_common.cpp`).
//!
//! One [`Role::on_event`] pass services, in ZephCore's order: console lines, the mesh poll,
//! the advert and radio timers, the maintenance pass and the queued remote requests and
//! commands. Remote requests that need the mesh, board or radio (stats, the CLI) are queued by
//! the mesh hooks (depth 4) and run after the poll.
//!
//! The uplink is a hook `A` ([`UplinkHook`]): every received frame goes to it from the mesh's
//! receive log, it reads and writes its settings with the role's storage
//! ([`SaveMask::UPLINK`]), it gets the `uplink.*` and `mqtt*` console commands first, and its
//! periodic work runs after the maintenance pass with the trusted clock. The default,
//! [`NoUplink`], compiles all of that out.
//!
//! The bridge is a hook `B` ([`BridgeHook`], see [`crate::bridge`]): the mesh's transmit or
//! receive log feeds it, what it received is queued into the mesh before each poll, it gets the
//! `bridge.*` commands first, it starts at boot when enabled, and a bridge build writes the
//! `bridge` object into `prefs.json`. The platform raises [`MeshEvent::BRIDGE_RX`] when its
//! transport has a packet, and asks [`RepeaterRole::bridge_keeps_awake`] before power-save sleep
//! (no platform sleeps between radio events yet, so nothing calls it today).
//! The default, [`NoBridge`], compiles all of that out.
//!
//! The extension is a hook `X` ([`RepeaterExt`], see [`crate::extension`]), only without an uplink
//! and a bridge. The mesh gives it the datagrams of its channels, the adverts and each forward to
//! judge; it gets the commands the bridge and the uplink leave; once a step it is polled and its
//! packets are queued; it stores in the role's save step ([`SaveMask::EXT`]) and gets a last turn
//! before a halt. `ext on|off` is the owner's switch for it. The default, [`NoExt`], compiles all
//! of that out.
//!
//! Not in this role: mesh time sync, adaptive CAD, auto-shutdown and battery
//! alert, GPS and the packet log file.

mod ext_host;
mod filter_store;
pub mod flood_filter;
mod handler;
mod host;
#[cfg(test)]
mod tests;

use core::cell::RefCell;

use heapless::String;
use meshcore::dispatcher::{ERR_EVENT_STARTRX_TIMEOUT, Wake};
use meshcore::identity::Identity;
use meshcore::mesh::Mesh;
use meshcore::radio::Radio;
use meshcore::rng::CryptoRng;
use meshcore::time::TimeSource;
use zeroize::{Zeroize, Zeroizing};

use crate::roles::server::telemetry::build_telemetry;
pub use ext_host::{ExtHost, HostSlot, NoHost};
pub use handler::{
    CLI_REPLY_DELAY_MS, JOB_QUEUE_DEPTH, MAX_NEIGHBOURS, RepeaterMesh, SENSOR_READ_INTERVAL_SECS,
    SERVER_RESPONSE_DELAY_MS, TELEM_SUBSCRIBE_MAX_SECS, TXT_ACK_DELAY_MS,
};

use self::ext_host::{
    MAX_WAITING, OwnPacket, REMOTE_MAY_SWITCH, RESTART_MIN_UPTIME_MS, SENDS_PER_STEP, Sends,
    SwitchCmd, is_own, may_be_own_resend, owner_only,
};
use self::handler::JobKind;
use self::host::Host;
use crate::bridge::{self, BridgeHook, NoBridge};
use crate::cli::{self, PacketStats, Role as CliRole};
use crate::cli_console::{CliConsole, ConsoleInput, begin_reply, finish_reply};
use crate::datastore::ServerStore;
use crate::effects::{Effects, ModemConfig, RadioChange, RebootKind, SaveMask};
use crate::ext::timesync::MeshTimeSync;
use crate::extension::crash::Start;
use crate::extension::{
    ExtCli, ExtEnv, FwdCounters, HaltCause, NoExt, RepeaterExt, SendResult, Sender,
    secret_lines_are_valid,
};
use crate::policy::ZcPolicy;
use crate::prefs::{NodePrefs, cstr_bytes};
use crate::radio_ctl::CadVisit;
use crate::role::{
    BootCfg, BootInPlace, BootReport, DumpSink, Halt, MeshEvent, Persist, Role, RoleInfo, RoleKind,
    SaveFailed, Slot, Sys,
};
use crate::roles::radio_glue::{CadSync, boot_radio_policy};
#[cfg(test)]
use crate::roles::server::boot::generate_with;
use crate::roles::server::uplink as server_uplink;
use crate::roles::server::{
    boot_server_identity, boot_server_prefs, boot_tx_guard, clear_stale_marker, gather_stats,
    is_due, publish_tx_gate, warn_default_password,
};
use crate::storage::{Storage, StoreError};
use crate::tx_guard::TxGuard;
use crate::uplink::addon::{NoUplink, UplinkHook};
use crate::uplink::below_sign_ceiling;

/// The first advert after boot is sent this long after it (ZephCore waits for a GPS fix).
const INITIAL_ADVERT_DELAY_MS: u32 = 10_000;
/// Its own delay (`sendSelfAdvertisement(500, false)`).
const INITIAL_ADVERT_SEND_DELAY_MS: u32 = 500;
/// `tempradio` is applied after this, so the CLI reply can leave first.
const TEMP_RADIO_DELAY_MS: u32 = 2000;
/// Longest `tempradio` timeout, in minutes (the CLI refuses a longer one).
const MAX_TEMP_RADIO_MINS: u32 = crate::effects::TEMPRADIO_MAX_MINS;
/// The CLI's reply to a line that is no command.
const UNKNOWN_COMMAND: &str = "Unknown command";
/// The dead-pair filter's hourly tick: forgets old pairs and halves the rates.
const FILTER_TICK_MS: u64 = 60 * 60 * 1000;
/// A pair that died or revived is saved this long after the change.
const FILTER_SAVE_SOON_MS: u64 = 60 * 1000;
/// Other changes are saved at the first hourly tick this long after the last save.
const FILTER_SAVE_MS: u64 = 6 * 60 * 60 * 1000;

/// A repeater; `A` is its uplink ([`NoUplink`] for none), `B` its bridge ([`NoBridge`] for none,
/// a [`Bridge`](crate::bridge::Bridge) over the platform's port otherwise), `X` its extension
/// ([`NoExt`] for none).
#[derive(Debug)]
pub struct RepeaterRole<R: Radio, A = NoUplink, B = NoBridge, X: RepeaterExt = NoExt> {
    mesh: Mesh<R>,
    zc: ZcPolicy<RepeaterMesh<A, B, X>>,
    console: CliConsole,
    wake: Wake,
    last_ms: u32,
    uptime_ms: u64,
    /// The role-side effects collected since the last step, kept as separate fields because
    /// `Effects` holds niche-encoded options and so is not all-zero when empty. Taken (and reset)
    /// at the end of [`Role::on_event`].
    out_save: SaveMask,
    out_reboot: Slot<RebootKind>,
    out_power_off: bool,
    out_factory_reset: bool,
    /// Stream the packet log after the saves (a local `log`).
    out_dump_log: bool,
    /// Uptime (ms) of the dead-pair filter's next hourly tick; 0 until booted.
    filter_tick_at: u64,
    /// Uptime (ms) of the save due soon after a pair died or revived; 0 for none.
    filter_save_at: u64,
    /// Uptime (ms) from which other changes are saved at an hourly tick.
    filter_routine_at: u64,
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

impl<R: Radio> RepeaterRole<R> {
    /// A role without an uplink of which every byte is zero, `const` so a platform can place
    /// it in `.bss` and fill it with [`BootInPlace::boot_in_place`]. Does not touch `radio`.
    pub const fn blank(radio: R) -> Self {
        Self::with_uplink(radio, NoUplink)
    }

    /// Loads (or generates and saves) the identity, loads prefs, ACL and regions, applies the
    /// radio settings via `sys.radio`, sets the CLI caps from `cfg` and arms the advert timers.
    ///
    /// A node still named `Repeater` (or unnamed) gets `Repeater-XXXXXXXX` from the first four
    /// bytes of its public key (ZephCore uses the hardware device id). A damaged regions file
    /// keeps the records read before the damage.
    ///
    /// `id_rng` is used only to generate a new identity.
    ///
    /// This builds the role on the stack; firmware uses [`blank`](Self::blank) and
    /// [`BootInPlace::boot_in_place`] instead.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] only on a device error, or [`StoreError::Io`] if the
    /// random source cannot produce a usable key in 100 tries.
    pub async fn boot<S: Storage>(
        radio: R,
        storage: &mut S,
        cfg: &BootCfg,
        sys: &mut Sys<'_>,
        id_rng: &mut dyn CryptoRng,
    ) -> Result<(Self, BootReport), StoreError> {
        let mut role = Self::blank(radio);
        let report = role.boot_in_place(storage, cfg, sys, id_rng).await?;
        Ok((role, report))
    }
}

impl<R: Radio, A: UplinkHook> RepeaterRole<R, A> {
    /// [`blank`](RepeaterRole::blank) with an uplink: every byte zero but for what `radio` and
    /// `uplink` hold.
    pub const fn with_uplink(radio: R, uplink: A) -> Self {
        Self::with_parts(radio, uplink, NoBridge)
    }
}

impl<R: Radio, B: BridgeHook> RepeaterRole<R, NoUplink, B> {
    /// [`blank`](RepeaterRole::blank) with a bridge: every byte zero but for what `radio` and
    /// `bridge` hold.
    pub const fn with_bridge(radio: R, bridge: B) -> Self {
        Self::with_parts(radio, NoUplink, bridge)
    }
}

impl<R: Radio, A: UplinkHook, B: BridgeHook> RepeaterRole<R, A, B> {
    /// [`blank`](RepeaterRole::blank) with an uplink and a bridge: every byte zero but for what
    /// `radio`, `uplink` and `bridge` hold.
    pub const fn with_parts(radio: R, uplink: A, bridge: B) -> Self {
        Self::assemble(radio, uplink, bridge, NoExt)
    }
}

impl<R: Radio, X: RepeaterExt> RepeaterRole<R, NoUplink, NoBridge, X> {
    /// [`blank`](RepeaterRole::blank) with an extension: every byte zero but for what `radio` and
    /// `ext` hold. The state of an extension belongs in a static, so `ext` should be its own
    /// all-zero blank, which [`RepeaterExt::boot`] fills in place.
    pub const fn with_extension(radio: R, ext: X) -> Self {
        Self::assemble(radio, NoUplink, NoBridge, ext)
    }
}

impl<R: Radio, A: UplinkHook, B: BridgeHook, X: RepeaterExt> RepeaterRole<R, A, B, X> {
    /// Every constructor ends here.
    const fn assemble(radio: R, uplink: A, bridge: B, ext: X) -> Self {
        const {
            assert!(
                !X::PRESENT || (!A::PRESENT && B::KIND.is_none()),
                "an extension cannot be combined with an uplink or a bridge"
            );
            assert!(
                secret_lines_are_valid(X::SECRET_LINES),
                "a start in SECRET_LINES is too short, begins with a space or looks like a tag"
            );
            assert!(
                X::PRESENT == X::Host::PRESENT,
                "an extension needs `type Host = ExtHost`"
            );
        }
        Self {
            mesh: Mesh::blank(radio),
            zc: ZcPolicy::new(RepeaterMesh::blank(uplink, bridge, ext)),
            console: CliConsole::new(),
            wake: Wake::Now,
            last_ms: 0,
            uptime_ms: 0,
            out_save: SaveMask::NONE,
            out_reboot: Slot::Empty,
            out_power_off: false,
            out_factory_reset: false,
            out_dump_log: false,
            filter_tick_at: 0,
            filter_save_at: 0,
            filter_routine_at: 0,
            tx: TxGuard::new(),
            cad: CadSync::new(),
        }
    }

    /// This node's identity.
    pub fn identity(&self) -> &Identity {
        self.mesh.self_id().identity()
    }

    /// The node prefs.
    pub fn prefs(&self) -> &NodePrefs {
        &self.zc.inner().prefs
    }

    /// The mesh handler (ACL, neighbours, regions, timers).
    pub fn handler(&self) -> &RepeaterMesh<A, B, X> {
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

    /// The bridge.
    pub fn bridge(&self) -> &B {
        &self.zc.inner().bridge
    }

    /// The bridge, mutably.
    pub fn bridge_mut(&mut self) -> &mut B {
        &mut self.zc.inner_mut().bridge
    }

    /// The extension.
    pub fn extension(&self) -> &X {
        &self.zc.inner().ext
    }

    /// The extension, mutably.
    pub fn extension_mut(&mut self) -> &mut X {
        &mut self.zc.inner_mut().ext
    }

    /// Whether the node must stay out of power-save sleep for its bridge: true while a bridge
    /// link runs (upstream's `hasPendingWork`). Always false without a bridge.
    pub fn bridge_keeps_awake(&self) -> bool {
        B::KIND.is_some() && self.zc.inner().bridge.running()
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
    pub fn policy(&self) -> &ZcPolicy<RepeaterMesh<A, B, X>> {
        &self.zc
    }

    fn tick_uptime(&mut self, now: u32) {
        self.uptime_ms += u64::from(now.wrapping_sub(self.last_ms));
        self.last_ms = now;
        // The dead-pair filter counts minutes of uptime on a 16-bit clock.
        self.zc.inner_mut().dead_pair_min = (self.uptime_ms / 60_000) as u16;
        // The request limiter counts seconds of uptime on a 16-bit clock.
        self.zc.inner_mut().req_limit_s = (self.uptime_ms / 1000) as u16;
    }

    /// The dead-pair filter's hourly tick, and the saves of what it learned: soon after a pair
    /// died or revived, and otherwise at the first tick 6 hours after the last save.
    fn dead_pair_tick(&mut self) {
        let up = self.uptime_ms;
        let h = self.zc.inner_mut();
        let mut save = false;
        if self.filter_tick_at != 0 && up >= self.filter_tick_at {
            h.dead_pair.hourly(h.dead_pair_min);
            h.req_limit.hourly(h.req_limit_s);
            self.filter_tick_at = up + FILTER_TICK_MS;
            save = h.dead_pair.dirty() && up >= self.filter_routine_at;
        }
        if h.dead_pair.urgent() && self.filter_save_at == 0 {
            self.filter_save_at = up + FILTER_SAVE_SOON_MS;
        }
        if self.filter_save_at != 0 && up >= self.filter_save_at {
            save = true;
        }
        if save {
            self.out_save |= SaveMask::FILTER;
            self.filter_saved_requested();
        }
    }

    /// A write of the table is on its way: the soon-save is spent and the routine one is 6
    /// hours off.
    fn filter_saved_requested(&mut self) {
        self.filter_save_at = 0;
        self.filter_routine_at = self.uptime_ms + FILTER_SAVE_MS;
    }

    /// The `now_ms` at which the uptime `at` (ms, 0 for none) comes.
    fn filter_deadline(&self, now_ms: u32, at: u64) -> Option<u32> {
        if at == 0 {
            return None;
        }
        let up = self.uptime_ms + u64::from(now_ms.wrapping_sub(self.last_ms));
        let wait = at
            .saturating_sub(up)
            .min(u64::from(crate::ext::MAINTENANCE_IDLE));
        // At most `MAINTENANCE_IDLE`, which fits a `u32`.
        Some(now_ms.wrapping_add(wait as u32))
    }

    fn uptime_secs(&self) -> u32 {
        (self.uptime_ms / 1000) as u32
    }

    fn poll(&mut self, sys: &mut Sys<'_>) {
        if B::KIND.is_some() {
            // What came over the bridge enters the mesh before this poll (upstream runs
            // `bridge.loop()` before `Mesh::loop()`).
            let now = sys.env.ms.millis();
            let h = self.zc.inner_mut();
            // A reply that comes in over the bridge revives its request pair as one off the air.
            let min = h.dead_pair_min;
            h.bridge
                .poll_inbound_with(&mut self.mesh, &h.prefs, now, &mut |p| {
                    h.dead_pair.note_reply(p, min);
                });
        }
        if A::PRESENT {
            // The time of the frames this poll receives.
            let now = sys.env.rtc.now();
            self.zc.inner_mut().uplink.set_rx_clock(now);
        }
        let now_ms = sys.env.ms.millis();
        let epoch = sys.env.rtc.now();
        self.zc.inner_mut().pktlog.set_clock(epoch, now_ms);
        self.wake = self.mesh.poll(&mut self.zc, &mut sys.env);
    }

    /// Takes the role-side fields of `fx` and keeps the rest for the driver.
    fn apply_fx(&mut self, fx: Effects, sys: &mut Sys<'_>) {
        self.out_save |= fx.save;
        if fx.save.contains(SaveMask::FILTER) {
            self.filter_saved_requested();
        }
        if let Some(r) = fx.reboot.or(self.out_reboot.as_ref().copied()) {
            self.out_reboot = Slot::Full(r);
        }
        self.out_power_off |= fx.power_off;
        self.out_factory_reset |= fx.factory_reset;
        if let Some(g) = self.zc.inner_mut().ext_host.get_mut() {
            // What the extension asks for itself does not come through here: this is the CLI.
            g.restart_asked |= fx.reboot.is_some();
            g.power_off |= fx.power_off;
            g.wiped |= fx.factory_reset;
        }

        if let Some(a) = fx.advert {
            self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
                zc.inner_mut().send_self_advert(ctx, a.delay_ms, a.flood);
            });
        }
        if fx.discover_neighbors {
            self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
                zc.inner_mut().send_node_discover_req(ctx);
            });
        }
        let now = sys.env.ms.millis();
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
        // `rearm_battery_alert` and `reset_shutdown_count`: auto-shutdown is not ported here.
    }

    /// `timeSyncTick`: evaluates the sync when it is due, steps the clock and moves the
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

    fn service_console(&mut self, sys: &mut Sys<'_>) {
        loop {
            let paste = server_uplink::pasting(&self.zc.inner().uplink);
            let input = self
                .console
                .poll_input_with(&mut *sys.console, paste, X::SECRET_LINES);
            let Some(input) = input else {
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
                    let fx = match self
                        .bridge_command(&line, &mut reply)
                        .or_else(|| self.uplink_command(&line, 0, &mut reply, sys))
                        .or_else(|| self.ext_command(&line, Sender::Local, &mut reply, sys))
                    {
                        Some(fx) => fx,
                        None => {
                            let mut host = Host::new(&mut self.mesh, &mut self.zc, sys, uptime, 0);
                            cli::handle_bytes(&line, 0, &mut reply, &mut host)
                        }
                    };
                    line.as_mut_slice().zeroize();
                    fx
                }
            };
            self.apply_fx(fx, sys);
            if self.switch_waiting() {
                // `ext on|off`: the next step answers it, and reads the lines after it.
                break;
            }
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

    /// Offers a command to the bridge first (`bridge.*`, see [`crate::bridge`]).
    fn bridge_command<const N: usize>(
        &mut self,
        cmd: &[u8],
        reply: &mut String<N>,
    ) -> Option<Effects> {
        B::KIND?;
        let h = self.zc.inner_mut();
        let loading = h.regions.load.is_active();
        bridge::command(&mut h.bridge, loading, cmd, &mut h.prefs, reply)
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

    /// The uplink's periodic work (`maintenanceLoop`'s uplink part): the status timer, the
    /// brokers that came up, the login tokens, and a network time reading, which sets the clock
    /// as a trusted source.
    fn service_uplink(&mut self, sys: &mut Sys<'_>) {
        if !A::PRESENT || !self.zc.inner().uplink.enabled() {
            return;
        }
        let now = sys.env.ms.millis();
        let wall = sys.env.rtc.now();
        let uptime = self.uptime_secs();
        let h = self.zc.inner();
        let (model, version) = (h.manufacturer(), h.fw_version());
        let repeat = h.prefs.disable_fwd == 0;
        let f = server_uplink::status_facts(
            &mut self.mesh,
            sys,
            &h.prefs,
            model,
            version,
            repeat,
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

    /// The sensor reading of `MyMesh::loop` (MeshCore 1.19), once per
    /// [`SENSOR_READ_INTERVAL_SECS`] of the RTC while a subscription is active: builds the
    /// telemetry (battery, the board's sensors, MCU temperature) and pushes it to the
    /// subscribers it moved for. With no active subscription nothing is read (upstream reads
    /// anyway, which on a GPS board asks for a fix every minute) and the interval restarts at
    /// the last pass without one, so the first reading comes at most one interval after a
    /// subscription, as upstream's.
    fn telemetry_read(&mut self, sys: &mut Sys<'_>) {
        let curr = sys.env.rtc.now();
        let now_ms = sys.env.ms.millis();
        let h = self.zc.inner_mut();
        if !h.has_subscribers(curr) {
            h.last_read_rtc = curr;
            h.next_read_ms = None;
            return;
        }
        let due_rtc = h.last_read_rtc.wrapping_add(SENSOR_READ_INTERVAL_SECS);
        if curr < due_rtc {
            // At most one interval away, so a clock set backwards cannot park the reading.
            let wait = (due_rtc - curr).min(SENSOR_READ_INTERVAL_SECS);
            h.next_read_ms = Some(now_ms.wrapping_add(wait * 1000));
            return;
        }
        h.next_read_ms = Some(now_ms.wrapping_add(SENSOR_READ_INTERVAL_SECS * 1000));
        build_telemetry(&mut *sys.board, 0xFF, usize::MAX, &mut h.telemetry);
        self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
            zc.inner_mut().push_subscriptions(ctx, curr);
        });
        self.zc.inner_mut().last_read_rtc = curr;
    }

    fn run_jobs(&mut self, sys: &mut Sys<'_>) {
        // Behind an `ext on|off` that waits for its write the others wait too: one step.
        while !self.switch_waiting()
            && let Some(job) = self.zc.inner_mut().jobs.pop_front()
        {
            match job.kind {
                JobKind::Req => {
                    let uptime = self.uptime_secs();
                    let st = gather_stats(&mut self.mesh, sys, uptime);
                    let rtc = sys.env.rtc.now();
                    let mut entropy = [0u8; 2];
                    sys.env.rng.fill_bytes(&mut entropy);
                    if let Some(mask) = self.zc.inner().telemetry_mask(&job) {
                        let max = job.reply_max.saturating_sub(4); // after the timestamp
                        let lpp = &mut self.zc.inner_mut().telemetry;
                        build_telemetry(&mut *sys.board, mask, max, lpp);
                    }
                    let mut reply = Zeroizing::new([0u8; meshcore::consts::MAX_PACKET_PAYLOAD]);
                    let n = self
                        .zc
                        .inner_mut()
                        .handle_req_job(&job, rtc, &st, entropy, &mut reply);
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
                    let fx = match self
                        .bridge_command(&job.data, &mut reply)
                        .or_else(|| self.uplink_command(&job.data, ts, &mut reply, sys))
                        .or_else(|| self.ext_command(&job.data, Sender::Remote, &mut reply, sys))
                    {
                        Some(fx) => fx,
                        None => {
                            let mut host = Host::new(&mut self.mesh, &mut self.zc, sys, uptime, ts);
                            cli::handle_bytes(&job.data, ts, &mut reply, &mut host)
                        }
                    };
                    self.apply_fx(fx, sys);
                    self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
                        zc.inner_mut().send_cli_reply(ctx, &job, &reply);
                    });
                    // An admin command is rare: write the timestamps now, so a recorded command
                    // cannot be replayed after a reboot.
                    if self.zc.inner().ts_flush.is_dirty() {
                        self.out_save |= SaveMask::ACL;
                    }
                    wipe(reply);
                    if let Some(g) = self.zc.inner_mut().ext_host.get_mut()
                        && let Some(cmd) = g.switch.as_mut()
                    {
                        // The next step answers it.
                        cmd.job = Some(job);
                    }
                }
            }
        }
    }

    // ---- extension -----------------------------------------------------------------------

    /// Whether an `ext on|off` waits for its write, and its reply with it.
    fn switch_waiting(&self) -> bool {
        self.zc
            .inner()
            .ext_host
            .get()
            .is_some_and(|g| g.switch.as_ref().is_some())
    }

    /// Offers a command to the extension, after `ext`, `ext on` and `ext off`, which the role
    /// answers itself so that they work whatever the extension does. A line with a secret or a
    /// command the owner needs to get the node back is not offered ([`owner_only`]). Not during a
    /// region load, which takes every line. The request tag is reflected as for every other command.
    ///
    /// One of [`RepeaterExt::SECRET_LINES`] that the extension does not take ends here too, also in
    /// a region load: some replies of the CLI repeat the line.
    fn ext_command<const N: usize>(
        &mut self,
        cmd: &[u8],
        from: Sender,
        reply: &mut String<N>,
        sys: &mut Sys<'_>,
    ) -> Option<Effects> {
        if !X::PRESENT {
            return None;
        }
        let (tag, line) = server_uplink::split_tag(cmd)?;
        let loading = self.zc.inner().regions.load.is_active();
        let secret = X::SECRET_LINES.iter().any(|s| line.starts_with(s)) && !owner_only(line);
        if loading && !secret {
            return None;
        }
        let answer = |reply: &mut String<N>, text: &str| {
            reply.clear();
            for part in [tag, text] {
                server_uplink::push_cut(reply, part);
            }
        };
        let mut fx = Effects::NONE;
        let off = match line {
            b"ext" => {
                let g = self.zc.inner().ext_host.get()?;
                answer(reply, g.status());
                return Some(fx);
            }
            b"ext on" => false,
            b"ext off" => true,
            _ => {
                if loading || !self.zc.inner().ext_active() || owner_only(line) {
                    if !secret {
                        return None;
                    }
                    answer(reply, UNKNOWN_COMMAND);
                    return Some(fx);
                }
                let mut text = String::<{ cli::LOCAL_REPLY_MAX }>::new();
                let done = self.zc.inner_mut().ext.cli(line, from, &mut text);
                if let ExtCli::Done { persist, restart } = done {
                    answer(reply, &text);
                    if persist {
                        fx.save = self.want_persist();
                    }
                    self.ext_restart(restart);
                } else if secret {
                    answer(reply, UNKNOWN_COMMAND);
                }
                // It can echo a secret, as every reply.
                wipe(text);
                return (secret || done != ExtCli::NotMine).then_some(fx);
            }
        };
        if from == Sender::Remote && !REMOTE_MAY_SWITCH {
            answer(reply, crate::uplink::broker_cli::LOCAL_ONLY);
            return Some(fx);
        }
        if let Some(g) = self.zc.inner_mut().ext_host.get_mut() {
            g.order(off);
            g.switch = Slot::Full(SwitchCmd {
                off,
                stored: None,
                // A tag has three bytes.
                tag: String::try_from(tag).unwrap_or_default(),
                job: None,
            });
        }
        if off {
            // The hooks no longer run: now its settings and its packets go too.
            let now = sys.env.ms.millis();
            self.zc.inner_mut().rearm_changed_adverts(now);
            self.sweep_ext(sys);
        }
        fx.save = SaveMask::EXT;
        Some(fx)
    }

    /// Answers the `ext on|off` of the last step, whose write was tried since. Without a write (a
    /// factory reset drops them) it was not stored.
    fn answer_switch(&mut self, sys: &mut Sys<'_>) {
        let Some(g) = self.zc.inner_mut().ext_host.get_mut() else {
            return;
        };
        let Some(cmd) = g.switch.take() else {
            return;
        };
        let mut reply = String::<{ cli::REMOTE_REPLY_MAX }>::new();
        for part in [cmd.tag.as_str(), cmd.reply(g.off)] {
            server_uplink::push_cut(&mut reply, part);
        }
        match cmd.job {
            None => finish_reply(&mut *sys.console, &reply),
            Some(job) => {
                self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
                    zc.inner_mut().send_cli_reply(ctx, &job, &reply);
                });
                // As after every remote command.
                if self.zc.inner().ts_flush.is_dirty() {
                    self.out_save |= SaveMask::ACL;
                }
            }
        }
    }

    /// The extension wants its `persist`: no more packets are taken from it before that has run.
    fn want_persist(&mut self) -> SaveMask {
        if let Some(g) = self.zc.inner_mut().ext_host.get_mut() {
            g.persisting = true;
        }
        SaveMask::EXT
    }

    /// A restart the extension asked for in a poll: at once if the node has been up long enough,
    /// else later. `ext off` cancels it until then.
    fn release_restart(&mut self) {
        if self.uptime_ms < RESTART_MIN_UPTIME_MS {
            return;
        }
        let g = self.zc.inner_mut().ext_host.get_mut();
        let cause = g.and_then(|g| g.held_restart.take());
        self.ext_restart(cause);
    }

    /// A restart the extension asks for, if any. The driver runs it after the reboot delay, so
    /// after the saves of this step. One that was asked for before stays as it is.
    fn ext_restart(&mut self, cause: Option<HaltCause>) {
        let Some(cause) = cause else {
            return;
        };
        if self.out_reboot.as_ref().is_none() {
            self.out_reboot = Slot::Full(RebootKind::Normal);
        }
        if let Some(g) = self.zc.inner_mut().ext_host.get_mut() {
            g.restart_asked |= cause == HaltCause::OnRequest;
        }
    }

    /// The extension's turn in a step: polls it, and queues its packets unless it has to store
    /// first.
    fn service_ext(&mut self, sys: &mut Sys<'_>) {
        if !X::PRESENT || !self.zc.inner().ext_active() {
            return;
        }
        // Also while a store is outstanding, which the platform may never run.
        self.release_restart();
        if self.zc.inner().ext_host.get().is_some_and(|g| g.persisting) {
            self.out_save |= SaveMask::EXT;
            return;
        }
        let now = sys.env.ms.millis();
        let uptime_secs = self.uptime_secs();
        let d = self.mesh.stats();
        let radio = self.mesh.dispatcher().radio();
        let rs = radio.stats();
        let h = self.zc.inner_mut();
        let mut env = ExtEnv {
            now_ms: now,
            uptime_secs,
            clock: h.ext_clock(sys.env.rtc.now(), now),
            rng: &mut *sys.env.rng,
            identity: self.mesh.self_id(),
            board: RefCell::new(&mut *sys.board),
            counters: FwdCounters {
                packets: PacketStats {
                    recv: rs.recv,
                    sent: rs.sent,
                    flood_tx: d.sent_flood,
                    direct_tx: d.sent_direct,
                    flood_rx: d.recv_flood,
                    direct_rx: d.recv_direct,
                    recv_errors: rs.recv_errors,
                },
                drops: h.flood_filter.stats(),
            },
            airtime: &|len| radio.est_airtime_ms(len),
        };
        let r = h.ext.poll(&mut env);
        if r.overlay_changed {
            h.rearm_changed_adverts(now);
        }
        let mut sends = Sends::default();
        if r.persist {
            let save = self.want_persist();
            self.out_save |= save;
        } else {
            sends = self.send_for_ext(sys);
        }
        if let Some(g) = self.zc.inner_mut().ext_host.get_mut() {
            g.stored = false;
            g.pace(now, r.persist, sends);
            if let Some(cause) = r.restart {
                g.hold_restart(cause);
            }
        }
        self.release_restart();
    }

    /// The extension's packets that wait in the queue or are on the air, resent floods included. The dispatcher does not
    /// say whose packet is on the air, so any counts as the extension's.
    fn ext_waiting(&self) -> usize {
        let d = self.mesh.dispatcher();
        let pool = d.pool();
        let queued = (0..pool.outbound_total())
            .filter(|&i| {
                let forward = pool.outbound_is_forward(i);
                pool.outbound_packet(i).is_some_and(|p| is_own(p, forward))
            })
            .count();
        queued + usize::from(d.is_sending())
    }

    /// After `ext off`: drops the extension's packets from the transmit queue and from the resend
    /// tracker. A packet that was on the air at that moment can still come back: a busy channel
    /// puts it back in the queue, and one that went out is tracked for a resend. So this runs
    /// before each poll of the mesh, until once nothing was on the air.
    fn sweep_ext(&mut self, sys: &mut Sys<'_>) {
        if !X::PRESENT || !self.zc.inner().ext_host.get().is_some_and(|g| g.sweeping) {
            return;
        }
        let sending = self.mesh.dispatcher().is_sending();
        self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
            zc.forget_resends(ctx, sending, &may_be_own_resend);
        });
        loop {
            let pool = self.mesh.dispatcher().pool();
            let found = (0..pool.outbound_total()).find(|&i| {
                let forward = pool.outbound_is_forward(i);
                pool.outbound_packet(i).is_some_and(|p| is_own(p, forward))
            });
            let Some(i) = found else { break };
            let removed = self
                .mesh
                .with_ctx(&mut self.zc, &mut sys.env, |_, ctx| ctx.remove_outbound(i));
            if !removed {
                break;
            }
        }
        if !sending && let Some(g) = self.zc.inner_mut().ext_host.get_mut() {
            g.sweeping = false;
        }
    }

    /// Queues what the extension wants sent, a few packets a step. In the transmit queue they wait
    /// like every packet of the node for the duty cycle and a free channel. The transmit gate does
    /// not make them wait: without a radio preset the dispatcher drops each packet it would send.
    ///
    /// Not inlined: the packet that it builds would be in the frame of the caller, and so on the stack
    /// under everything that the extension does in its own step.
    #[inline(never)]
    fn send_for_ext(&mut self, sys: &mut Sys<'_>) -> Sends {
        let mut sends = Sends::default();
        for _ in 0..SENDS_PER_STEP {
            let Some(out) = self.zc.inner_mut().ext.next_send() else {
                break;
            };
            let r = match OwnPacket::new(&out) {
                None => SendResult::Invalid,
                Some(p) => {
                    let queued = self.ext_waiting() < MAX_WAITING
                        && self
                            .mesh
                            .with_ctx(&mut self.zc, &mut sys.env, |_, ctx| p.queue(ctx));
                    if queued {
                        SendResult::Queued
                    } else {
                        SendResult::NoBuffer
                    }
                }
            };
            sends.queued |= r == SendResult::Queued;
            sends.no_buffer |= r == SendResult::NoBuffer;
            self.zc.inner_mut().ext.on_sent(r);
            if sends.no_buffer {
                break;
            }
        }
        sends
    }
}

impl<R: Radio, A: UplinkHook, B: BridgeHook, X: RepeaterExt, S: Storage> BootInPlace<S>
    for RepeaterRole<R, A, B, X>
{
    async fn early_boot(&mut self, storage: &mut S, start: Start) {
        let h = self.zc.inner_mut();
        h.ext_host.early_boot(&mut h.ext, storage, start).await;
    }

    /// See [`RepeaterRole::boot`]. On an error the role is left half-filled and must not be run.
    async fn boot_in_place(
        &mut self,
        storage: &mut S,
        cfg: &BootCfg,
        sys: &mut Sys<'_>,
        id_rng: &mut dyn CryptoRng,
    ) -> Result<BootReport, StoreError> {
        crate::storage::warn_unmountable(&*storage, &mut *sys.console);
        let mut store =
            ServerStore::new(&mut *storage, cfg.build).with_json::<bridge::BridgeJson<B>>();
        let (id, source) = boot_server_identity(&mut store, &mut *id_rng).await?;

        let mut caps = cfg.cli_caps;
        caps.role = CliRole::Repeater;
        let handler = self.zc.inner_mut();
        handler.init(caps, cfg.firmware_version, cfg.build_date, cfg.manufacturer);
        // Not forward-only, as ZephCore's repeater; a wall clock before the build time counts as dead.
        handler.timesync = MeshTimeSync::new(false).with_build_epoch(cfg.build_epoch);

        handler.prefs = NodePrefs::repeater(&cfg.build);
        let load =
            boot_server_prefs(&mut store, &mut handler.prefs, "Repeater", id.identity()).await?;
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
        // The dead-pair table. A file that is not a valid table is rewritten empty, once.
        handler.dead_pair_min = 0;
        if filter_store::load(&mut handler.dead_pair, store.storage(), 0).await
            == filter_store::Loaded::Unusable
            && filter_store::save(&handler.dead_pair, store.storage(), 0)
                .await
                .is_ok()
        {
            handler.dead_pair.mark_saved();
        }

        if X::PRESENT {
            // The extension's overlay must be known before the advert timers are armed.
            handler
                .ext_host
                .boot(
                    &mut handler.ext,
                    &id,
                    self.mesh.dispatcher().radio(),
                    // The storage itself, as in `early_boot` and `before_halt`: with the borrow
                    // of it as a second type, the image has all store code of an extension twice.
                    &mut **store.storage(),
                    sys,
                )
                .await;
        }

        let now = sys.env.ms.millis();
        handler.update_advert_timer(now);
        handler.update_flood_advert_timer(now);
        handler.initial_advert_at = Some(now.wrapping_add(INITIAL_ADVERT_DELAY_MS));

        sys.radio.set_modem(modem_of(&handler.prefs));
        sys.radio.set_tx_power(handler.prefs.tx_power_dbm);
        sys.radio.set_rx_boosted_gain(handler.prefs.rx_boost != 0);
        boot_radio_policy(&mut handler.prefs, RoleKind::Repeater, &mut *sys.radio);

        self.publish_tx_gate(sys);
        self.mesh.start(id, now);
        if B::KIND.is_some() {
            // Upstream starts the bridge in `begin()` when it is enabled.
            let h = self.zc.inner_mut();
            h.bridge.apply(&h.prefs);
            if let Some(w) = bridge::boot_warning(B::KIND, &h.prefs) {
                sys.console.write(w);
            }
        }
        self.wake = Wake::Now;
        self.last_ms = now;
        self.uptime_ms = 0;
        self.filter_tick_at = FILTER_TICK_MS;
        self.filter_routine_at = FILTER_SAVE_MS;
        self.filter_save_at = 0;
        if A::PRESENT {
            // ZephCore loads the uplink settings and starts the uplink at the end of `begin()`.
            // A settings file that cannot be read keeps its defaults in RAM and is never
            // written over; the repeater runs on either way. Read through `store`, last, so the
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

impl<R: Radio, A: UplinkHook, B: BridgeHook, X: RepeaterExt> RoleInfo for RepeaterRole<R, A, B, X> {
    const KIND: RoleKind = RoleKind::Repeater;
    fn identity(&self) -> &Identity {
        self.mesh.self_id().identity()
    }
    fn prefs(&self) -> &NodePrefs {
        &self.zc.inner().prefs
    }
}

impl<R: Radio, A: UplinkHook, B: BridgeHook, X: RepeaterExt> Role for RepeaterRole<R, A, B, X> {
    const HAS_EXT: bool = X::PRESENT;

    fn on_event(&mut self, _ev: MeshEvent, sys: &mut Sys<'_>) -> Effects {
        let now = sys.env.ms.millis();
        self.tick_uptime(now);
        self.gps_step(sys);
        self.answer_switch(sys);
        self.sweep_ext(sys);
        self.service_console(sys);
        self.poll(sys);
        self.run_timers(sys);
        self.publish_tx_gate(sys);
        let now = sys.env.ms.millis();
        if self.mesh.ms_until_maintenance(&self.zc, now) == Some(0) {
            self.mesh.maintenance(&mut self.zc, &mut sys.env);
        }
        self.run_jobs(sys);
        // After the jobs, so a subscription granted in this pass arms its reading now.
        self.telemetry_read(sys);
        self.service_uplink(sys);
        self.time_sync_tick(sys);
        self.dead_pair_tick();
        self.service_ext(sys);
        self.sweep_ext(sys);
        // Start what the timers and replies queued.
        self.poll(sys);
        self.cad_step(sys);

        let mut pending = core::mem::replace(&mut self.zc.inner_mut().pending_save, SaveMask::NONE);
        let h = self.zc.inner_mut();
        // The client timestamps go to flash lazily, and before a deliberate reboot or halt.
        if h.ts_flush.take_due(now)
            || (h.ts_flush.is_dirty() && (self.out_reboot.as_ref().is_some() || self.out_power_off))
        {
            pending |= SaveMask::ACL;
        }
        // The packet log is written in batches, and before a deliberate reboot or halt.
        if h.pktlog.save_wanted(
            now,
            self.out_reboot.as_ref().is_some() || self.out_power_off,
        ) {
            pending |= SaveMask::PKTLOG;
        }
        self.apply_fx(
            Effects {
                save: pending,
                ..Effects::NONE
            },
            sys,
        );
        Effects {
            save: core::mem::replace(&mut self.out_save, SaveMask::NONE),
            reboot: self.out_reboot.take(),
            power_off: core::mem::take(&mut self.out_power_off),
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

    fn note_halt(&mut self, halt: Halt) {
        if let Some(g) = self.zc.inner_mut().ext_host.get_mut() {
            g.power_off |= halt.is_power_off();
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
            h.ts_flush.deadline(),
            h.pktlog.next_deadline(),
            h.uplink.next_service_at(),
            h.next_read_ms,
        ]
        .into_iter()
        .flatten()
        {
            consider(t);
        }
        if !h.jobs.is_empty() {
            consider(now_ms);
        }
        if let Some(g) = h.ext_host.get() {
            let wish = if h.ext_active() {
                h.ext.next_wake(now_ms)
            } else {
                None
            };
            if let Some(t) = g.deadline(now_ms, wish) {
                consider(t);
            }
            if h.ext_active()
                && g.held_restart.as_ref().is_some()
                && let Some(t) = self.filter_deadline(now_ms, RESTART_MIN_UPTIME_MS)
            {
                consider(t);
            }
        }
        for at in [self.filter_tick_at, self.filter_save_at] {
            if let Some(t) = self.filter_deadline(now_ms, at) {
                consider(t);
            }
        }
        // The mesh time sync evaluates at most every 15 minutes, and only when enabled.
        if h.prefs.meshtimesync != 0 {
            consider(now_ms.wrapping_add(h.timesync.ms_until_next_eval(now_ms)));
        }
        best
    }
}

impl<R: Radio, A: UplinkHook, B: BridgeHook, X: RepeaterExt, S: Storage> Persist<S>
    for RepeaterRole<R, A, B, X>
{
    async fn save(&mut self, mask: SaveMask, storage: &mut S) -> Result<(), SaveFailed> {
        let mut store = ServerStore::new(&mut *storage, self.zc.inner().caps().build)
            .with_radio_unset(self.tx.is_unset())
            .with_json::<bridge::BridgeJson<B>>();
        let mut failed = SaveMask::NONE;
        let mut first: Option<StoreError> = None;
        let mut filter_saved = false;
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
        if mask.contains(SaveMask::ACL) {
            note(
                SaveMask::ACL,
                store
                    .save_acl_with(&h.acl, |_| true, &h.reply_echo.to_bytes())
                    .await,
            );
        }
        if mask.contains(SaveMask::REGIONS) {
            note(SaveMask::REGIONS, store.save_regions(&h.regions.map).await);
        }
        if mask.contains(SaveMask::FILTER) {
            let now = h.dead_pair_min;
            let r = filter_store::save(&h.dead_pair, store.storage(), now).await;
            filter_saved = r.is_ok();
            note(SaveMask::FILTER, r);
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
        if mask.contains(SaveMask::EXT) {
            // Through `store`, as the uplink. Nothing without an extension. After the ACL, so that
            // a remote `ext on|off` is stored after the timestamp that stops its replay. If that
            // write failed the switch is stored all the same: the owner's order counts for more.
            let h = self.zc.inner_mut();
            let r = h.ext_host.save(&mut h.ext, &mut **store.storage()).await;
            note(SaveMask::EXT, r);
        }
        // Last, so the log never takes space a store above still needed.
        if mask.contains(SaveMask::PKTLOG) {
            note(
                SaveMask::PKTLOG,
                self.zc.inner_mut().pktlog.save(&mut *storage).await,
            );
        }
        if mask.contains(SaveMask::ACL) && !failed.contains(SaveMask::ACL) {
            self.zc.inner_mut().ts_flush.clear();
        }
        if filter_saved {
            self.zc.inner_mut().dead_pair.mark_saved();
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

    async fn flush_pending(&mut self, storage: &mut S) -> Result<(), SaveFailed> {
        let h = self.zc.inner_mut();
        let r = h.ext_host.before_halt(&mut h.ext, storage).await;
        r.map_err(|error| SaveFailed {
            failed: SaveMask::EXT,
            error,
        })
    }

    async fn dump_log<K: DumpSink + ?Sized>(&mut self, storage: &mut S, out: &mut K) {
        self.zc.inner_mut().pktlog.dump(storage, out).await;
    }
}
