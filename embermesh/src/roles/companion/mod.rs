//! The companion role: the node the MeshCore app (and meshcore-cli) talks to over a
//! [`CompanionLink`](crate::link::CompanionLink) (ZephCore `app/CompanionMesh.cpp`,
//! `src/main_companion.cpp`; upstream `examples/companion_radio/MyMesh.cpp`).
//!
//! Composition: `Mesh<R>` plus `ZcPolicy<ChatMesh<CompanionHandler, C, CH>>`.
//! [`CompanionHandler`] holds what the mesh hooks need (prefs, the frame outbox, the offline
//! queue, the ACK table); the protocol dispatch (`protocol.rs`) and the CLI host adapter
//! (`cli_host.rs`) run on the role between mesh polls.
//!
//! # Not ported
//!
//! UI tags, device-UI queued messages, BLE (PIN changes are stored only), sensors (telemetry is
//! battery, MCU temperature and the GPS position), adaptive CAD, the packet log.
//!
//! # Logging
//!
//! Nothing here logs. Frames carry keys, PINs and private messages; a future
//! log line must show the opcode and the length only.

mod blobs;
mod cli_host;
#[cfg(feature = "crypto-v2")]
mod crypto_host;
#[cfg(feature = "crypto-v2")]
pub mod crypto_pol;
pub mod dmg;
mod dmg_host;
mod find;
mod handler;
#[cfg(any(test, feature = "ui-tap"))]
pub mod overflow;
mod protocol;
mod route_hold;
#[cfg(test)]
mod routing_tests;
#[cfg(test)]
mod tests;
mod timesync;
#[cfg(any(test, feature = "ui-tap"))]
mod ui_host;
#[cfg(any(test, feature = "ui-tap"))]
mod ui_settings;
pub mod vcontact;

use core::fmt;

use heapless::String;
use zeroize::{Zeroize, Zeroizing};

use meshcore::chat::{ChannelDetails, ChatCtx, ChatMesh, ContactInfo, MAX_ANON_CONTACTS};
use meshcore::companion::PUSH_CODE_CONTACTS_FULL;
use meshcore::consts::{PRV_KEY_SIZE, PUB_KEY_SIZE};
use meshcore::dispatcher::{ERR_EVENT_STARTRX_TIMEOUT, Wake};
use meshcore::identity::{GroupChannel, Identity, LocalIdentity};
use meshcore::mesh::Mesh;
use meshcore::radio::Radio;
use meshcore::rng::CryptoRng;

use crate::cli::offgrid::offgrid_normalize;
use crate::cli::{self, CliCaps, LOCAL_REPLY_MAX, Role as CliRole};
use crate::cli_console::{COMPANION_LINE_BUF_SIZE, CliConsole};
use crate::datastore::{
    ChannelRecord, CompanionStore, ContactRecord, IdentityLoad, max_saveable_contacts,
};
use crate::effects::{BlobKey, Effects, ModemConfig, RadioChange, SaveMask};
use crate::ext::power_policy::{BatterySample, PowerConfig, PowerPolicy};
use crate::ext::timesync::MeshTimeSync;
use crate::link::{ClientId, CompanionLink, LinkTrust};
use crate::policy::ZcPolicy;
use crate::prefs::NodePrefs;
use crate::role::{
    BootCfg, BootInPlace, BootReport, IdentitySource, MeshEvent, Persist, Role, RoleInfo, RoleKind,
    SaveFailed, Slot, Sys,
};
use crate::roles::radio_glue::{CadSync, boot_radio_policy};
use crate::storage::{Storage, StoreError};
use crate::tx_guard::{TxGate, TxGuard};

use blobs::BlobOp;
use find::{
    AllowError, FIND_DEFAULT_SECS, FIND_FILE_MAX, FIND_KEY_PREFIX, Find, FindCmd, parse_find_me,
    split_tag,
};
pub use handler::{
    ACK_TABLE_SIZE, ADVERT_PATH_TABLE_SIZE, CONTACTS_RETRY_FULL_MS, CONTACTS_RETRY_MS,
    CompanionHandler, LAZY_WRITE_DELAY_MS, LAZY_WRITE_LIVENESS_MS, OFFLINE_QUEUE_SIZE,
    OUT_QUEUE_SIZE, REMOTE_CLI_QUEUE,
};
use handler::{TELEM_PERM_ENVIRONMENT, cli_line, is_due};
use vcontact::{VC_CONFIRM_DELAY_MS, VC_SHUTDOWN_GRACE_MS, VContact};

/// Contact slots of the default build: 350 (the `CONFIG_ZEPHCORE_MAX_CONTACTS` default up to
/// ZephCore 1.19.1; 1.19.2 lowered it to 250) plus the
/// [`MAX_ANON_CONTACTS`] transient slots ZephCore keeps beside them. `C` counts every slot (as
/// [`ChatMesh`] does), so a companion holds `C - MAX_ANON_CONTACTS` real contacts.
pub const DEFAULT_MAX_CONTACTS: usize = 350 + MAX_ANON_CONTACTS;

/// ZephCore's `CONFIG_ZEPHCORE_MAX_CHANNELS` default (`MAX_GROUP_CHANNELS`, `Kconfig`).
pub const DEFAULT_MAX_CHANNELS: usize = 40;

/// `FIRMWARE_VER_CODE` in `RESP_CODE_DEVICE_INFO` (v14: `CMD_RUN_CLI_COMMAND`).
pub const FIRMWARE_VER_CODE: u8 = 14;
/// `MAX_LORA_TX_POWER`: the TX power ceiling in `SELF_INFO` and `CMD_SET_RADIO_TX_POWER`.
///
/// Fixed at 22 on every board, as ZephCore: a board with a lower cap
/// (`BuildDefaults::max_tx_power_dbm`, such as the AB Labs LR2021 carrier at 17 dBm) still reports
/// 22 and accepts up to 22. The radio adapter clamps the power it applies to the cap, and the prefs
/// sanitiser clamps the stored value at the next boot.
pub const MAX_LORA_TX_POWER: i8 = 22;
/// `MAX_SIGN_DATA_LEN`: bytes `CMD_SIGN_DATA` may collect.
pub const MAX_SIGN_DATA_LEN: usize = 8 * 1024;
/// BLE PIN reported when none is set.
pub const DEFAULT_BLE_PIN: u32 = 123_456;
/// `CONFIG_ZEPHCORE_HOUSEKEEPING_INTERVAL_MS`.
pub const HOUSEKEEPING_INTERVAL_MS: u32 = 5000;
/// `MSGWAIT_REPROMPT_MS`: the app has been quiet this long with messages queued.
pub const MSGWAIT_REPROMPT_MS: u32 = 4000;
/// `VCONTACT_HOLD_MAX_MS`: how long `CMD_APP_START` holds MSG_WAITING re-prompts.
pub const MSGWAIT_HOLD_MAX_MS: u32 = 3000;
/// Retry interval while frames wait for a busy link (the link has no TX-idle event).
pub const LINK_RETRY_MS: u32 = 20;
/// ZephCore exports the private key (`CMD_EXPORT_PRIVATE_KEY`) unconditionally; upstream gates
/// it behind `ENABLE_PRIVATE_KEY_EXPORT`. Off answers `RESP_CODE_DISABLED`.
pub const ENABLE_PRIVATE_KEY_EXPORT: bool = true;
/// As [`ENABLE_PRIVATE_KEY_EXPORT`] for `CMD_IMPORT_PRIVATE_KEY`.
pub const ENABLE_PRIVATE_KEY_IMPORT: bool = true;

/// The first-boot channel: "Public", PSK `izOH6cXN6mrJ5e26oRXNcg==`.
const PUBLIC_PSK: [u8; 16] = [
    0x8b, 0x33, 0x87, 0xe9, 0xc5, 0xcd, 0xea, 0x6a, 0xc9, 0xe5, 0xed, 0xba, 0xa1, 0x15, 0xcd, 0x72,
];

type Chat<const C: usize, const CH: usize> = ChatMesh<CompanionHandler, C, CH>;

/// The contact dump in progress (`_contact_iter_*`).
#[derive(Debug, Clone, Copy, Default)]
struct ContactIter {
    active: bool,
    idx: usize,
    num: usize,
    lastmod: u32,
    since: u32,
    /// The v-contact follows the table as a virtual last entry (`_contact_iter_vc`).
    vc: bool,
    /// The client that asked for the dump: every frame of it goes there, even when another
    /// client sends a command meanwhile.
    client: Option<ClientId>,
}

impl ContactIter {
    const NONE: Self = Self {
        active: false,
        idx: 0,
        num: 0,
        lastmod: 0,
        since: 0,
        vc: false,
        client: None,
    };
}

/// `CMD_SIGN_*` state. ZephCore allocates the buffer per session; here it is static.
struct SignState {
    active: bool,
    len: usize,
    buf: [u8; MAX_SIGN_DATA_LEN],
}

impl SignState {
    const fn new() -> Self {
        Self {
            active: false,
            len: 0,
            buf: [0; MAX_SIGN_DATA_LEN],
        }
    }

    /// `cleanupSignState`.
    fn clear(&mut self) {
        self.buf[..self.len].zeroize();
        self.len = 0;
        self.active = false;
    }
}

/// A companion: `Mesh<R>` plus `ZcPolicy<ChatMesh<CompanionHandler, C, CH>>`. `C` is the
/// number of contact slots (real plus [`MAX_ANON_CONTACTS`] transient) and `CH` the number of
/// group channels.
pub struct CompanionRole<
    R: Radio,
    const C: usize = DEFAULT_MAX_CONTACTS,
    const CH: usize = DEFAULT_MAX_CHANNELS,
> {
    mesh: Mesh<R>,
    zc: ZcPolicy<Chat<C, CH>>,
    /// Set by `boot_in_place`; a [`Slot`] because `BootCfg` holds `&'static str`s and niches.
    cfg: Slot<BootCfg>,
    caps: Slot<CliCaps>,
    iter: ContactIter,
    sign: SignState,
    /// Private-key export/import over the app link and remote CLI
    /// ([`ENABLE_PRIVATE_KEY_EXPORT`], [`ENABLE_PRIVATE_KEY_IMPORT`]); the USB console is not
    /// gated.
    key_export: bool,
    key_import: bool,
    /// The frame being handled came over an untrusted link (TCP, no authentication): the
    /// private key import and `get wifi.pwd` are refused for it, whatever the switches above
    /// say, and so is the private key export unless the owner set `wifi.keyexport`. Set only
    /// while that frame is handled.
    rx_untrusted: bool,
    /// The last [`run_cli`](Self::run_cli) reply carries a secret (`get prv.key`,
    /// `get wifi.pwd`): it goes to trusted links only.
    cli_secret: bool,
    /// A `wifi.*` setting was changed since boot. The WiFi keeps the network it had at boot until
    /// the reboot, so the saved network is not the live one: `wifi.keyexport` cannot go on.
    wifi_staged: bool,
    /// A new identity (key import, `set prv.key`) waiting for [`SaveMask::IDENTITY`].
    staged_identity: Option<LocalIdentity>,
    console: CliConsole<COMPANION_LINE_BUF_SIZE>,
    /// The mesh's next wake, absolute ms.
    wake: Option<u32>,
    housekeeping_at: u32,
    /// A reboot or power-off was requested; the Driver halts 2 s later.
    halt_pending: bool,
    /// Absolute time to retry frames (or a contact dump) waiting for a busy link.
    retry_at: Option<u32>,
    /// The transmit guard ("no preset = no transmit").
    tx: TxGuard,
    /// The CAD offset and base last seen (the shadow `Dispatcher::maintenance` keeps).
    cad: CadSync,
    /// Low-battery auto-shutdown and the battery alert (`app/PowerPolicy.cpp`).
    power: PowerPolicy,
    /// The v-contact (`app/VContact.cpp`).
    vc: VContact,
    /// A low-battery power-off told to the app: power off (without saving the reason) at this
    /// time, once the notice had time to reach the app.
    shutdown_at: Option<u32>,
    /// Damaged-packet recovery (see `dmg_host.rs`); off unless the prefs turn it on.
    dmg: dmg::Dmg,
}

impl<R: Radio, const C: usize, const CH: usize> fmt::Debug for CompanionRole<R, C, CH> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompanionRole")
            .field("handler", self.zc.inner().handler())
            .field("contacts_iter", &self.iter)
            .finish_non_exhaustive()
    }
}

/// A CLI reply. It can hold a private key or a password as text, so its bytes are overwritten
/// when it drops.
pub(crate) struct CliReply(pub(crate) String<{ LOCAL_REPLY_MAX + 3 }>);

impl CliReply {
    fn new() -> Self {
        Self(String::new())
    }
}

impl Drop for CliReply {
    fn drop(&mut self) {
        // Wipes the whole backing buffer, not only the used bytes.
        self.0.zeroize();
    }
}

impl core::ops::Deref for CliReply {
    type Target = String<{ LOCAL_REPLY_MAX + 3 }>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Where a CLI line came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CliSource {
    /// The USB text console (physical access): never gated.
    Console,
    /// `CMD_RUN_CLI_COMMAND` from the app link.
    App,
    /// `TXT_TYPE_CLI_COMMAND` from an allow-listed contact.
    Remote,
}

/// Copies `s` into a zero-padded field, cut to `N` (a C `static const uint8_t x[N] = "..."`).
fn fixed<const N: usize>(s: &str) -> [u8; N] {
    let mut out = [0u8; N];
    let n = s.len().min(N);
    out[..n].copy_from_slice(&s.as_bytes()[..n]);
    out
}

/// A second handle on the same key pair.
fn duplicate_identity(id: &LocalIdentity) -> LocalIdentity {
    let blob = id.export();
    // A blob exported from a valid identity always imports.
    LocalIdentity::import(&blob[..PRV_KEY_SIZE]).expect("exported key re-imports")
}

/// A fresh identity whose key passes `validate_private_key` (ZephCore regenerates otherwise).
fn generate_identity(rng: &mut dyn CryptoRng) -> Option<LocalIdentity> {
    (0..IDENTITY_ATTEMPTS).find_map(|_| {
        let id = LocalIdentity::generate(rng);
        let prv = id.export();
        let mut k = Zeroizing::new([0u8; PRV_KEY_SIZE]);
        k.copy_from_slice(&prv[..PRV_KEY_SIZE]);
        LocalIdentity::validate_private_key(&k).then_some(id)
    })
}

/// A remote `find me` stamped further than this from our clock (when the clock is valid) is
/// dropped: it limits replaying a recorded request after a reboot, when the replay table is
/// empty.
pub const FIND_TS_WINDOW_S: u32 = 300;

/// The boot report of a `/crypto_pol` that could not be read or parsed (console and v-contact).
#[cfg(feature = "crypto-v2")]
pub const CRYPTO_POL_DAMAGED: &str =
    "Crypto policy file damaged: every contact and channel is legacy until set crypto reset\r\n";

/// The boot report of a contacts migration that did not finish (it is retried before the next
/// contacts save; no contact is lost).
pub const CONTACTS_MIGRATION_FAILED: &str =
    "Contacts: converting contacts3 to chunk files failed, retried at the next save\r\n";

/// The boot report of contacts on flash that the table could not take: the load stopped at the
/// first one, and the next save does not keep the rest (as ZephCore).
pub const CONTACTS_OVER_CAPACITY: &str = "Contacts: more contacts stored than the table holds; the rest are dropped at the next save\r\n";

/// Attempts at a usable key before giving up (ZephCore gives up after 100).
const IDENTITY_ATTEMPTS: u32 = 100;

/// The radio preset in the prefs.
fn modem_of(p: &NodePrefs) -> ModemConfig {
    ModemConfig {
        freq_mhz: p.freq,
        bw_khz: p.bw,
        sf: p.sf,
        cr: p.cr,
    }
}

/// Applies the prefs' radio preset and TX power (`radio_reconfigure`).
fn apply_radio(p: &NodePrefs, sys: &mut Sys<'_>) {
    sys.radio.set_modem(modem_of(p));
    sys.radio.set_tx_power(p.tx_power_dbm);
}

impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// A role of which every byte is zero, `const` so a platform can place
    /// it in `.bss` and fill it with [`BootInPlace::boot_in_place`]. Does not touch `radio`.
    pub const fn blank(radio: R) -> Self {
        Self {
            mesh: Mesh::blank(radio),
            zc: ZcPolicy::new(ChatMesh::new(CompanionHandler::blank())),
            cfg: Slot::Empty,
            caps: Slot::Empty,
            iter: ContactIter::NONE,
            sign: SignState::new(),
            key_export: false,
            key_import: false,
            rx_untrusted: false,
            cli_secret: false,
            wifi_staged: false,
            staged_identity: None,
            console: CliConsole::new(),
            wake: None,
            housekeeping_at: 0,
            halt_pending: false,
            retry_at: None,
            tx: TxGuard::new(),
            cad: CadSync::new(),
            power: PowerPolicy::new(),
            vc: VContact::new(),
            shutdown_at: None,
            dmg: dmg::Dmg::new(),
        }
    }

    /// Loads (or generates and saves) the identity, loads prefs, contacts and channels, applies
    /// the radio settings via `sys.radio`, sets the CLI caps from `cfg` and arms the timers.
    /// A new identity is drawn from `id_rng` (a CSPRNG; `sys.env.rng` is for jitter only).
    ///
    /// This builds the role on the stack; firmware uses [`blank`](Self::blank) and
    /// [`BootInPlace::boot_in_place`] instead.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] only on a device error, or [`StoreError::Io`] when
    /// `id_rng` cannot produce a usable key in 100 attempts.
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

    /// This node's identity.
    pub fn identity(&self) -> &Identity {
        self.mesh.self_id().identity()
    }

    /// The node prefs.
    pub fn prefs(&self) -> &NodePrefs {
        &self.zc.inner().handler().prefs
    }

    /// The chat handler (offline queue, prefs, tables state).
    pub fn handler(&self) -> &CompanionHandler {
        self.zc.inner().handler()
    }

    /// The mesh, for inspection.
    pub fn mesh(&self) -> &Mesh<R> {
        &self.mesh
    }

    /// Contacts in the table, transient slots included.
    pub fn num_contacts(&mut self) -> usize {
        self.zc.inner_mut().tables().num_contacts()
    }

    fn h(&mut self) -> &mut CompanionHandler {
        self.zc.inner_mut().handler_mut()
    }

    /// Runs `f` with the handler and a chat context (role-initiated sends).
    fn chat<T>(
        &mut self,
        sys: &mut Sys<'_>,
        f: impl FnOnce(&mut CompanionHandler, &mut ChatCtx<'_, '_>) -> T,
    ) -> T {
        self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, m| {
            zc.inner_mut().with_chat(m, f)
        })
    }

    /// Hands queued frames to the link in order; stops at the first refusal. With nobody
    /// connected they are dropped.
    fn flush(&mut self, link: &mut dyn CompanionLink) {
        let h = self.h();
        if !link.is_connected() {
            h.clear_out();
            return;
        }
        while let Some(f) = h.out.front() {
            let sent = match f.to {
                handler::OutTo::All => link.try_send(&f.frame),
                handler::OutTo::Asker => link.try_send_private(&f.frame),
                handler::OutTo::TrustedAsker => link.try_send_trusted(&f.frame),
            };
            if sent.is_err() {
                break;
            }
            if let Some(mut f) = h.out.pop_front() {
                f.frame.zeroize();
            }
        }
    }

    /// The last client went away (`companion_session_cleanup`): no contact dump, the un-ACKed
    /// message stays queued, the sign buffer and unsent frames are dropped.
    fn session_cleanup(&mut self) {
        self.iter.active = false;
        self.sign.clear();
        let h = self.h();
        h.iter_active = false;
        h.sync_pending = false;
        h.clear_out();
    }

    /// A validated GPS fix and the device's own GPS switch. The fix sets the wall clock (it
    /// arms the mesh time sync's suppression, like a manual set) and the node position in RAM only,
    /// as ZephCore: GPS jitter would otherwise rewrite the prefs on nearly every fix. The switch goes
    /// to the prefs. Also keeps what telemetry reports of the receiver.
    fn gps_step(&mut self, sys: &mut Sys<'_>, fx: &mut Effects) {
        let p = crate::gps::poll(sys, &self.h().timesync);
        let now_ms = sys.env.ms.millis();
        let h = self.h();
        let clock = sys.env.rtc.now();
        crate::gps::track_unvouched(&*sys.board, &mut h.timesync, now_ms, clock);
        let mut clock_set = false;
        if let Some(f) = p.fix {
            h.prefs.node_lat = f.lat;
            h.prefs.node_lon = f.lon;
            // A time set on an unset clock and not vouched for yet (`AppliedFix::vouched`)
            // leaves the mesh time sync free to correct it, and the v-contact waits.
            if f.clock.is_some() && f.vouched {
                h.timesync.note_manual_sync(now_ms);
                clock_set = true;
            }
        }
        // GPS time counts as a valid clock for the v-contact too.
        if clock_set {
            self.vc_clock_synced(sys);
        }
        let h = self.h();
        if let Some(on) = p.toggled {
            h.prefs.gps_enabled = u8::from(on);
            fx.save |= SaveMask::PREFS;
        }
        let g = sys.board.gps().filter(|g| g.enabled());
        let pos = g.and_then(|g| g.info(now_ms).position_ndeg);
        h.gps_have = pos.is_some();
        if let (Some(g), Some((la, lo))) = (g, pos) {
            h.gps_lat = crate::gps::ndeg_to_deg_f32(la);
            h.gps_lon = crate::gps::ndeg_to_deg_f32(lo);
            h.gps_alt_m = g.state().alt_cm as f32 / 100.0;
        }
        if core::mem::take(&mut h.gps_fresh)
            && let Some(g) = g
        {
            g.request_fresh_fix();
        }
    }

    /// `sendSelfAdvert`: honours the location policy, the path-hash mode and the default scope.
    fn send_self_advert(&mut self, flood: bool, sys: &mut Sys<'_>) -> bool {
        self.chat(sys, |h, c| {
            let name = h.prefs.node_name;
            let loc =
                (h.prefs.advert_loc_policy != 0).then_some((h.prefs.node_lat, h.prefs.node_lon));
            let Some(pkt) = c.create_self_advert(&name, loc) else {
                return false;
            };
            if flood {
                let scope = h.default_scope();
                h.send_flood_with_scope(c.mesh(), &scope, pkt, 0);
            } else {
                c.mesh().send_zero_hop(pkt, None, 0);
            }
            true
        })
    }

    /// The on-screen UI's switches: LEDs, buzzer, BLE and GPS are prefs only (the platform acts on
    /// them itself); off-grid retunes the radio like the CLI's `set repeat`. Saves on a change.
    fn ui_requests(&mut self, ev: MeshEvent, sys: &mut Sys<'_>, fx: &mut Effects) {
        use crate::ui::{EV_OFFGRID_OFF, EV_OFFGRID_ON, apply_prefs_events};
        if apply_prefs_events(ev, &mut self.h().prefs) {
            fx.save |= SaveMask::PREFS;
        }
        // Off wins when both arrive in one step, as for the other switches.
        let og = if ev.contains(EV_OFFGRID_OFF) {
            Some(false)
        } else if ev.contains(EV_OFFGRID_ON) {
            Some(true)
        } else {
            None
        };
        if let Some(on) = og {
            let p = &mut self.h().prefs;
            let r = crate::cli::offgrid::offgrid_set(p, on);
            if matches!(
                r,
                crate::cli::offgrid::OffgridResult::Set
                    | crate::cli::offgrid::OffgridResult::Retuned
            ) {
                fx.save |= SaveMask::PREFS;
            }
            if r == crate::cli::offgrid::OffgridResult::Retuned {
                let p = self.h().prefs.clone();
                apply_radio(&p, sys);
            }
        }
    }

    /// The command came from the app over an untrusted link (TCP).
    fn untrusted_app(&self, source: CliSource) -> bool {
        source == CliSource::App && self.rx_untrusted
    }

    /// Publishes the transmit gate to the radio (see [`crate::tx_guard`]): the companion applies
    /// app presets live, so only a CLI `set radio` leaves a change pending a reboot.
    fn publish_tx_gate(&self, sys: &mut Sys<'_>) {
        let p = &self.zc.inner().handler().prefs;
        let saved = modem_of(p);
        let active = sys.radio.modem().map(|(c, _)| c);
        let gate = self.tx.gate(&saved, active, false);
        sys.radio.set_tx_gate(gate);
    }

    /// Runs one CLI line (`CompanionMesh::handleCommand` and `companion_cli_exec`); the
    /// role-side effects are carried out here.
    fn run_cli(
        &mut self,
        line: &[u8],
        sender_ts: u32,
        source: CliSource,
        sys: &mut Sys<'_>,
        fx: &mut Effects,
    ) -> CliReply {
        self.cli_secret = false;
        // Damaged-packet recovery: this port's own commands, local only (a remote contact
        // reaches only upstream's companion commands).
        if source != CliSource::Remote
            && let Some(r) = self.dmg_cli(line, sys, fx)
        {
            return r;
        }
        let mut reply = CliReply::new();
        // The crypto policy commands: local only, and only in an image with the feature.
        #[cfg(feature = "crypto-v2")]
        if self.crypto_cli(line, source, &mut reply) {
            if self.h().crypto.take_dirty() {
                fx.save |= SaveMask::CRYPTO;
            }
            return reply;
        }
        // The find-me lines are the companion's own; every other line is unchanged.
        if self.find_cli(line, source, sys, &mut reply) {
            if self.h().find.take_dirty() {
                fx.save |= SaveMask::FIND;
            }
            return reply;
        }
        // `wifi.keyexport` too, but for a remote contact and without companion WiFi it is unknown.
        if source != CliSource::Remote && self.caps.get().companion_wifi {
            let untrusted = self.untrusted_app(source);
            let staged = self.wifi_staged;
            let prefs = &mut self.h().prefs;
            let before = prefs.wifi_key_export;
            if key_export_cli(line, untrusted, staged, prefs, &mut reply) {
                if prefs.wifi_key_export != before {
                    fx.save |= SaveMask::PREFS;
                }
                return reply;
            }
        }
        let gated = source != CliSource::Console;
        // The app's CLI over an untrusted link (TCP) never reaches the key or the WiFi password,
        // and cannot erase the node, power it off or put it in its flashing mode.
        let untrusted = self.untrusted_app(source);
        let (cfx, host_save) = {
            let mut host = cli_host::Host {
                mesh: &mut self.mesh,
                zc: &mut self.zc,
                sys: &mut *sys,
                cfg: self.cfg.get(),
                caps: self.caps.get(),
                staged: &mut self.staged_identity,
                save: SaveMask::NONE,
                key_export: !gated || (self.key_export && !untrusted),
                key_import: !gated || (self.key_import && !untrusted),
                wifi_pwd_readable: source != CliSource::Remote && !untrusted,
                halt_ok: !untrusted,
                factory_reset_ok: !untrusted,
                secret: false,
                to_console: !gated,
                app_link: source == CliSource::App,
                vc: &mut self.vc,
            };
            let cfx = cli::handle_bytes_no_filter(line, sender_ts, &mut reply.0, &mut host);
            self.cli_secret = host.secret;
            (cfx, host.save)
        };
        fx.save |= cfx.save | host_save;
        // A `wifi.*` setting changed: `wifi.keyexport` cannot go on before the reboot. When the
        // caller may not set `wifi.keyexport`, turn it off, so that it cannot choose the network
        // the private key is exposed on. (A line that only mentions a setting counts too, which
        // is the safe side.)
        if cfx.save.contains(SaveMask::PREFS) && line.windows(5).any(|w| w == b"wifi.") {
            self.wifi_staged = true;
            if source == CliSource::Remote || untrusted {
                self.h().prefs.wifi_key_export = 0;
            }
        }
        fx.reboot = fx.reboot.or(cfx.reboot);
        fx.power_off |= cfx.power_off;
        fx.factory_reset |= cfx.factory_reset;
        // `set autoshutdown` restarts the confirmation count; the alert threshold re-arms.
        if cfx.reset_shutdown_count {
            self.power.reset_shutdown_count();
        }
        if cfx.rearm_battery_alert {
            self.power.rearm_alert();
        }
        if let Some(a) = cfx.advert {
            self.send_self_advert(a.flood, sys);
        }
        // `set radio` / `set freq` is a deliberate preset, waiting for the reboot.
        if matches!(cfx.radio_reconfigure, Some(RadioChange::KeepRunning(_))) {
            self.tx.mark_configured();
        }
        self.publish_tx_gate(sys);
        // ZephCore's companion applies none of these live: `set tx` and `set radio` take
        // effect at the next boot, `tempradio` is a stub, and the companion has no discovery.
        reply
    }

    /// Remote CLI commands queued by the mesh hooks; each reply goes back as CLI data after
    /// `CLI_REPLY_DELAY_MS`.
    fn run_remote_cli(&mut self, sys: &mut Sys<'_>, fx: &mut Effects) -> bool {
        let mut ran = false;
        while let Some(job) = self.h().cli_queue.pop_front() {
            // Checked again here: two copies of one command can be queued in the same poll.
            if !self.h().cli_ts_fresh(&job.pub_key, job.sender_ts) {
                continue;
            }
            let (tag, cmd) = split_tag(cli_line(&job.text));
            let find = match parse_find_me(cmd) {
                Some(Ok(c)) => Some(c),
                _ => None,
            };
            // A sender only on the find allow list runs `find me` and nothing else, and only
            // while it is still listed (a deny can come in the same poll).
            if job.find_only && (find.is_none() || !self.h().find.is_allowed(&job.pub_key)) {
                continue;
            }
            // With a valid clock, a find request far from it is dropped as a possible replay.
            let rtc = sys.env.rtc.now();
            if find.is_some()
                && self.clock_valid(rtc)
                && rtc.abs_diff(job.sender_ts) > FIND_TS_WINDOW_S
            {
                continue;
            }
            self.h().note_cli_ts(&job.pub_key, job.sender_ts);
            ran = true;
            // A remote command never runs as local, whatever its timestamp.
            let ts = job.sender_ts.max(1);
            let reply = match find {
                // `find me` answers with how the request was heard.
                Some(c) => {
                    let mut r = CliReply::new();
                    let _ = r.0.push_str(tag);
                    let now = sys.env.ms.millis();
                    let admin = !job.find_only;
                    self.h().find.remote(now, c, job.rx, admin, &mut r.0);
                    r
                }
                None => self.run_cli(&job.text, ts, CliSource::Remote, sys, fx),
            };
            let n = reply.len().min(cli::REMOTE_REPLY_MAX);
            self.send_cli_reply(&job.pub_key, job.sender_ts, &reply.as_bytes()[..n], sys);
        }
        ran
    }

    fn send_cli_reply(&mut self, key: &[u8; 32], sender_ts: u32, reply: &[u8], sys: &mut Sys<'_>) {
        use meshcore::chat::{CLI_REPLY_DELAY_MS, MAX_TEXT_LEN, OUT_PATH_UNKNOWN};
        use meshcore::consts::PAYLOAD_TYPE_TXT_MSG;
        use meshcore::txt::TXT_TYPE_CLI_DATA;
        if reply.is_empty() {
            return;
        }
        self.chat(sys, |h, c| {
            let Some(idx) = c.tables().contact_index(key, 32) else {
                return;
            };
            let contact = c.contacts()[idx].clone();
            let Some(secret) = c.mesh().self_id().shared_secret(key) else {
                return;
            };
            let mut ts = c.unique_time();
            if ts == sender_ts {
                ts = ts.wrapping_add(1); // the two timestamps must differ in the CLI view
            }
            let n = reply.len().min(MAX_TEXT_LEN);
            let mut temp = Zeroizing::new([0u8; 5 + MAX_TEXT_LEN]);
            temp[..4].copy_from_slice(&ts.to_le_bytes());
            temp[4] = TXT_TYPE_CLI_DATA << 2;
            temp[5..5 + n].copy_from_slice(&reply[..n]);
            use meshcore::chat::ChatHandler;
            // The contact's envelope, as for every other message to it. A reply too long for
            // it is dropped, never sent in a weaker one.
            let env = h.contact_envelope(&contact);
            let Some(pkt) = c.mesh().create_datagram(
                PAYLOAD_TYPE_TXT_MSG,
                &contact.id,
                secret.as_bytes(),
                &temp[..5 + n],
                env,
            ) else {
                return;
            };
            if contact.out_path_len == OUT_PATH_UNKNOWN {
                h.send_flood_scoped_contact(c.mesh(), &contact, pkt, CLI_REPLY_DELAY_MS);
            } else {
                c.mesh().send_direct(
                    pkt,
                    &contact.out_path,
                    contact.out_path_len,
                    CLI_REPLY_DELAY_MS,
                );
            }
        });
    }

    /// The USB text console: one line per run, replied as `"\r\n  -> <reply>"` then `"\r\n"`.
    fn run_console(&mut self, sys: &mut Sys<'_>, fx: &mut Effects) {
        while let Some(line) = self.console.poll_line(&mut *sys.console) {
            let reply = self.run_cli(&line, 0, CliSource::Console, sys, fx);
            if !reply.is_empty() {
                sys.console.write(b"\r\n  -> ");
                sys.console.write(reply.as_bytes());
            }
            sys.console.write(b"\r\n");
        }
    }

    /// Streams the contact dump while the client that asked for it has room
    /// (`continueContactIteration`).
    ///
    /// Each dump frame goes straight to the link with the reply target pinned to that client,
    /// to that client only (never a copy to another app), and the target the commands left is
    /// put back afterwards, so a command from another client in between neither gets the dump
    /// nor loses its own replies. A frame the link refuses is built again next time (the
    /// position does not advance). The dump ends when its client has left, even while another
    /// app stays connected.
    fn continue_iteration(&mut self, link: &mut dyn CompanionLink) {
        if !self.iter.active {
            return;
        }
        // First of all: a reply that waits for another app must not keep the dump of a client
        // that has left alive.
        if !crate::link::has_client(link, self.iter.client) {
            self.end_iteration();
            return;
        }
        // Replies to the last command go first, to the client that sent it.
        self.flush(link);
        if !self.h().out.is_empty() {
            return;
        }
        let commands_client = link.reply_target();
        link.set_reply_target(self.iter.client);
        self.stream_contacts(link);
        link.set_reply_target(commands_client);
    }

    /// Ends the contact dump without its last frame (its client is gone, or asked anew).
    fn end_iteration(&mut self) {
        self.iter.active = false;
        self.h().iter_active = false;
    }

    fn stream_contacts(&mut self, link: &mut dyn CompanionLink) {
        use handler::contact_frame;
        use meshcore::advert::ADV_TYPE_NONE;
        use meshcore::companion::{ContactFrame, EndOfContacts, RESP_CODE_CONTACT};
        while self.iter.active && link.is_connected() && link.has_dump_room() {
            let it = self.iter;
            if it.idx < it.num {
                let frame = self
                    .zc
                    .inner_mut()
                    .tables()
                    .contacts()
                    .get(it.idx)
                    .filter(|c| c.adv_type != ADV_TYPE_NONE && c.lastmod > it.since)
                    .map(|c| (c.lastmod, contact_frame(RESP_CODE_CONTACT, c)));
                if let Some((lastmod, f)) = frame {
                    if lastmod > self.iter.lastmod {
                        self.iter.lastmod = lastmod;
                    }
                    let mut buf = [0u8; ContactFrame::LEN];
                    let n = f.encode(&mut buf).unwrap_or(0);
                    if link.try_send_private(&buf[..n]).is_err() {
                        return;
                    }
                }
                self.iter.idx += 1;
            } else if it.idx == it.num {
                // The v-contact, a virtual last entry. `vc` implies it is activated, so the app
                // never sees a 1970 timestamp.
                if it.vc && self.vc.lastmod > it.since {
                    if self.vc.lastmod > self.iter.lastmod {
                        self.iter.lastmod = self.vc.lastmod;
                    }
                    let f = contact_frame(RESP_CODE_CONTACT, &self.vc.contact(self.prefs()));
                    let mut buf = [0u8; ContactFrame::LEN];
                    let n = f.encode(&mut buf).unwrap_or(0);
                    if link.try_send_private(&buf[..n]).is_err() {
                        return;
                    }
                }
                self.iter.idx += 1;
            } else {
                let mut buf = [0u8; EndOfContacts::LEN];
                let n = EndOfContacts {
                    most_recent_lastmod: it.lastmod,
                }
                .encode(&mut buf)
                .unwrap_or(0);
                if link.try_send_private(&buf[..n]).is_err() {
                    return;
                }
                self.iter.active = false;
                self.h().iter_active = false;
            }
        }
    }

    /// `mesh.poll`, maintenance when due, and the wake to come back at.
    fn poll_mesh(&mut self, sys: &mut Sys<'_>) {
        let n = self.zc.inner_mut().tables().num_contacts();
        self.h().known_contacts = n;
        self.h().clear_full_pending();
        let mut w = self.mesh.poll(&mut self.zc, &mut sys.env);
        let now = sys.env.ms.millis();
        if self.mesh.ms_until_maintenance(&self.zc, now) == Some(0) {
            self.mesh.maintenance(&mut self.zc, &mut sys.env);
            w = self.mesh.poll(&mut self.zc, &mut sys.env);
        }
        // A v2 mark never outlives the packet it came with.
        #[cfg(feature = "crypto-v2")]
        {
            self.h().v2_pending = None;
        }
        let now = sys.env.ms.millis();
        // After the mesh, as ZephCore's loop: what this poll received is handled before a wait
        // that ran out in the meantime counts as a miss.
        self.h().count_missed_acks(now);
        self.wake = match w {
            Wake::Now => Some(now),
            Wake::At(t) => Some(t),
            Wake::Idle => None,
        };
    }

    /// The housekeeping tick: lazy writes and the MSG_WAITING watchdog.
    /// After the dispatch: relaxes CAD once TX starvation was reported, and saves the prefs when
    /// the radio's CAD offset or base changed (`onCadOffsetChanged`).
    fn cad_step(&mut self, sys: &mut Sys<'_>, fx: &mut Effects) {
        if self.cad.radio_restarted(&*sys.radio) {
            self.mesh.add_err_flags(ERR_EVENT_STARTRX_TIMEOUT);
        }
        let relax = self.zc.take_cad_relax();
        let prefs = &mut self.zc.inner_mut().handler_mut().prefs;
        if self.cad.step(relax, prefs, &mut *sys.radio) {
            fx.save |= SaveMask::PREFS;
        }
    }

    fn timers(&mut self, now: u32, link_up: bool, fx: &mut Effects) {
        let h = self.h();
        if let Some(t) = h.dirty_contacts
            && is_due(now, t)
        {
            h.dirty_contacts = None;
            fx.save |= SaveMask::CONTACTS;
        }
        // A failed contacts save re-arms the lazy write (unless a nearer one is pending).
        if let Some(delay) = h.contacts_retry.take() {
            let at = now.wrapping_add(delay);
            if h.dirty_contacts
                .is_none_or(|t| t.wrapping_sub(at) as i32 > 0)
            {
                h.dirty_contacts = Some(at);
            }
        }
        // A failed channels or prefs save is retried the same way.
        if let Some(delay) = h.channels_retry.take() {
            let at = now.wrapping_add(delay);
            if h.dirty_channels
                .is_none_or(|t| t.wrapping_sub(at) as i32 > 0)
            {
                h.dirty_channels = Some(at);
            }
        }
        if let Some(delay) = h.prefs_retry.take() {
            h.dirty_prefs = Some(now.wrapping_add(delay));
        }
        // A failed write of the saved adverts is tried again later (and not before), the
        // records staying in RAM. Otherwise the batch goes out when its time is up.
        if let Some(no_space) = h.blobs.take_failed() {
            let e = if no_space {
                StoreError::NoSpace
            } else {
                StoreError::Io
            };
            h.blobs.retry_at(now, retry_delay(e));
        } else if h.blobs.take_due(now) {
            fx.save |= SaveMask::BLOBS;
        }
        if let Some(t) = h.dirty_prefs
            && is_due(now, t)
        {
            h.dirty_prefs = None;
            fx.save |= SaveMask::PREFS;
        }
        if let Some(delay) = h.find_retry.take() {
            h.dirty_find = Some(now.wrapping_add(delay));
        }
        if let Some(t) = h.dirty_find
            && is_due(now, t)
        {
            h.dirty_find = None;
            fx.save |= SaveMask::FIND;
        }
        // The crypto policy table: written at once after a change (an upgrade from the mesh
        // hooks), and retried like the find-me list after a failure.
        #[cfg(feature = "crypto-v2")]
        {
            if let Some(delay) = h.crypto_retry.take() {
                h.dirty_crypto = Some(now.wrapping_add(delay));
            }
            if h.crypto.take_dirty() {
                h.dirty_crypto = None;
                fx.save |= SaveMask::CRYPTO;
            }
            if let Some(t) = h.dirty_crypto
                && is_due(now, t)
            {
                h.dirty_crypto = None;
                fx.save |= SaveMask::CRYPTO;
            }
        }
        if core::mem::take(&mut h.full_notify) {
            h.push(&[PUSH_CODE_CONTACTS_FULL]);
        }
        if let Some(t) = h.dirty_channels
            && is_due(now, t)
        {
            h.dirty_channels = None;
            fx.save |= SaveMask::CHANNELS;
        }
        if is_due(now, self.housekeeping_at) {
            self.housekeeping_at = now.wrapping_add(HOUSEKEEPING_INTERVAL_MS);
            if link_up {
                self.msg_waiting_watchdog(now);
            }
        }
    }

    /// The low-battery policy: samples the battery every 30 s; after three low readings with no
    /// external power it sends the battery alert through the v-contact (when the v-contact is
    /// on) or powers off. The role flushes its lazy writes in the same step (see `on_event`).
    ///
    /// The power-off: with an app connected and the v-contact on, the notice "Powering off: low
    /// battery" goes out live and the node powers off [`VC_SHUTDOWN_GRACE_MS`] later without
    /// saving the reason; otherwise at once, with the `Low Voltage` reason saved for the next boot.
    ///
    /// Where the board cannot tell external power, the alert goes out and the node is never cut
    /// off.
    fn power_step(&mut self, now: u32, sys: &mut Sys<'_>, fx: &mut Effects) {
        if let Some(t) = self.shutdown_at
            && is_due(now, t)
        {
            self.shutdown_at = None;
            fx.low_battery = true;
            fx.low_battery_quiet = true;
        }
        if self.halt_pending {
            return;
        }
        let p = &self.zc.inner().handler().prefs;
        let vc_on = p.v_contact_enabled != 0;
        let cfg = PowerConfig {
            auto_shutdown_mv: if self.caps.get().auto_shutdown {
                p.auto_shutdown_mv
            } else {
                0
            },
            v_battery_alert_mv: p.v_battery_alert_mv,
            alert_enabled: vc_on,
            cells: self.caps.get().battery_cells(),
        };
        let board = &mut *sys.board;
        let acts = self.power.tick(now, &cfg, || BatterySample {
            mv: board.battery_mv().unwrap_or(0),
            external_power: board.external_powered(),
        });
        if let Some((mv, at)) = acts.alert {
            let mut msg: String<48> = String::new();
            let _ = fmt::Write::write_fmt(
                &mut msg,
                format_args!("Battery low: {mv} mV (alert at {at} mV)"),
            );
            self.vc_notify(&msg, sys);
        }
        if acts.shutdown {
            // A node about to power off for a flat battery does not keep sounding.
            self.h().find.stop();
            if sys.link.is_connected() && vc_on {
                self.vc_notify("Powering off: low battery", sys);
                self.shutdown_at = Some(now.wrapping_add(VC_SHUTDOWN_GRACE_MS));
            } else {
                fx.low_battery = true;
            }
        }
    }

    /// `msgWaitingWatchdog`: re-prompt once the app has been quiet with messages queued.
    fn msg_waiting_watchdog(&mut self, now: u32) {
        let h = self.h();
        if h.offline.is_empty() || h.msg_wait_held(now) {
            return;
        }
        if now.wrapping_sub(h.last_sync_req_ms) < MSGWAIT_REPROMPT_MS
            || now.wrapping_sub(h.last_msgwait_ms) < MSGWAIT_REPROMPT_MS
        {
            return;
        }
        h.push_msg_waiting(now);
    }

    /// The pending lazy writes, cleared (`flushPendingWrites`, before a reboot or power-off).
    fn take_dirty(&mut self) -> SaveMask {
        let h = self.h();
        let mut m = SaveMask::NONE;
        if h.dirty_contacts.take().is_some() {
            m |= SaveMask::CONTACTS;
        }
        if h.dirty_channels.take().is_some() {
            m |= SaveMask::CHANNELS;
        }
        if h.dirty_prefs.take().is_some() {
            m |= SaveMask::PREFS;
        }
        if h.dirty_find.take().is_some() {
            m |= SaveMask::FIND;
        }
        #[cfg(feature = "crypto-v2")]
        if h.dirty_crypto.take().is_some() | h.crypto.take_dirty() {
            m |= SaveMask::CRYPTO;
        }
        // The saved adverts wait up to BLOB_FLUSH_MS in RAM: a halt writes them now. Not inside
        // a failed write's backoff (that would retry on every step); the platform's final
        // `flush_pending` (run_mesh, the sim) forces one last try, so change neither alone.
        if h.blobs.request_flush(false) {
            m |= SaveMask::BLOBS;
        }
        m
    }
}

/// `vcontactPushAdvert`: stamps the v-contact and pushes it to the app as `PUSH_CODE_NEW_ADVERT`
/// (a rename, a re-enable, a first activation). Nothing while it is off, hidden this session, or
/// the clock is not valid yet (it would say 1970; the first time source activates it).
pub(super) fn vc_push_advert(
    vc: &mut VContact,
    h: &mut CompanionHandler,
    rtc_now: u32,
    epoch: u32,
) {
    use meshcore::companion::{ContactFrame, PUSH_CODE_NEW_ADVERT};
    if h.prefs.v_contact_enabled == 0 || vc.hidden || rtc_now < epoch {
        return;
    }
    vc.lastmod = rtc_now;
    let f = handler::contact_frame(PUSH_CODE_NEW_ADVERT, &vc.contact(&h.prefs));
    let mut buf = [0u8; ContactFrame::LEN];
    let n = f.encode(&mut buf).unwrap_or(0);
    h.push(&buf[..n]);
}

/// `vcontactPushDeleted`: tells the app to drop the v-contact.
pub(super) fn vc_push_deleted(vc: &VContact, h: &mut CompanionHandler) {
    use meshcore::companion::PUSH_CODE_CONTACT_DELETED;
    let mut f = [0u8; 1 + meshcore::consts::PUB_KEY_SIZE];
    f[0] = PUSH_CODE_CONTACT_DELETED;
    f[1..].copy_from_slice(&vc.pubkey);
    h.push(&f);
}

/// The v-contact glue (`app/VContact.cpp` and its call sites).
impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// Whether the v-contact is on (`isVContactEnabled`).
    fn vc_enabled(&self) -> bool {
        self.prefs().v_contact_enabled != 0
    }

    /// `vcontactClockValid`: a clock before the firmware build time was never set.
    fn clock_valid(&self, rtc_now: u32) -> bool {
        rtc_now >= self.cfg.get().build_epoch
    }

    /// Pushes the v-contact to the app (see [`vc_push_advert`]).
    fn vc_push_advert(&mut self, rtc_now: u32) {
        let epoch = self.cfg.get().build_epoch;
        let h = self.zc.inner_mut().handler_mut();
        vc_push_advert(&mut self.vc, h, rtc_now, epoch);
    }

    /// Pushes the v-contact's deletion to the app.
    fn vc_push_deleted(&mut self) {
        let h = self.zc.inner_mut().handler_mut();
        vc_push_deleted(&self.vc, h);
    }

    /// `vcontactFlushConfirm`: sends the held `SEND_CONFIRMED` now (trip time 0: it never left
    /// the node).
    fn vc_flush_confirm(&mut self) {
        use meshcore::companion::PUSH_CODE_SEND_CONFIRMED;
        if let Some(ack) = self.vc.take_confirm() {
            let mut f = [0u8; 9];
            f[0] = PUSH_CODE_SEND_CONFIRMED;
            f[1..5].copy_from_slice(&ack.to_le_bytes());
            self.h().push(&f);
        }
    }

    /// Holds `ack` for [`VC_CONFIRM_DELAY_MS`]; a confirm still held is sent first (it is past
    /// the window that needed holding) rather than overwritten.
    fn vc_arm_confirm(&mut self, ack: u32, now: u32) {
        self.vc_flush_confirm();
        self.vc
            .arm_confirm(ack, now.wrapping_add(VC_CONFIRM_DELAY_MS));
    }

    /// `vcontactQueueText`: queues `text` as v-contact messages (see [`VContact::chunks`]) with
    /// increasing timestamps, then prompts the app with `MSG_WAITING` unless the post-APP_START
    /// hold or a contact dump is on, or the app hid the v-contact this session (the messages stay
    /// queued either way).
    fn vc_queue_text(&mut self, text: &str, sys: &mut Sys<'_>) {
        let mut prefix = [0u8; 6];
        prefix.copy_from_slice(&self.vc.pubkey[..6]);
        for mut chunk in VContact::chunks(text) {
            let ts = self.chat(sys, |_, c| c.unique_time());
            self.h().queue_vcontact_text(prefix, ts, chunk.as_bytes());
            // A CLI reply can hold a key or a password (`get prv.key`): no copy is left behind.
            chunk.zeroize();
        }
        let now = sys.env.ms.millis();
        let hidden = self.vc.hidden;
        let h = self.h();
        if !h.msg_wait_held(now) && !hidden {
            h.push_msg_waiting(now);
        }
    }

    /// `vcontactNotify`: a notice from the node (battery alert, power-off, restart reason). While
    /// the clock is not valid it is held (it would be stamped 1970) until
    /// [`vc_clock_synced`](Self::vc_clock_synced).
    pub(crate) fn vc_notify(&mut self, text: &str, sys: &mut Sys<'_>) {
        if !self.vc_enabled() || text.is_empty() {
            return;
        }
        if !self.clock_valid(sys.env.rtc.now()) {
            self.vc.hold(text);
            return;
        }
        self.vc_queue_text(text, sys);
    }

    /// `vcontactClockSynced`: a time source ran. With a valid clock, activates a v-contact that was
    /// waiting for one (an advert push) and queues the held notices. Checks its own conditions,
    /// so it is called wherever the clock may have become valid.
    fn vc_clock_synced(&mut self, sys: &mut Sys<'_>) {
        let rtc_now = sys.env.rtc.now();
        if !self.vc_enabled() || !self.clock_valid(rtc_now) {
            return;
        }
        if self.vc.lastmod == 0 {
            self.vc_push_advert(rtc_now);
        }
        for mut notice in self.vc.take_pending() {
            self.vc_queue_text(&notice, sys);
            notice.zeroize();
        }
    }
}

/// A contact named by a find CLI argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    One([u8; 32]),
    NotFound,
    Ambiguous,
}

impl Pick {
    /// The single match of `it`, if there is exactly one.
    fn of<'a>(mut it: impl Iterator<Item = &'a ContactInfo>) -> Self {
        match (it.next(), it.next()) {
            (None, _) => Self::NotFound,
            (Some(c), None) => Self::One(c.id.pub_key),
            (Some(_), Some(_)) => Self::Ambiguous,
        }
    }

    /// The CLI error for a failed pick.
    fn error(self) -> &'static str {
        match self {
            Self::Ambiguous => "Error: ambiguous name",
            _ => "Error: contact not found",
        }
    }
}

/// The bytes of a hex public-key prefix: an even number of hex digits, 8 to 64.
fn hex_prefix(s: &str) -> Option<heapless::Vec<u8, 32>> {
    let b = s.as_bytes();
    if !(8..=64).contains(&b.len())
        || !b.len().is_multiple_of(2)
        || !b.iter().all(u8::is_ascii_hexdigit)
    {
        return None;
    }
    let mut v = heapless::Vec::new();
    v.resize(b.len() / 2, 0).ok()?;
    cli::util::from_hex(&mut v, b);
    Some(v)
}

/// The argument after the command words `head`: `Some("")` when there is none, `None` when the
/// line is another command.
fn find_arg<'a>(cmd: &'a str, head: &str) -> Option<&'a str> {
    cmd.strip_prefix(head)
        .filter(|r| r.is_empty() || r.starts_with(' '))
        .map(str::trim)
}

/// Runs `get wifi.keyexport` or `set wifi.keyexport <0|1>` (the opt-in for the private key export
/// over WiFi) into `r`. `staged`: a `wifi.*` setting waits for a reboot. False, with `r` untouched,
/// for any other line: the CLI then answers it. The caller handles where the line is unknown (a
/// remote contact, an image without companion WiFi).
#[inline(never)] // smaller than inlined into `run_cli`
fn key_export_cli(
    line: &[u8],
    untrusted: bool,
    staged: bool,
    prefs: &mut NodePrefs,
    r: &mut CliReply,
) -> bool {
    let (tag, cmd) = split_tag(cli_line(line));
    let set = cmd.strip_prefix("set wifi.keyexport ");
    if set.is_none() && cmd != "get wifi.keyexport" {
        return false;
    }
    let mut name = "";
    let text = match set {
        None if prefs.wifi_key_export != 0 => "> 1",
        None => "> 0",
        // The TCP port has no authentication: it must not grant itself the key.
        Some(_) if untrusted => cli::REFUSED_OVER_WIFI,
        // Exactly 0 or 1: a typo never turns it on.
        Some("0") => {
            prefs.wifi_key_export = 0;
            "> wifi.keyexport is now 0"
        }
        // The node is still on the network it had at boot, which the owner may be leaving because
        // it is not theirs: the key must not open there.
        Some("1") if staged => "Err - WiFi settings changed, reboot first",
        Some("1") => {
            prefs.wifi_key_export = 1;
            // Nothing changed since boot, so the saved network is the live one: the owner sees
            // where the key opens.
            name = match cli_line(&prefs.wifi_ssid) {
                "" => "(not set)",
                ssid => ssid,
            };
            "> wifi.keyexport is now 1. Warning: anyone who can reach the WiFi port can copy the \
             private key. Network: "
        }
        Some(_) => "ERROR: use 0|1",
    };
    for part in [tag, text, name] {
        let _ = r.0.push_str(part);
    }
    true
}

/// The find-me CLI (companion only).
impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// Runs a find-me line (`find me`, `find beep`, `find stop`, `get find*`, `set find.*`)
    /// into `reply`. False, with `reply` untouched, for any other line.
    fn find_cli(
        &mut self,
        line: &[u8],
        source: CliSource,
        sys: &mut Sys<'_>,
        reply: &mut CliReply,
    ) -> bool {
        use core::fmt::Write;
        let now = sys.env.ms.millis();
        // An `xx|` tag is echoed in front of the reply, as the CLI does.
        let (tag, cmd) = split_tag(cli_line(line));
        let cmd = cmd.trim_end();
        // The owner at the device: its stop holds off remote restarts for a while.
        let owner = source != CliSource::Remote;
        // What reaches the user: one mesh message, one app frame, or a console line.
        let cap = match source {
            CliSource::Remote => cli::REMOTE_REPLY_MAX,
            CliSource::App => meshcore::consts::MAX_FRAME_SIZE - 1,
            CliSource::Console => LOCAL_REPLY_MAX,
        };
        let r = &mut reply.0;
        let _ = r.push_str(tag);
        let find = &mut self.zc.inner_mut().handler_mut().find;
        let text = if let Some(p) = parse_find_me(cmd) {
            match p {
                Ok(c) => {
                    match c {
                        FindCmd::Start(secs) if owner => find.start_by_owner(now, secs),
                        FindCmd::Start(secs) => find.start(now, secs),
                        FindCmd::Stop if owner => find.stop_by_owner(now),
                        FindCmd::Stop => find.stop(),
                    }
                    let _ = find.write_local_reply(now, r);
                    return true;
                }
                Err(_) => "Error: range 1-600",
            }
        } else if let Some(arg) = find_arg(cmd, "find beep") {
            self.find_send(arg, FindCmd::Start(FIND_DEFAULT_SECS), sys)
        } else if let Some(arg) = find_arg(cmd, "find stop") {
            self.find_send(arg, FindCmd::Stop, sys)
        } else if cmd == "get find.allow" {
            self.find_write_allow(r, cap);
            return true;
        } else if cmd == "get find.last" {
            let Some(key) = self.h().find.last().map(|l| l.key) else {
                let _ = r.push_str("> none");
                return true;
            };
            let name = self.find_name(&key);
            let _ = self.h().find.write_last(now, &name, r);
            return true;
        } else if cmd == "get find" {
            let _ = self.h().find.write_status(now, r);
            return true;
        } else if let Some(arg) = find_arg(cmd, "set find.allow") {
            // The allow list lets a contact start the alert remotely: never granted over TCP.
            if self.untrusted_app(source) {
                let _ = r.write_str(cli::REFUSED_OVER_WIFI);
                return true;
            }
            match self.find_pick(arg) {
                Pick::One(k) => match self.h().find.allow(&k) {
                    Ok(()) => "OK",
                    Err(_) => "Error: list full",
                },
                p => p.error(),
            }
        } else if let Some(arg) = find_arg(cmd, "set find.deny") {
            self.find_deny(arg)
        } else {
            r.clear();
            return false;
        };
        let _ = r.write_str(text);
        true
    }

    /// `find beep` / `find stop`: sends `find me` (or `find me stop`) as a CLI command to the
    /// named contact and waits for its reply. `OK` only when the DM went out.
    fn find_send(&mut self, arg: &str, cmd: FindCmd, sys: &mut Sys<'_>) -> &'static str {
        use meshcore::txt::TXT_TYPE_CLI_COMMAND;
        let target = match self.find_pick(arg) {
            Pick::One(k) => k,
            p => return p.error(),
        };
        let text: &[u8] = match cmd {
            FindCmd::Start(_) => b"find me",
            FindCmd::Stop => b"find me stop",
        };
        let now = sys.env.ms.millis();
        let sent = self.chat(sys, |h, c| {
            let ts = c.unique_time();
            c.send_command_data(h, &target, ts, 0, TXT_TYPE_CLI_COMMAND, text)
                .is_ok()
        });
        if !sent {
            return "Error: send failed";
        }
        self.h().find.note_sent(&target, now);
        "OK"
    }

    /// `set find.deny <name|hex|all>`. A hex prefix is matched against the list itself, so an
    /// entry whose contact was deleted can still be removed.
    fn find_deny(&mut self, arg: &str) -> &'static str {
        let find_deny = |f: &mut Find, key: &[u8]| match f.deny(key) {
            Ok(()) => "OK",
            Err(AllowError::NotListed | AllowError::Full) => "Error: not in list",
        };
        if arg == "all" {
            self.h().find.deny_all();
            return "OK";
        }
        match self.find_pick(arg) {
            Pick::One(k) => return find_deny(&mut self.h().find, &k),
            Pick::Ambiguous => return Pick::Ambiguous.error(),
            Pick::NotFound => {}
        }
        match hex_prefix(arg) {
            Some(p) => find_deny(&mut self.h().find, &p),
            None => "Error: not in list",
        }
    }

    /// The contact named `arg` exactly; with no such name, the contact whose key starts with
    /// the hex prefix `arg`.
    fn find_pick(&mut self, arg: &str) -> Pick {
        use meshcore::advert::ADV_TYPE_NONE;
        let t = self.zc.inner_mut().tables();
        let live = || t.contacts().iter().filter(|c| c.adv_type != ADV_TYPE_NONE);
        if arg.is_empty() {
            return Pick::NotFound;
        }
        let by_name = Pick::of(live().filter(|c| meshcore::txt::c_str(&c.name) == arg.as_bytes()));
        if by_name != Pick::NotFound {
            return by_name;
        }
        match hex_prefix(arg) {
            Some(p) => Pick::of(live().filter(|c| c.id.pub_key.starts_with(&p))),
            None => Pick::NotFound,
        }
    }

    /// The contact name for an allow-list key prefix, or the prefix in hex when it is not a
    /// contact (or has no name).
    fn find_name(&mut self, key: &[u8; FIND_KEY_PREFIX]) -> String<32> {
        use meshcore::advert::ADV_TYPE_NONE;
        let mut out: String<32> = String::new();
        let t = self.zc.inner_mut().tables();
        let name = t
            .contacts()
            .iter()
            .find(|c| c.adv_type != ADV_TYPE_NONE && c.id.pub_key.starts_with(key))
            .map(|c| meshcore::txt::c_str(&c.name))
            .filter(|n| !n.is_empty());
        match name {
            Some(n) => {
                let _ = out.push_str(cli::util::utf8_prefix(n));
            }
            None => cli::util::write_hex(&mut out, key),
        }
        out
    }

    /// `get find.allow`: `> none`, or the names (or hex prefixes) separated by commas, cut with
    /// `,...` where the next one would not fit in `cap`.
    fn find_write_allow(&mut self, r: &mut String<{ LOCAL_REPLY_MAX + 3 }>, cap: usize) {
        let keys: heapless::Vec<[u8; FIND_KEY_PREFIX], { find::FIND_ALLOW_MAX }> =
            self.h().find.allowed().iter().copied().collect();
        if keys.is_empty() {
            let _ = r.push_str("> none");
            return;
        }
        let _ = r.push_str("> ");
        for (i, k) in keys.iter().enumerate() {
            let name = self.find_name(k);
            let sep = if i == 0 { "" } else { "," };
            // Room for `,...` unless this is the last entry.
            let room = if i + 1 == keys.len() { cap } else { cap - 4 };
            if r.len() + sep.len() + name.len() > room {
                let _ = r.push_str(sep);
                let _ = r.push_str("...");
                return;
            }
            let _ = r.push_str(sep);
            let _ = r.push_str(&name);
        }
    }
}

impl<R: Radio, const C: usize, const CH: usize, S: Storage> BootInPlace<S>
    for CompanionRole<R, C, CH>
{
    /// See [`CompanionRole::boot`]. On an error the role is left half-filled and must not be run.
    async fn boot_in_place(
        &mut self,
        storage: &mut S,
        cfg: &BootCfg,
        sys: &mut Sys<'_>,
        id_rng: &mut dyn CryptoRng,
    ) -> Result<BootReport, StoreError> {
        crate::storage::warn_unmountable(&*storage, &mut *sys.console);
        let mut store = CompanionStore::new(&mut *storage, cfg.build);

        // The prefs are loaded straight into the handler.
        let prefs = &mut self.zc.inner_mut().handler_mut().prefs;
        *prefs = NodePrefs::companion(&cfg.build);
        let prefs_load = store.load_prefs(prefs).await?;
        self.tx.boot(store.radio_preset(&prefs_load).await);
        let configured = self.tx.is_configured();
        if !configured {
            sys.console.write(TxGate::BOOT_WARNING.as_bytes());
        }
        // A repeat flag stored on a non-off-grid frequency is dropped.
        if offgrid_normalize(prefs) {
            store.save_prefs(prefs).await?;
        }

        let (id, source) = match store.load_identity().await? {
            IdentityLoad::Loaded(id) => (id, IdentitySource::Loaded),
            IdentityLoad::Recovered(id) => (id, IdentitySource::Recovered),
            IdentityLoad::Missing => {
                let id = generate_identity(id_rng).ok_or(StoreError::Io)?;
                store.save_identity(&id).await?;
                (id, IdentitySource::Generated)
            }
            IdentityLoad::Incoherent { parked } => {
                let id = generate_identity(id_rng).ok_or(StoreError::Io)?;
                store.save_identity(&id).await?;
                (id, IdentitySource::ReplacedIncoherent { parked })
            }
        };

        // Default node name: the first 4 bytes of the public key.
        if prefs.node_name[0] == 0 {
            let k = id.identity().pub_key;
            let mut name: String<9> = String::new();
            let _ = fmt::Write::write_fmt(
                &mut name,
                format_args!("{:02X}{:02X}{:02X}{:02X}", k[0], k[1], k[2], k[3]),
            );
            prefs.node_name[..8].copy_from_slice(name.as_bytes());
        }

        // Contacts: convert a single `contacts3` (or an earlier split layout) to chunk files
        // first. A failure is not fatal: the load still delivers every contact, and the next
        // save retries the conversion before it writes anything.
        if store.migrate_contacts().await.is_err() {
            sys.console.write(CONTACTS_MIGRATION_FAILED.as_bytes());
        }
        let mut added_public = false;
        let mut dup_dropped = false;
        {
            let mut t = self.zc.inner_mut().tables();
            let max_real = C - MAX_ANON_CONTACTS;
            let loaded = store
                .load_contacts(|rec| {
                    // A power cut during a save can leave a contact in two chunks; the first
                    // copy is the newer one, so a key already held is skipped.
                    if t.lookup_contact_by_pub_key(&rec.pub_key, PUB_KEY_SIZE)
                        .is_some()
                    {
                        dup_dropped = true;
                        return true;
                    }
                    t.num_contacts() < max_real
                        && t.load_contact(ContactInfo::from_record(&rec.to_bytes()))
                })
                .await?;
            if loaded.refused {
                sys.console.write(CONTACTS_OVER_CAPACITY.as_bytes());
            }
            store
                .load_channels(|idx, rec| {
                    let i = usize::from(idx);
                    if i >= CH {
                        return false;
                    }
                    let d = ChannelDetails {
                        channel: GroupChannel {
                            hash: [0],
                            secret: rec.secret,
                        },
                        name: rec.name,
                    };
                    t.set_channel(i, &d)
                })
                .await?;
            if t.num_channels() == 0 {
                t.add_channel_psk(b"Public", &PUBLIC_PSK);
                added_public = true;
            }
        }
        // The find allow list. A missing or unreadable file is an empty list: remote finding is
        // then off (it fails closed).
        self.h().find = Find::new();
        let mut acl = [0u8; FIND_FILE_MAX + 1];
        if let Ok(n @ 1..) = store.load_find_acl(&mut acl).await {
            self.h().find.load_file(&acl[..n]);
        }
        // The crypto policy table. A damaged or unreadable file loads as an empty table (every
        // peer legacy) and is reported once the role is up.
        #[cfg(feature = "crypto-v2")]
        let crypto_damaged = {
            use crypto_pol::{CRYPTO_POL_FILE_MAX, CryptoPolTable};
            self.h().crypto = CryptoPolTable::new();
            self.h().crypto_retry = None;
            self.h().dirty_crypto = None;
            self.h().v2_pending = None;
            let mut buf = [0u8; CRYPTO_POL_FILE_MAX + 1];
            let damaged = match store.load_crypto_pol(&mut buf).await {
                Ok(0) => false,
                Ok(n) => !self.h().crypto.load_file(&buf[..n]),
                Err(_) => true,
            };
            self.h().crypto_damaged = damaged;
            damaged
        };
        if added_public {
            // First boot: persist the default channel now, as ZephCore does.
            let t = self.zc.inner_mut().tables();
            let channels = t.channels();
            let n = channels.len();
            store
                .save_channels(|i| {
                    let i = usize::from(i);
                    (i < n).then(|| ChannelRecord {
                        name: channels[i].name,
                        secret: channels[i].channel.secret,
                    })
                })
                .await
                .ok();
        }

        let prefs = &self.zc.inner().handler().prefs;
        apply_radio(prefs, sys);
        sys.radio.set_rx_boosted_gain(prefs.rx_boost != 0);
        // Duty-cycled RX honours `rx_dc` here (A1); the CAD read-back is not saved at boot.
        boot_radio_policy(
            &mut self.zc.inner_mut().handler_mut().prefs,
            RoleKind::Companion,
            &mut *sys.radio,
        );
        self.publish_tx_gate(sys);
        self.dmg_boot(sys);

        let mut caps = cfg.cli_caps;
        caps.role = CliRole::Companion;
        let now = sys.env.ms.millis();
        self.cfg = Slot::Full(*cfg);
        self.caps = Slot::Full(caps);
        self.mesh.start(id, now);
        self.iter = ContactIter::NONE;
        self.sign.clear();
        self.key_export = ENABLE_PRIVATE_KEY_EXPORT;
        self.key_import = ENABLE_PRIVATE_KEY_IMPORT;
        self.staged_identity = None;
        self.wake = Some(now);
        self.housekeeping_at = now.wrapping_add(HOUSEKEEPING_INTERVAL_MS);
        self.halt_pending = false;
        self.power = PowerPolicy::new();
        self.retry_at = None;
        // Forward-only, as ZephCore's companion; wall times before the build time count as a dead clock.
        self.h().timesync = MeshTimeSync::new(true).with_build_epoch(cfg.build_epoch);
        self.h().known_contacts = self.zc.inner_mut().tables().num_contacts();
        // A key found twice (a save cut by a power loss) is written once by a save soon after
        // boot, so the copies do not stay on flash.
        if dup_dropped {
            self.h().mark_contacts_dirty(now, true);
        }
        // The v-contact key follows the identity. It is stamped now only if the clock is already
        // valid (a battery-backed RTC); otherwise it waits for the first time source.
        self.vc = VContact::new();
        self.vc.pubkey = VContact::derive_key(self.mesh.self_id());
        self.shutdown_at = None;
        let rtc_now = sys.env.rtc.now();
        if self.clock_valid(rtc_now) {
            self.vc.lastmod = rtc_now;
        }
        // The restart notice, held until the clock is valid if need be.
        let notice = vcontact::boot_notice(sys.board.reset_reason(), sys.board.shutdown_reason());
        if !notice.is_empty() {
            self.vc_notify(&notice, sys);
        }
        #[cfg(feature = "crypto-v2")]
        if crypto_damaged {
            sys.console.write(CRYPTO_POL_DAMAGED.as_bytes());
            self.vc_notify(CRYPTO_POL_DAMAGED.trim_end(), sys);
        }
        Ok(BootReport {
            identity: source,
            prefs: prefs_load,
        })
    }
}

impl<R: Radio, const C: usize, const CH: usize> RoleInfo for CompanionRole<R, C, CH> {
    const KIND: RoleKind = RoleKind::Companion;
    fn identity(&self) -> &Identity {
        self.mesh.self_id().identity()
    }
    fn prefs(&self) -> &NodePrefs {
        &self.zc.inner().handler().prefs
    }
}

impl<R: Radio, const C: usize, const CH: usize> Role for CompanionRole<R, C, CH> {
    const HAS_FIND: bool = true;

    fn on_event(&mut self, ev: MeshEvent, sys: &mut Sys<'_>) -> Effects {
        let mut fx = Effects::NONE;

        while let Some(e) = sys.link.take_event() {
            // Every disconnect ends the session, even when a new client already replaced the
            // old one: nothing of the old session (queued frames, dump, sync, sign) carries over.
            if e == crate::link::LinkEvent::Disconnected {
                self.session_cleanup();
            }
        }
        self.note_step_time(sys);
        self.gps_step(sys, &mut fx);
        // After the step time is noted: an advert is stamped with it, and one stamped with a
        // stale time can be a duplicate of the last.
        // The on-screen UI's advert actions (the advert page and the five-tap shortcut).
        if ev.contains(crate::ui::EV_ADVERT_FLOOD) {
            self.send_self_advert(true, sys);
        } else if ev.contains(crate::ui::EV_ADVERT_ZERO_HOP) {
            self.send_self_advert(false, sys);
        }
        self.ui_requests(ev, sys, &mut fx);
        #[cfg(any(test, feature = "ui-tap"))]
        {
            if core::mem::take(&mut self.h().ov_save) {
                fx.save |= SaveMask::PREFS;
            }
            // A settings change from the screen: its saves and its restart, as the CLI's.
            fx.save |= core::mem::replace(&mut self.h().ui_save, SaveMask::NONE);
            if core::mem::take(&mut self.h().ui_reboot) {
                fx.reboot = fx.reboot.or(Some(crate::effects::RebootKind::Normal));
            }
            // `poweroff` and `erase` from the screen, as the CLI asks for them.
            fx.power_off |= core::mem::take(&mut self.h().ui_power_off);
            if core::mem::take(&mut self.h().ui_factory_reset) {
                fx.factory_reset = true;
                fx.reboot = fx.reboot.or(Some(crate::effects::RebootKind::Normal));
            }
        }
        // Any press on the device ends the find-me alert (and holds off remote restarts).
        if ev.contains(crate::ui::EV_FIND_STOP) {
            let now = sys.env.ms.millis();
            self.h().find.stop_by_owner(now);
        }
        let link_up = sys.link.is_connected();
        let battery = sys.board.battery_mv().unwrap_or(0);
        let temp = sys.board.mcu_temperature_c();
        {
            let h = self.h();
            h.link_up = link_up;
            h.battery_mv = battery;
            h.temperature_c = temp;
            // Environment records only: the GPS record is the handler's own (`gps_step`).
            let mut env = crate::board::TelemetryLpp::new();
            sys.board.query_sensors(TELEM_PERM_ENVIRONMENT, &mut env);
            h.env_lpp.clear();
            // Same capacity as the encoder, so the copy always fits.
            let _ = h.env_lpp.extend_from_slice(env.as_bytes());
        }
        // The held v-contact confirm, before this step's commands (a command may arm a new one).
        if let Some(t) = self.vc.confirm_due()
            && is_due(sys.env.ms.millis(), t)
        {
            self.vc_flush_confirm();
        }
        self.flush(&mut *sys.link);

        // A share or export whose advert the driver has read (or whose wait ran out).
        if self.h().blob_io.ready(sys.env.ms.millis()) {
            self.finish_blob_op(sys);
            self.flush(&mut *sys.link);
        }

        // Commands; none is read while an earlier reply still waits for the link or a share
        // or export still waits for its advert (replies stay in command order).
        while self.h().out.is_empty() && self.h().blob_io.op() == BlobOp::None {
            let Some((mut f, trust)) = sys.link.try_recv_with_trust() else {
                break;
            };
            self.rx_untrusted = trust == LinkTrust::Untrusted;
            let dumping = self.iter.active;
            if !f.is_empty() && !self.handle_frame(&f, sys, &mut fx) {
                self.h().err(meshcore::companion::ERR_CODE_UNSUPPORTED_CMD);
            }
            if self.iter.active && !dumping {
                // This command started the contact dump: it streams to this client.
                self.iter.client = sys.link.reply_target();
            }
            self.rx_untrusted = false;
            f.zeroize();
            self.flush(&mut *sys.link);
        }

        self.run_console(sys, &mut fx);
        self.continue_iteration(&mut *sys.link);
        self.poll_mesh(sys);
        if self.run_remote_cli(sys, &mut fx) {
            self.poll_mesh(sys);
        }
        self.dmg_poll(sys);
        let now = sys.env.ms.millis();
        self.time_sync_tick(sys);
        self.cad_step(sys, &mut fx);
        self.power_step(now, sys, &mut fx);
        self.timers(now, link_up, &mut fx);
        self.flush(&mut *sys.link);
        // Frames still waiting (or a dump in progress) with a client connected: come back once
        // the link has had time to drain. The link has no TX-idle event.
        let stalled = sys.link.is_connected() && (!self.h().out.is_empty() || self.iter.active);
        self.retry_at = stalled.then(|| now.wrapping_add(LINK_RETRY_MS));

        // A factory reset erases the volume after this step's saves: what the file would get
        // is not written (and nothing may bring the file back before the halt).
        if fx.factory_reset {
            self.h().blobs.discard();
        }
        if self.h().blobs.has_queued() {
            fx.save |= SaveMask::BLOBS;
        }

        // From the halt request until the halt, every step flushes what became dirty.
        if fx.reboot.is_some() || fx.power_off || fx.low_battery {
            self.halt_pending = true;
        }
        if self.halt_pending {
            fx.save |= self.take_dirty();
            // Power-off, reboot or a flat battery end the alert.
            self.h().find.stop();
        } else {
            // A stale end time must not come back when the ms clock wraps.
            self.h().find.expire(sys.env.ms.millis());
        }
        fx
    }

    fn find_until_ms(&self) -> u32 {
        self.zc.inner().handler().find.until_ms()
    }

    #[cfg(any(test, feature = "ui-tap"))]
    fn ui_role(&mut self) -> Option<&mut dyn crate::ui_tap::UiRole> {
        Some(self)
    }

    fn ui_snapshot(&mut self, out: &mut crate::ui::UiSnap, rtc_now: u32) {
        use crate::ui::{RECENT_N, RECENT_NAME, Recent};
        self.zc.inner().handler().ui_fill(out, rtc_now);
        let r = self.mesh.radio();
        let st = r.stats();
        out.has_radio_stats = true;
        out.rx = st.recv;
        out.tx = st.sent;
        out.rx_err = st.recv_errors;
        out.noise_floor = r.noise_floor();
        // The RECENT_N most recently heard adverts, newest first (ZephCore `getRecentlyHeard`:
        // the advert path table, by the time we heard them; an insertion into a fixed array).
        let mut best: [(u32, usize); RECENT_N] = [(0, usize::MAX); RECENT_N];
        let paths = self.zc.inner().handler().advert_paths();
        for (i, a) in paths.iter().enumerate() {
            if a.recv_timestamp == 0 {
                continue;
            }
            let Some(slot) = best
                .iter()
                .position(|&(t, idx)| idx == usize::MAX || a.recv_timestamp > t)
            else {
                continue;
            };
            best.copy_within(slot..RECENT_N - 1, slot + 1);
            best[slot] = (a.recv_timestamp, i);
        }
        out.recent_count = 0;
        for &(t, idx) in &best {
            let Some(a) = paths.get(idx) else {
                break;
            };
            // ZephCore skips an empty name; the age is clamped to 0 if the clock went back.
            if a.name[0] == 0 {
                continue;
            }
            let mut r = Recent::default();
            crate::ui::display_name(&a.name, &mut r.name[..RECENT_NAME - 1]);
            r.age_s = rtc_now.saturating_sub(t);
            out.recent[usize::from(out.recent_count)] = r;
            out.recent_count += 1;
        }
    }

    fn next_deadline(&self, now_ms: u32) -> Option<u32> {
        let mut best: Option<u32> = None;
        let mut note = |t: u32| {
            let d = t.wrapping_sub(now_ms) as i32;
            if best.is_none_or(|b| d < b.wrapping_sub(now_ms) as i32) {
                best = Some(t);
            }
        };
        if let Some(w) = self.wake {
            note(w);
        }
        if let Some(ms) = self.mesh.ms_until_maintenance(&self.zc, now_ms) {
            note(now_ms.wrapping_add(ms));
        }
        let h = self.zc.inner().handler();
        if let Some(t) = h.dirty_contacts {
            note(t);
        }
        if let Some(t) = h.ack_wait_deadline(now_ms) {
            note(t);
        }
        if let Some(t) = h.dirty_channels {
            note(t);
        }
        if let Some(t) = h.dirty_prefs {
            note(t);
        }
        if let Some(t) = h.dirty_find {
            note(t);
        }
        #[cfg(feature = "crypto-v2")]
        if let Some(t) = h.dirty_crypto {
            note(t);
        }
        #[cfg(feature = "crypto-v2")]
        if h.crypto_retry.is_some() {
            note(now_ms);
        }
        if !h.cli_queue.is_empty() {
            note(now_ms);
        }
        if let Some(t) = self.retry_at {
            note(t);
        }
        if h.contacts_retry.is_some()
            || h.channels_retry.is_some()
            || h.prefs_retry.is_some()
            || h.find_retry.is_some()
            || h.full_notify
            || h.blobs.failed()
        {
            note(now_ms);
        }
        if let Some(t) = h.blob_io.deadline(now_ms) {
            note(t);
        }
        if let Some(t) = h.blobs.deadline() {
            note(t);
        }
        if let Some(t) = self.time_sync_deadline(now_ms) {
            note(t);
        }
        if h.link_up && !h.offline.is_empty() {
            note(self.housekeeping_at);
        }
        if let Some(ms) = self.power.ms_until_next_check(now_ms) {
            note(now_ms.wrapping_add(ms));
        }
        if let Some(t) = self.vc.confirm_due() {
            note(t);
        }
        if let Some(t) = self.shutdown_at {
            note(t);
        }
        // Wake when the alert ends, so it is cleared and the change published, and when the
        // hold after an owner stop ends, so it is forgotten.
        match h.find.until_ms() {
            0 => {}
            t => note(t),
        }
        if let Some(t) = h.find.owner_hold_until() {
            note(t);
        }
        if let Some(t) = self.dmg_deadline(now_ms) {
            note(t);
        }
        best
    }
}

/// Backoff before a failed save is retried: long when the volume is full.
fn retry_delay(e: StoreError) -> u32 {
    if e == StoreError::NoSpace {
        CONTACTS_RETRY_FULL_MS
    } else {
        CONTACTS_RETRY_MS
    }
}

impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// Re-measures how many contacts can still be saved. When the volume cannot be measured,
    /// no contact is added beyond the ones held now (a stale larger limit could accept
    /// contacts the volume can no longer hold) until the next successful measurement.
    async fn refresh_contacts_room<S: Storage>(&mut self, storage: &mut S) {
        let r = storage.free_blocks(crate::datastore::paths::CONTACTS).await;
        let block = storage.block_size(crate::datastore::paths::CONTACTS);
        let held = CompanionStore::new(&mut *storage, self.cfg.get().build)
            .contacts_chunk_count()
            .await;
        // `ADV_TYPE_NONE`: a transient contact, never saved. It takes a table slot but no room
        // on flash, so the table may hold that many more than the saved limit.
        let transient = self
            .zc
            .inner_mut()
            .tables()
            .contacts()
            .iter()
            .filter(|c| c.adv_type == 0)
            .count();
        let h = self.h();
        h.contacts_max = match (r, held) {
            (Ok(f), Ok(held)) => {
                f.map(|f| max_saveable_contacts(f.free, block, held).saturating_add(transient))
            }
            _ => Some(h.known_contacts),
        };
    }

    /// After a `contacts3` save: on a failure re-arm the lazy write (with a backoff) and, once
    /// per failure episode, tell the app when the volume is full.
    fn after_contacts_save(&mut self, r: Result<(), StoreError>) {
        let h = self.h();
        match r {
            Ok(()) => {
                h.contacts_retry = None;
                h.full_notified = false;
            }
            Err(e) => {
                let full = e == StoreError::NoSpace;
                h.contacts_retry = Some(retry_delay(e));
                if full && !h.full_notified {
                    h.full_notified = true;
                    h.full_notify = true;
                }
            }
        }
    }
}

impl<R: Radio, const C: usize, const CH: usize, S: Storage> Persist<S> for CompanionRole<R, C, CH> {
    async fn save(&mut self, mask: SaveMask, storage: &mut S) -> Result<(), SaveFailed> {
        let mut store = CompanionStore::new(&mut *storage, self.cfg.get().build)
            .with_radio_unset(self.tx.is_unset());
        let mut failed = SaveMask::NONE;
        let mut first: Option<StoreError> = None;
        let mut note = |bit: SaveMask, r: Result<(), StoreError>| {
            if let Err(e) = r {
                failed |= bit;
                first.get_or_insert(e);
            }
        };

        if mask.contains(SaveMask::PREFS) {
            let r = store.save_prefs(&self.zc.inner().handler().prefs).await;
            let r = r.map(|_| ());
            self.h().prefs_retry = match r {
                Ok(()) => None,
                Err(e) => Some(retry_delay(e)),
            };
            let saved = r.is_ok();
            note(SaveMask::PREFS, r);
            // The preset is on flash: the volume no longer reads as never configured.
            if saved && self.tx.marker_stale() && store.clear_radio_unset().await.is_ok() {
                self.tx.marker_removed();
            }
        }
        if mask.contains(SaveMask::CONTACTS) {
            let t = self.zc.inner_mut().tables();
            let contacts = t.contacts();
            let r = store
                .save_contacts(|i| {
                    let c = contacts.get(usize::try_from(i).ok()?)?;
                    Some(ContactRecord::from_bytes(&c.to_record()))
                })
                .await;
            let outcome = r.map(|_| ());
            self.after_contacts_save(outcome);
            note(SaveMask::CONTACTS, outcome);
        }
        if mask.contains(SaveMask::CHANNELS) {
            let t = self.zc.inner_mut().tables();
            let channels = t.channels();
            let r = store
                .save_channels(|i| {
                    let c = channels.get(usize::from(i))?;
                    Some(ChannelRecord {
                        name: c.name,
                        secret: c.channel.secret,
                    })
                })
                .await;
            let r = r.map(|_| ());
            self.h().channels_retry = match r {
                Ok(()) => None,
                Err(e) => Some(retry_delay(e)),
            };
            note(SaveMask::CHANNELS, r);
        }
        if mask.contains(SaveMask::BLOBS) {
            let slots = self.cfg.get().adv_blob_slots;
            let r = self
                .zc
                .inner_mut()
                .handler_mut()
                .blobs
                .save(store.storage(), slots)
                .await;
            note(SaveMask::BLOBS, r);
        }
        if mask.contains(SaveMask::IDENTITY)
            && let Some(id) = &self.staged_identity
        {
            let r = store.save_identity(id).await;
            if r.is_ok() {
                self.staged_identity = None;
            }
            note(SaveMask::IDENTITY, r);
        }
        if mask.contains(SaveMask::FIND) {
            let mut buf = [0u8; FIND_FILE_MAX];
            let n = self.zc.inner().handler().find.encode_file(&mut buf);
            let r = store.save_find_acl(&buf[..n]).await;
            // A failed write is retried until it lands: a deny must survive a reboot.
            self.h().find_retry = r.err().map(retry_delay);
            note(SaveMask::FIND, r);
        }
        #[cfg(feature = "crypto-v2")]
        if mask.contains(SaveMask::CRYPTO) && !self.zc.inner().handler().crypto_damaged {
            let mut buf = [0u8; crypto_pol::CRYPTO_POL_FILE_MAX];
            let n = self.zc.inner().handler().crypto.encode_file(&mut buf);
            let r = store.save_crypto_pol(&buf[..n]).await;
            // A failed write is retried until it lands: a v2only or a pin must survive a reboot.
            self.h().crypto_retry = r.err().map(retry_delay);
            note(SaveMask::CRYPTO, r);
        }
        // Every file shares the volume: re-measure the room after any write.
        if !mask.is_empty() {
            self.refresh_contacts_room(storage).await;
        }
        match first {
            None => Ok(()),
            Some(error) => Err(SaveFailed { failed, error }),
        }
    }

    /// What a halt flushes (`flushPendingWrites`): the lazy writes and the saved adverts. A
    /// failed write of the adverts is tried once here even inside its backoff: it is the last
    /// chance.
    async fn flush_pending(&mut self, storage: &mut S) -> Result<(), SaveFailed> {
        let mut mask = self.take_dirty();
        if self.h().blobs.request_flush(true) {
            mask |= SaveMask::BLOBS;
        }
        if mask.is_empty() {
            return Ok(());
        }
        self.save(mask, storage).await
    }

    async fn prime_storage(&mut self, storage: &mut S) {
        self.refresh_contacts_room(storage).await;
    }

    /// Reads the stored advert the pending share/export needs and hands it to the handler; the
    /// command completes on the next step. A missing file is "no advert", not an error.
    async fn load_blob(&mut self, key: BlobKey, storage: &mut S) -> Result<(), StoreError> {
        // The records not yet in the file are newer than it: a reader must see them.
        let found = blobs::get(storage, &key, self.h().blobs.dirty()).await;
        let io = &mut self.h().blob_io;
        match &found {
            Ok(rec) => io.finish_read(&key, rec.as_ref()),
            // The command still has to be answered: as for an absent advert.
            Err(_) => io.finish_read(&key, None),
        }
        found.map(|_| ())
    }
}
