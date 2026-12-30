//! The sensor role: `Mesh<R>` plus `ZcPolicy<SensorMesh>` (upstream
//! `examples/simple_sensor/{SensorMesh,main,TimeSeriesData}.cpp`, with ZephCore's CLI, prefs
//! and server data store).
//!
//! One [`Role::on_event`] pass services, in the repeater's order: console lines, the mesh poll,
//! the advert and radio timers, the sensor reading (every 60 s by the RTC: telemetry,
//! subscriber pushes, the battery series and alerts), the maintenance pass, the queued remote
//! requests and commands, the time sync, the alert queue and the lazy ACL write. Remote
//! requests that need the board (telemetry) and the CLI are queued by the mesh hooks (depth 4)
//! and run after the poll.
//!
//! The sensor never forwards and its time sync only steps forward. Voltage and the MCU
//! temperature are the telemetry; I2C sensors and GPS arrive through
//! [`Board::query_sensors`](crate::board::Board::query_sensors) without a change here.

mod alerts;
mod handler;
mod host;
mod series;

pub(crate) use series::put_rounded;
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

pub use alerts::{ALERT_ACK_EXPIRY_MS, AlertPriority, Alerts, MAX_CONCURRENT_ALERTS, Trigger};
pub use handler::{
    ALERT_CRITICAL_V, ALERT_LOW_V, BATTERY_SERIES_INTERVAL_SECS, BATTERY_SERIES_SLOTS,
    JOB_QUEUE_DEPTH, SENSOR_CLI_REPLY_DELAY_MS, SENSOR_READ_INTERVAL_SECS, SensorMesh,
    TELEM_CHANNEL_SELF,
};
pub use series::{MinMaxAvg, TimeSeries};

use self::handler::JobKind;
use self::host::Host;
use crate::board::TelemetryLpp;
use crate::cli::{self, Role as CliRole};
use crate::cli_console::{CliConsole, begin_reply, finish_reply};
use crate::datastore::ServerStore;
use crate::effects::{Effects, ModemConfig, RadioChange, RebootKind, SaveMask};
use crate::policy::ZcPolicy;
use crate::prefs::NodePrefs;
use crate::radio_ctl::CadVisit;
use crate::role::{
    BootCfg, BootInPlace, BootReport, MeshEvent, Persist, Role, RoleInfo, RoleKind, SaveFailed,
    Slot, Sys,
};
use crate::roles::radio_glue::{CadSync, boot_radio_policy};
use crate::roles::server::telemetry::build_telemetry;
use crate::roles::server::{
    boot_server_identity, boot_server_prefs, boot_tx_guard, clear_stale_marker, is_due,
    publish_tx_gate, warn_default_password,
};
use crate::storage::{Storage, StoreError};
use crate::tx_guard::TxGuard;

/// The first advert after boot is sent this long after it (ZephCore waits for a GPS fix).
const INITIAL_ADVERT_DELAY_MS: u32 = 10_000;
/// Its own delay (`sendSelfAdvertisement(500, false)`).
const INITIAL_ADVERT_SEND_DELAY_MS: u32 = 500;
/// `tempradio` is applied after this, so the CLI reply can leave first.
const TEMP_RADIO_DELAY_MS: u32 = 2000;
/// Longest `tempradio` timeout, in minutes (the CLI refuses a longer one).
const MAX_TEMP_RADIO_MINS: u32 = crate::effects::TEMPRADIO_MAX_MINS;

/// A sensor.
#[derive(Debug)]
pub struct SensorRole<R: Radio> {
    mesh: Mesh<R>,
    zc: ZcPolicy<SensorMesh>,
    console: CliConsole,
    wake: Wake,
    last_ms: u32,
    uptime_ms: u64,
    /// Role-side effects collected since the last step; separate fields because `Effects` holds
    /// niche-encoded options and so is not all-zero when empty.
    out_save: SaveMask,
    out_reboot: Slot<RebootKind>,
    out_power_off: bool,
    /// Restart to wait for the battery (the low-battery mode).
    out_hibernate: bool,
    out_factory_reset: bool,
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

impl<R: Radio> SensorRole<R> {
    /// A role of which every byte is zero, `const` so a platform can place
    /// it in `.bss` and fill it with [`BootInPlace::boot_in_place`]. Does not touch `radio`.
    pub const fn blank(radio: R) -> Self {
        Self {
            mesh: Mesh::blank(radio),
            zc: ZcPolicy::new(SensorMesh::blank()),
            console: CliConsole::new(),
            wake: Wake::Now,
            last_ms: 0,
            uptime_ms: 0,
            out_save: SaveMask::NONE,
            out_reboot: Slot::Empty,
            out_power_off: false,
            out_hibernate: false,
            out_factory_reset: false,
            tx: TxGuard::new(),
            cad: CadSync::new(),
        }
    }

    /// Loads (or generates and saves) the identity, loads prefs, ACL and regions, applies the
    /// radio settings via `sys.radio`, sets the CLI caps from `cfg` and arms the advert timers.
    ///
    /// A node still named `Sensor`, `Repeater` or unnamed gets `Sensor-XXXXXXXX` from the first
    /// four bytes of its public key. A damaged regions file keeps the records read before the
    /// damage. `id_rng` is used only to generate a new identity.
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

    /// The mesh handler (ACL, regions, series, alerts, timers).
    pub fn handler(&self) -> &SensorMesh {
        self.zc.inner()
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
    pub fn policy(&self) -> &ZcPolicy<SensorMesh> {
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
        self.wake = self.mesh.poll(&mut self.zc, &mut sys.env);
    }

    /// Takes the role-side fields of `fx` and keeps the rest for the driver.
    fn apply_fx(&mut self, fx: Effects, sys: &mut Sys<'_>) {
        self.out_save |= fx.save;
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
    }

    /// `timeSyncTick`: evaluates the sync when it is due, steps the clock (forward only) and
    /// moves the wall-clock-anchored bookkeeping with it.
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
                // does not move the admin replay floor, and leaves the mesh time sync free to
                // correct it.
                if f.vouched {
                    h.anchor.set(t, now_ms);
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
        while let Some(mut line) = self.console.poll_line(&mut *sys.console) {
            begin_reply(&mut *sys.console);
            let mut reply = String::<{ cli::LOCAL_REPLY_MAX }>::new();
            let uptime = self.uptime_secs();
            let fx = {
                let mut host = Host::new(&mut self.mesh, &mut self.zc, sys, uptime, 0);
                cli::handle_bytes_no_filter(&line, 0, &mut reply, &mut host)
            };
            line.as_mut_slice().zeroize();
            self.apply_fx(fx, sys);
            finish_reply(&mut *sys.console, &reply);
            wipe(reply);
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
        // The lazy ACL write.
        let h = self.zc.inner_mut();
        let ts_due = h.ts_flush.take_due(now);
        if h.dirty_acl_at.is_some_and(|t| is_due(now, t)) {
            h.dirty_acl_at = None;
            h.pending_save |= SaveMask::ACL;
        } else if ts_due {
            // The client timestamps (replay window) are due in the sidecar.
            h.pending_save |= SaveMask::ACL;
        }
    }

    /// The reading of `SensorMesh::loop`, once per [`SENSOR_READ_INTERVAL_SECS`] of the RTC:
    /// builds the telemetry, pushes it to subscribers, records the battery and evaluates the
    /// alerts.
    fn sensor_read(&mut self, sys: &mut Sys<'_>) {
        let curr = sys.env.rtc.now();
        let now_ms = sys.env.ms.millis();
        let h = self.zc.inner_mut();
        let due_rtc = h.last_read_rtc.wrapping_add(SENSOR_READ_INTERVAL_SECS);
        if curr < due_rtc {
            // Not yet: wake when the RTC says it is (at most one interval away, so a clock
            // set backwards cannot park the reading).
            let wait = (due_rtc - curr).min(SENSOR_READ_INTERVAL_SECS);
            h.next_read_ms = Some(now_ms.wrapping_add(wait * 1000));
            return;
        }
        h.next_read_ms = Some(now_ms.wrapping_add(SENSOR_READ_INTERVAL_SECS * 1000));
        build_telemetry(&mut *sys.board, 0xFF, usize::MAX, &mut h.telemetry);
        self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
            zc.inner_mut().push_subscriptions(ctx, curr);
        });
        let h = self.zc.inner_mut();
        h.on_sensor_data_read(curr);
        h.last_read_rtc = curr;
    }

    fn run_jobs(&mut self, sys: &mut Sys<'_>) {
        while let Some(job) = self.zc.inner_mut().jobs.pop_front() {
            match job.kind {
                JobKind::Req => {
                    let rtc = sys.env.rtc.now();
                    let mut entropy = [0u8; 2];
                    sys.env.rng.fill_bytes(&mut entropy);
                    let mut telemetry = None;
                    if let Some(mask) = self.zc.inner().telemetry_mask(&job) {
                        let mut lpp = TelemetryLpp::new();
                        let max = job.reply_max.saturating_sub(4); // after the timestamp
                        build_telemetry(&mut *sys.board, mask, max, &mut lpp);
                        telemetry = Some(lpp);
                    }
                    let mut reply = Zeroizing::new([0u8; meshcore::consts::MAX_PACKET_PAYLOAD]);
                    let n = self.zc.inner_mut().handle_req_job(
                        &job,
                        rtc,
                        telemetry.as_ref(),
                        entropy,
                        &mut reply,
                    );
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
                    let fx = {
                        let mut host = Host::new(&mut self.mesh, &mut self.zc, sys, uptime, ts);
                        cli::handle_bytes_no_filter(&job.data, ts, &mut reply, &mut host)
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

impl<R: Radio, S: Storage> BootInPlace<S> for SensorRole<R> {
    /// See [`SensorRole::boot`]. On an error the role is left half-filled and must not be run.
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
        caps.role = CliRole::Sensor;
        let handler = self.zc.inner_mut();
        handler.init(
            caps,
            cfg.firmware_version,
            cfg.build_date,
            cfg.manufacturer,
            cfg.build_epoch,
        );

        handler.prefs = NodePrefs::sensor(&cfg.build);
        let load =
            boot_server_prefs(&mut store, &mut handler.prefs, "Sensor", id.identity()).await?;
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
        boot_radio_policy(&mut handler.prefs, RoleKind::Sensor, &mut *sys.radio);

        self.publish_tx_gate(sys);
        self.mesh.start(id, now);
        self.wake = Wake::Now;
        self.last_ms = now;
        self.uptime_ms = 0;
        Ok(BootReport {
            identity: source,
            prefs: load,
        })
    }
}

impl<R: Radio> Role for SensorRole<R> {
    fn on_event(&mut self, _ev: MeshEvent, sys: &mut Sys<'_>) -> Effects {
        let now = sys.env.ms.millis();
        self.tick_uptime(now);
        self.gps_step(sys);
        self.service_console(sys);
        self.poll(sys);
        self.run_timers(sys);
        self.publish_tx_gate(sys);
        self.sensor_read(sys);
        let now = sys.env.ms.millis();
        if self.mesh.ms_until_maintenance(&self.zc, now) == Some(0) {
            self.mesh.maintenance(&mut self.zc, &mut sys.env);
        }
        self.run_jobs(sys);
        self.time_sync_tick(sys);
        self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, ctx| {
            zc.inner_mut().run_alerts(ctx);
        });
        // Start what the timers and replies queued.
        self.poll(sys);
        self.cad_step(sys);
        self.low_batt_step(sys);

        let mut pending = core::mem::replace(&mut self.zc.inner_mut().pending_save, SaveMask::NONE);
        // The client timestamps are also written before a deliberate reboot or halt.
        if self.zc.inner().ts_flush.is_dirty() && self.halting() {
            pending |= SaveMask::ACL;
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
            hibernate: core::mem::take(&mut self.out_hibernate),
            factory_reset: core::mem::take(&mut self.out_factory_reset),
            ..Effects::NONE
        }
    }

    fn trust_clock(&mut self, rtc_now: u32, now_ms: u32) {
        self.zc.inner_mut().anchor.set_restored(rtc_now, now_ms);
    }

    fn trust_clock_slewing(&mut self, _shown: u32, target: u32, now_ms: u32) {
        self.zc.inner_mut().anchor.set_restored(target, now_ms);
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
        ]
        .into_iter()
        .flatten()
        {
            consider(t);
        }
        if !h.jobs.is_empty() {
            consider(now_ms);
        }
        // The head alert: now, or when its ACK wait ends.
        if let Some(due) = h.alerts().due_at() {
            consider(due.unwrap_or(now_ms));
        }
        if let Some(t) = h.next_read_ms {
            consider(t);
        } else {
            consider(now_ms); // the first reading
        }
        // The mesh time sync evaluates at most every 15 minutes, and only when enabled.
        if h.prefs.meshtimesync != 0 {
            consider(now_ms.wrapping_add(h.timesync.ms_until_next_eval(now_ms)));
        }
        best
    }
}

impl<R: Radio> RoleInfo for SensorRole<R> {
    const KIND: RoleKind = RoleKind::Sensor;
    fn identity(&self) -> &Identity {
        self.mesh.self_id().identity()
    }
    fn prefs(&self) -> &NodePrefs {
        &self.zc.inner().prefs
    }
}

impl<R: Radio, S: Storage> Persist<S> for SensorRole<R> {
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
        let acl_wanted = mask.contains(SaveMask::ACL);
        if mask.contains(SaveMask::PREFS) {
            let r = store.save_prefs(&h.prefs).await.map(|_| ());
            let saved = r.is_ok();
            note(SaveMask::PREFS, r);
            if saved {
                clear_stale_marker(&mut store, &mut self.tx).await;
            }
        }
        if acl_wanted {
            // Every client is saved, with no filter (upstream `acl.save`).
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
        let mut identity_saved = false;
        if mask.contains(SaveMask::IDENTITY)
            && let Some(id) = h.staged_identity.as_ref()
        {
            let r = store.save_identity(id).await;
            identity_saved = r.is_ok();
            note(SaveMask::IDENTITY, r);
        }
        if acl_wanted && !failed.contains(SaveMask::ACL) {
            self.zc.inner_mut().ts_flush.clear();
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
}
