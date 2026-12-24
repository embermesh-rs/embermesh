//! The uplink add-on: what a role embeds to publish what it hears. Roles reach it through
//! [`UplinkHook`]; [`NoUplink`] is the build without an uplink and costs nothing.
//!
//! [`UplinkAddon`] is the engine: it keeps the settings (ZephCore's credential file for WiFi
//! and the main broker, the extra brokers file, the CA), stashes each received frame and
//! publishes it as meshcoretomqtt JSON to every broker, publishes the status every
//! [`STATUS_PERIOD_MS`], and greets each broker that comes up with the status and the node's
//! self-advert, sent to that broker only. It signs the login tokens the network side asks for,
//! with the node's identity key, and only from a trusted clock inside the plausible window
//! (see [`token_time_ok`]) and with an IATA code set. A token names the audience (or host) of
//! the configuration last handed to the network side, which is the broker actually dialled.
//!
//! The main broker (slot 0) is ZephCore's `/repeater/obs_creds`, read and written as ZephCore
//! does; its extra settings (WebSocket, login mode, token audience, WebSocket path) and the
//! other slots live in [`BROKERS_PATH`], which ZephCore ignores. That file is written only
//! once one of those settings is changed.

use core::fmt::{self, Write as _};

use heapless::{String as HString, Vec};
use meshcore::consts::{MAX_HASH_SIZE, MAX_TRANS_UNIT, PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_TRACE};
use meshcore::crypto::sha256_into;
use meshcore::identity::LocalIdentity;
use meshcore::packet::Packet;
use zeroize::{Zeroize, Zeroizing};

use super::broker_cli::{self, Applied, BROKER_HELP, BrokerTable, LOCAL_ONLY, Sender};
use super::node_cli::{self, NODE_HELP, NodeApplied};
use super::token::write_token;
use super::{
    Auth, BROKER_REC_LEN, BROKERS_HEADER_LEN, BROKERS_PATH, BrokerCfg, BrokersHeader, CA_MAX,
    CA_PATH, CREDS_LEN, CREDS_PATH, HeapStats, MAX_BROKERS, ObserverCreds, PUB_PAYLOAD_MAX,
    Reconnect, SlotState, SntpSample, TARGETS_ALL, TOKEN_MAX, TOKEN_TTL_S, TOPIC_MAX, TopicKind,
    UplinkCommon, UplinkPort, broker0_from_creds, brokers_header, brokers_header_kind,
    decode_broker_record, encode_broker_record, token_time_ok,
};
use crate::cli::util::{atoi, utf8_prefix, write_hex};
use crate::effects::ModemConfig;
use crate::prefs::cstr_bytes;
use crate::roles::observer::advert::{SELF_ADVERT_MAX, build_self_advert, self_advert_wanted};
use crate::roles::observer::json::{
    PacketJson, StatusJson, Truncated, write_packet_json, write_status_json,
};
use crate::storage::{SliceSource, Storage, StoreError, WriteSource};

/// Longest CLI reply the hook writes.
pub const CLI_REPLY_MAX: usize = 256;

/// The status message is published this often while a broker session is up (ZephCore's 300 s
/// `status_timer`).
pub const STATUS_PERIOD_MS: u32 = 300_000;

/// A connect-time status or self-advert that could not be queued is retried this often.
pub const RETRY_MS: u32 = 1_000;

/// Broker slots a board runs until the platform says otherwise: what fits without PSRAM (two
/// TLS sessions next to the WiFi driver in the internal heap).
pub const DEFAULT_BROKER_CAP: usize = 2;

/// Bytes of the node name kept in the MQTT client id, which ends `-` and 8 key hex digits.
const CLIENT_NAME_MAX: usize = 32 - 9;

/// What a CLI line did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliOutcome {
    /// Not an uplink command; the role handles the line.
    NotMine,
    /// Handled; the reply is written. `save` asks for [`SaveMask::UPLINK`].
    ///
    /// [`SaveMask::UPLINK`]: crate::effects::SaveMask::UPLINK
    Done {
        /// The settings changed and must be written.
        save: bool,
    },
}

/// What the role knows that goes into the status message.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StatusFacts<'a> {
    /// The board name.
    pub model: &'a str,
    /// The firmware version.
    pub firmware_version: &'a str,
    /// The radio settings in use.
    pub radio: ModemConfig,
    /// The role forwards packets.
    pub repeat: bool,
    /// Battery voltage, mV (0 when the role has none).
    pub battery_mv: u16,
    /// Seconds since the role started.
    pub uptime_secs: u32,
    /// The mesh error flags (0 when the role has none).
    pub debug_flags: u32,
    /// Packets waiting to be sent (0 when the role has none).
    pub queue_len: u32,
    /// Radio noise floor, dBm.
    pub noise_floor: i16,
    /// Seconds spent transmitting (0 when the role has none).
    pub tx_air_secs: u32,
    /// Seconds spent receiving (0 when the role has none).
    pub rx_air_secs: u32,
    /// Radio receive errors.
    pub recv_errors: u32,
    /// Frames the radio received with a good CRC.
    pub packets_recv: u32,
    /// Frames the radio sent.
    pub packets_sent: u32,
    /// The wall clock (UNIX seconds), trusted or not: the status timestamp.
    pub epoch: u32,
}

/// The seam between a role and its uplink. Every method is cheap and never blocks on the
/// network.
#[allow(async_fn_in_trait)] // Single-core executors; no `Send` bound wanted (see `Storage`).
pub trait UplinkHook {
    /// False only for [`NoUplink`]: a role skips its uplink glue (the clock it hands over,
    /// the status facts it gathers, the console commands it offers) at compile time, so a
    /// build without an uplink carries none of it.
    const PRESENT: bool = true;

    /// Reads the uplink settings from `st`; `pubkey` and `name` (the node name, as stored)
    /// build the topics, the client id and the JSON. `build_epoch` (the firmware's build time,
    /// UNIX seconds) bounds the times a token may carry. Missing files give the defaults.
    ///
    /// # Errors
    ///
    /// The first device error reading a settings file. The hook is usable either way: the
    /// settings that could not be read keep their defaults and are never written over the file.
    async fn load<S: Storage>(
        &mut self,
        st: &mut S,
        pubkey: &[u8; 32],
        name: &[u8],
        build_epoch: u32,
    ) -> Result<(), StoreError>;
    /// Called once at the end of boot: hands the settings to the network side and starts the
    /// status timer.
    fn start(&mut self, now_ms: u32);
    /// Writes the uplink settings (when the role saves [`SaveMask::UPLINK`]).
    ///
    /// # Errors
    ///
    /// The first error writing a settings file ([`StoreError::Io`] for a file that could not be
    /// read at boot, which is kept rather than overwritten with defaults).
    ///
    /// [`SaveMask::UPLINK`]: crate::effects::SaveMask::UPLINK
    async fn save<S: Storage>(&mut self, st: &mut S) -> Result<(), StoreError>;
    /// The node name changed: the JSON uses it from now on, the client id at the next connect.
    fn set_name(&mut self, name: &[u8]);
    /// Offers a CLI line (raw bytes, as typed or received) from `from` to the hook. A remote
    /// admin cannot change where a login token goes or how it travels (see [`broker_cli`]).
    fn cli(&mut self, line: &[u8], from: Sender, reply: &mut HString<CLI_REPLY_MAX>) -> CliOutcome;
    /// Whether a CA paste (`set mqtt.ca begin`) takes the local console's lines. The default
    /// has none.
    fn ca_pasting(&self) -> bool {
        false
    }
    /// One local console line of a CA paste; the empty line ends it and writes the reply, and
    /// the line [`CA_PASTE_ABORT`] aborts it. The default takes nothing.
    fn ca_paste_line(&mut self, _line: &[u8], _reply: &mut HString<CLI_REPLY_MAX>) -> CliOutcome {
        CliOutcome::NotMine
    }
    /// Aborts a CA paste (ESC or Ctrl-C on the local console) and writes the reply. The
    /// default has no paste to abort.
    fn ca_paste_abort(&mut self, _reply: &mut HString<CLI_REPLY_MAX>) -> CliOutcome {
        CliOutcome::NotMine
    }
    /// A received frame as the radio delivered it.
    fn on_rx_raw(&mut self, snr: f32, rssi: f32, raw: &[u8]);
    /// A received frame, decoded, with its score and the wall clock.
    fn on_rx(&mut self, pkt: &Packet, score: f32, epoch: u32);
    /// Periodic work: the news from the network, tokens, status messages and self-adverts.
    /// `trusted_epoch` is the time now when it comes from a trusted source (the role caps it
    /// at its last trusted reading plus the time since), `None` otherwise. Returns a new time
    /// reading, if there was one, and the next time (ms) it wants to run.
    fn service(
        &mut self,
        now_ms: u32,
        trusted_epoch: Option<u32>,
        id: &LocalIdentity,
        f: &StatusFacts<'_>,
    ) -> (Option<SntpSample>, Option<u32>);
    /// Whether the time server should be asked again soon: the role has a reading that nothing
    /// confirms yet. The default does nothing.
    fn ask_time_again(&mut self, _again: bool) {}
    /// Whether the uplink is turned on.
    fn enabled(&self) -> bool;
    /// Line `i` of the help for the uplink commands (`help brokers`), `None` past the last.
    /// The default has none.
    fn help_line(&self, _i: usize) -> Option<&'static str> {
        None
    }
    /// Keeps the wall clock (UNIX seconds) of the frames received until the next call. A
    /// forwarding role calls it before each mesh poll, because its receive log has no clock,
    /// and passes [`rx_clock`](Self::rx_clock) to [`on_rx`](Self::on_rx). The default keeps
    /// nothing.
    fn set_rx_clock(&mut self, _epoch: u32) {}
    /// What [`set_rx_clock`](Self::set_rx_clock) last kept (0 for the default).
    fn rx_clock(&self) -> u32 {
        0
    }
    /// When the hook next wants [`service`](Self::service): what the last call returned
    /// (`None` for the default).
    fn next_service_at(&self) -> Option<u32> {
        None
    }
}

/// No uplink: every method does nothing. The builds without WiFi use it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoUplink;

impl UplinkHook for NoUplink {
    const PRESENT: bool = false;

    // `load` and `save` return a ready future that holds none of the arguments, so a role's
    // own boot and save futures stay the size they are without an uplink.
    fn load<S: Storage>(
        &mut self,
        _st: &mut S,
        _pubkey: &[u8; 32],
        _name: &[u8],
        _build_epoch: u32,
    ) -> impl core::future::Future<Output = Result<(), StoreError>> {
        core::future::ready(Ok(()))
    }

    fn start(&mut self, _now_ms: u32) {}

    fn save<S: Storage>(
        &mut self,
        _st: &mut S,
    ) -> impl core::future::Future<Output = Result<(), StoreError>> {
        core::future::ready(Ok(()))
    }

    fn set_name(&mut self, _name: &[u8]) {}

    fn cli(
        &mut self,
        _line: &[u8],
        _from: Sender,
        _reply: &mut HString<CLI_REPLY_MAX>,
    ) -> CliOutcome {
        CliOutcome::NotMine
    }

    fn on_rx_raw(&mut self, _snr: f32, _rssi: f32, _raw: &[u8]) {}

    fn on_rx(&mut self, _pkt: &Packet, _score: f32, _epoch: u32) {}

    fn service(
        &mut self,
        _now_ms: u32,
        _trusted_epoch: Option<u32>,
        _id: &LocalIdentity,
        _f: &StatusFacts<'_>,
    ) -> (Option<SntpSample>, Option<u32>) {
        (None, None)
    }

    fn enabled(&self) -> bool {
        false
    }
}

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

/// How the role uses the uplink. [`Profile::Node`] is 0, so a forwarding role's blank add-on
/// is all zero.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// A forwarding node (repeater, room server): on when bit 0 of the credential file's
    /// `reserved` byte is set (ZephCore's `uplink.enable`), and received packets are published
    /// only to the brokers that are up (ZephCore publishes only while connected).
    Node = 0,
    /// The observer: always on, and received packets are queued even while no broker is up
    /// (they go out after the next connect).
    Observer = 1,
}

/// What the raw receive hook saw of the frame being dispatched.
#[derive(Debug)]
struct RxStash {
    rssi: f32,
    raw: [u8; MAX_TRANS_UNIT],
    len: usize,
}

/// The extra settings of the main broker when there is no file: on, password login (an
/// empty user name logs in without one, as ZephCore does).
const BROKER0_DEFAULT: BrokerCfg = {
    let mut b = BrokerCfg::BLANK;
    b.enabled = true;
    b.auth = Auth::Password;
    b
};

/// Longest token audience: a host name (the credential file's or a slot's, 127 bytes).
const AUD_MAX: usize = 128;

/// The uplink engine. See the module docs.
pub struct UplinkAddon<U: UplinkPort> {
    port: U,
    profile: Profile,
    /// 0 until set: [`DEFAULT_BROKER_CAP`].
    cap: usize,
    /// The firmware's build time (UNIX seconds), from [`UplinkHook::load`].
    build_epoch: u32,
    creds: ObserverCreds,
    /// Entry 0 holds the main broker's extra settings; its host, port and login come from
    /// `creds`. All blank until [`UplinkHook::load`] sets the defaults.
    brokers: [BrokerCfg; MAX_BROKERS],
    /// Each slot's token audience (its audience, or its host when none is set) as last handed
    /// to the network side, NUL padded: a token names the broker that is dialled, not one the
    /// console has set since.
    applied_aud: [[u8; AUD_MAX]; MAX_BROKERS],
    ca: Vec<u8, CA_MAX>,
    /// The public key, upper-case hex (`Utils::toHex`).
    pub_hex: [u8; 64],
    /// The node name as stored (NUL padded).
    name: [u8; 32],
    rx: RxStash,
    /// The JSON of the message being published.
    stage: [u8; PUB_PAYLOAD_MAX],
    /// Messages the uplink queue refused, or that did not fit [`PUB_PAYLOAD_MAX`].
    dropped: u32,
    /// The CA changed since it was last written.
    ca_dirty: bool,
    /// The credential file changed since it was last written.
    creds_dirty: bool,
    /// A byte of the extra brokers changed since they were last written.
    brokers_dirty: bool,
    /// A CA paste takes the local console's lines ([`Profile::Node`]; the observer has its own).
    pasting: bool,
    /// The paste did not fit [`CA_MAX`].
    paste_overflow: bool,
    /// The credential file could not be read at boot (a device error, not a missing file): the
    /// defaults in RAM must not be written over it.
    creds_unreadable: bool,
    /// The same for the extra brokers file.
    brokers_unreadable: bool,
    status_at: u32,
    /// Slots whose token request waits for the next [`UplinkHook::service`] call.
    pending_tokens: u8,
    /// Slots that came up and still need their status or self-advert.
    pending_status: u8,
    pending_advert: u8,
    retry_at: u32,
    /// A setting changed that applies at the next boot ([`Profile::Node`]).
    reboot_required: bool,
    /// See [`UplinkHook::set_rx_clock`].
    rx_clock: u32,
    /// See [`UplinkHook::next_service_at`].
    next_at: Option<u32>,
}

impl<U: UplinkPort> fmt::Debug for UplinkAddon<U> {
    /// Settings are not shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UplinkAddon")
            .field("profile", &self.profile)
            .field("cap", &self.cap)
            .field("pub_key", &core::str::from_utf8(&self.pub_hex))
            .field("dropped", &self.dropped)
            .field("status_at", &self.status_at)
            .finish_non_exhaustive()
    }
}

/// Reads up to `buf.len()` bytes of `path` from `offset`; the count read.
async fn read_at<S: Storage>(
    st: &mut S,
    path: &str,
    offset: u32,
    buf: &mut [u8],
) -> Result<usize, StoreError> {
    let mut got = 0;
    while got < buf.len() {
        // `got` is at most a few KiB, so it fits.
        match st.read(path, offset + got as u32, &mut buf[got..]).await? {
            0 => break,
            n => got += n.min(buf.len() - got),
        }
    }
    Ok(got)
}

/// Writes the broker file one record at a time; the record buffer is wiped when dropped.
struct BrokerFile<'a> {
    brokers: &'a [BrokerCfg],
    /// The next piece: 0 the header, `i + 1` record `i`.
    next: usize,
    buf: Zeroizing<[u8; BROKER_REC_LEN]>,
    pos: usize,
    len: usize,
}

impl WriteSource for BrokerFile<'_> {
    fn next_chunk(&mut self, out: &mut [u8]) -> usize {
        if self.pos == self.len {
            if self.next == 0 {
                self.buf[..BROKERS_HEADER_LEN].copy_from_slice(&brokers_header(self.brokers.len()));
                self.len = BROKERS_HEADER_LEN;
            } else if let Some(b) = self.brokers.get(self.next - 1) {
                encode_broker_record(b, &mut self.buf);
                self.len = BROKER_REC_LEN;
            } else {
                return 0;
            }
            self.next += 1;
            self.pos = 0;
        }
        let n = (self.len - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        n
    }
}

/// ZephCore's `Packet::calculatePacketHash`: SHA-256 of the type and payload, first 8 bytes.
/// For a TRACE packet ZephCore hashes the path length as one byte (its `path_len` is the wire
/// byte), where upstream (and [`Packet::packet_hash`]) hashes it as a 16-bit value; the
/// published hash is ZephCore's.
pub fn zc_packet_hash(pkt: &Packet) -> [u8; MAX_HASH_SIZE] {
    let t = pkt.payload_type();
    if t != PAYLOAD_TYPE_TRACE {
        return pkt.packet_hash();
    }
    let n = usize::from(pkt.payload_len).min(pkt.payload.len());
    let mut out = [0u8; MAX_HASH_SIZE];
    sha256_into(&mut out, &[&[t, pkt.path_len], &pkt.payload[..n]]);
    out
}

/// `get uplink.heap`: `> internal=<free> min=<lowest sampled free> psram=<free>` in bytes (the
/// network side samples every 250 ms, so `min` can miss a shorter dip), or `> unknown` before
/// the network side has measured it.
fn write_heap(r: &mut HString<CLI_REPLY_MAX>, h: Option<HeapStats>) {
    let _ = match h {
        Some(h) => write!(
            r,
            "> internal={} min={} psram={}",
            h.internal_free, h.internal_min, h.psram_free
        ),
        None => r.write_str("> unknown"),
    };
}

/// Whether `t` is at or before `now` (wrapping millisecond clock).
const fn is_due(now: u32, t: u32) -> bool {
    (now.wrapping_sub(t) as i32) >= 0
}

/// The slot bits of `mask`, lowest first.
fn slots_of(mask: u8) -> impl Iterator<Item = usize> {
    (0..MAX_BROKERS).filter(move |i| mask & (1 << i) != 0)
}

/// Why a pasted CA was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaRefusal {
    /// It did not fit [`CA_MAX`] bytes.
    TooLarge,
    /// It holds a private key (pasted by mistake).
    PrivateKey,
    /// It holds no PEM certificate, or a certificate block is not well formed (a line inside
    /// it that is not base64, or no END line).
    NotPem,
    /// It holds text outside the certificate blocks (a command typed into the paste, say).
    Stray,
}

impl fmt::Display for CaRefusal {
    /// The console's error reply.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(f, "ERR mqtt.ca too large (max {CA_MAX} bytes), CA cleared"),
            Self::PrivateKey => {
                f.write_str("ERR mqtt.ca: that is a private key, refused, CA cleared")
            }
            Self::NotPem => f.write_str("ERR mqtt.ca: no PEM certificate, CA cleared"),
            Self::Stray => f.write_str("ERR mqtt.ca: text outside the certificate, CA cleared"),
        }
    }
}

/// The line a paste ends with to abort it (ESC or Ctrl-C do the same on the console).
pub const CA_PASTE_ABORT: &[u8] = b"abort";

/// The reply to an aborted paste: the paste had already cleared the CA.
pub const CA_ABORTED: &str = "mqtt.ca paste aborted, CA cleared";

/// Checks a pasted CA: at most [`CA_MAX`] bytes (`overflow` says the paste did not fit), no
/// private key, and nothing but PEM certificates: one or more
/// `-----BEGIN CERTIFICATE-----` ... `-----END CERTIFICATE-----` blocks of base64 lines, with
/// only blank lines between and around them. Spaces and tabs at either end of a line are
/// ignored.
///
/// # Errors
///
/// The [`CaRefusal`] that applies: [`TooLarge`](CaRefusal::TooLarge), then
/// [`PrivateKey`](CaRefusal::PrivateKey), then [`NotPem`](CaRefusal::NotPem) (no complete
/// certificate, or a bad line inside one), then [`Stray`](CaRefusal::Stray).
pub fn check_ca_paste(ca: &[u8], overflow: bool) -> Result<(), CaRefusal> {
    const PEM_BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
    const PEM_END: &[u8] = b"-----END CERTIFICATE-----";
    const PEM_PRIVATE: &[u8] = b"PRIVATE KEY";
    if overflow {
        return Err(CaRefusal::TooLarge);
    }
    if ca.windows(PEM_PRIVATE.len()).any(|w| w == PEM_PRIVATE) {
        return Err(CaRefusal::PrivateKey);
    }
    let is_b64 = |l: &[u8]| {
        l.iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    };
    let mut inside = false;
    let mut certs = 0usize;
    let mut stray = false;
    for line in ca.split(|&b| b == b'\n') {
        let line = line.trim_ascii();
        if inside {
            if line == PEM_END {
                inside = false;
                certs += 1;
            } else if !is_b64(line) {
                return Err(CaRefusal::NotPem);
            }
        } else if line == PEM_BEGIN {
            inside = true;
        } else if !line.is_empty() {
            stray = true;
        }
    }
    if inside || certs == 0 {
        Err(CaRefusal::NotPem)
    } else if stray {
        Err(CaRefusal::Stray)
    } else {
        Ok(())
    }
}

impl<U: UplinkPort> UplinkAddon<U> {
    /// An add-on of which every byte is zero for [`Profile::Node`] (but for what `port` holds),
    /// `const` so a role can be placed in `.bss`. The broker cap is [`DEFAULT_BROKER_CAP`]
    /// until set, and the main broker's defaults come with [`UplinkHook::load`].
    pub const fn blank(port: U, profile: Profile) -> Self {
        Self {
            port,
            profile,
            cap: 0,
            build_epoch: 0,
            creds: ObserverCreds::BLANK,
            brokers: [
                BrokerCfg::BLANK,
                BrokerCfg::BLANK,
                BrokerCfg::BLANK,
                BrokerCfg::BLANK,
                BrokerCfg::BLANK,
                BrokerCfg::BLANK,
            ],
            applied_aud: [[0; AUD_MAX]; MAX_BROKERS],
            ca: Vec::new(),
            pub_hex: [0; 64],
            name: [0; 32],
            rx: RxStash {
                rssi: 0.0,
                raw: [0; MAX_TRANS_UNIT],
                len: 0,
            },
            stage: [0; PUB_PAYLOAD_MAX],
            dropped: 0,
            ca_dirty: false,
            creds_dirty: false,
            brokers_dirty: false,
            pasting: false,
            paste_overflow: false,
            creds_unreadable: false,
            brokers_unreadable: false,
            status_at: 0,
            pending_tokens: 0,
            pending_status: 0,
            pending_advert: 0,
            retry_at: 0,
            reboot_required: false,
            rx_clock: 0,
            next_at: None,
        }
    }

    /// Sets how the role uses the uplink. A role whose blank must stay all zero (the observer)
    /// builds it with [`Profile::Node`] and sets its own here, before [`UplinkHook::load`].
    pub fn set_profile(&mut self, profile: Profile) {
        self.profile = profile;
    }

    /// Sets how many broker slots the board runs (clamped to 1..=[`MAX_BROKERS`]). Call it
    /// before [`UplinkHook::start`]; slots at or over the cap are never configured, and the
    /// CLI refuses them.
    pub fn set_broker_cap(&mut self, cap: usize) {
        self.cap = cap.clamp(1, MAX_BROKERS);
    }

    /// How many broker slots the board runs.
    pub fn broker_cap(&self) -> usize {
        match self.cap {
            0 => DEFAULT_BROKER_CAP,
            n => n,
        }
    }

    /// The network port.
    pub fn port(&self) -> &U {
        &self.port
    }

    /// The network port, mutably.
    pub fn port_mut(&mut self) -> &mut U {
        &mut self.port
    }

    /// The WiFi, main broker and location settings.
    pub fn creds(&self) -> &ObserverCreds {
        &self.creds
    }

    /// The WiFi, main broker and location settings, to change (they are written at the next
    /// save); hand them over with [`reconfigure`](Self::reconfigure).
    pub fn creds_mut(&mut self) -> &mut ObserverCreds {
        self.creds_dirty = true;
        &mut self.creds
    }

    /// The broker slots; entry 0 holds only the main broker's extra settings.
    pub fn brokers(&self) -> &[BrokerCfg; MAX_BROKERS] {
        &self.brokers
    }

    /// The CA bundle (PEM), empty if none.
    pub fn ca(&self) -> &[u8] {
        &self.ca
    }

    /// The CA bundle, to fill (a paste); mark it with [`mark_ca_dirty`](Self::mark_ca_dirty)
    /// and hand it over with [`hand_over_ca`](Self::hand_over_ca).
    pub fn ca_mut(&mut self) -> &mut Vec<u8, CA_MAX> {
        &mut self.ca
    }

    /// Wipes the CA and marks it for writing.
    pub fn wipe_ca(&mut self) {
        self.ca.as_mut_slice().zeroize();
        self.ca.clear();
        self.ca_dirty = true;
    }

    /// Marks the CA for writing at the next save.
    pub fn mark_ca_dirty(&mut self) {
        self.ca_dirty = true;
    }

    /// Gives the CA to the network side for the next connects.
    pub fn hand_over_ca(&mut self) {
        self.port.set_ca(&self.ca);
    }

    /// The public key as upper-case hex.
    pub fn pub_hex(&self) -> &[u8; 64] {
        &self.pub_hex
    }

    /// Messages dropped since boot: refused by the uplink queue or too long to publish. The
    /// messages a broker lost by falling behind are its queue overruns
    /// ([`UplinkPort::overruns`]).
    pub fn dropped(&self) -> u32 {
        self.dropped
    }

    /// The IATA code for the topics: the stored code, or `XXX` when none is set.
    fn iata(&self) -> &str {
        match utf8_prefix(cstr_bytes(&self.creds.mqtt_iata)) {
            "" => "XXX",
            s => s,
        }
    }

    /// `meshcore/{iata or XXX}/{PUBKEY}/{leaf}`.
    pub fn topic(&self, leaf: &str) -> HString<TOPIC_MAX> {
        let key = core::str::from_utf8(&self.pub_hex).unwrap_or_default();
        let mut t = HString::new();
        // Fits: 9 + 7 + 1 + 64 + 1 + 7 bytes.
        for part in ["meshcore/", self.iata(), "/", key, "/", leaf] {
            let _ = t.push_str(part);
        }
        t
    }

    /// The MQTT client id: the node name (at most 23 bytes), `-` and the first 8 hex digits
    /// of the key, so two nodes with one name do not take each other's session on a shared
    /// broker.
    pub fn client_id(&self) -> HString<32> {
        let mut name = utf8_prefix(cstr_bytes(&self.name));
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

    /// Hands the current settings to the network side: the shared ones, the main broker
    /// (on unless `mqtt0.enable off`) and the slots under the cap.
    pub fn reconfigure(&mut self, reconnect: Reconnect) {
        let mut common = UplinkCommon::BLANK;
        common.wifi_ssid = self.creds.wifi_ssid;
        common.wifi_psk = self.creds.wifi_psk;
        common.packets_topic = self.topic("packets");
        common.status_topic = self.topic("status");
        common.client_id = self.client_id();
        let _ = common.key_user.push_str("v1_");
        let _ = common
            .key_user
            .push_str(core::str::from_utf8(&self.pub_hex).unwrap_or_default());
        // The main broker's on/off switch is its extra settings' (`mqtt0.enable`).
        let mut b0 = broker0_from_creds(&self.creds, &self.brokers[0]);
        // Slot 0 holds the whole main broker for the call, then its extras again; `b0` and
        // `common` wipe themselves when they go.
        core::mem::swap(&mut self.brokers[0], &mut b0);
        let cap = self.broker_cap();
        self.port
            .configure(&common, &self.brokers[..cap], reconnect);
        for (aud, b) in self.applied_aud.iter_mut().zip(&self.brokers) {
            let a = match b.audience_str() {
                "" => b.host_str(),
                a => a,
            };
            broker_cli::set_text(aud, a);
        }
        core::mem::swap(&mut self.brokers[0], &mut b0);
    }

    /// The slots under the cap whose session is up.
    pub fn up_mask(&self) -> u8 {
        (0..self.broker_cap())
            .filter(|&i| self.port.slot_state(i) == SlotState::Up)
            .fold(0, |m, i| m | (1 << i))
    }

    /// Queues the JSON in `stage[..len]` for `targets`.
    fn publish_staged(&mut self, targets: u8, topic: TopicKind, len: usize) -> Publish {
        if self.port.publish(targets, topic, &self.stage[..len]) {
            Publish::Queued
        } else {
            self.dropped = self.dropped.wrapping_add(1);
            Publish::Dropped
        }
    }

    /// Publishes the outcome of a JSON writer.
    fn publish_json(
        &mut self,
        targets: u8,
        topic: TopicKind,
        r: Result<usize, Truncated>,
    ) -> Publish {
        match r {
            Ok(n) => self.publish_staged(targets, topic, n),
            Err(_) => {
                self.dropped = self.dropped.wrapping_add(1);
                Publish::Dropped
            }
        }
    }

    /// `publishStatus("online")` to the slots of `targets` that are up (none up: skipped, so
    /// stale messages do not pile up in the queue while the brokers are down). `wall` is the
    /// timestamp.
    pub fn publish_status(&mut self, targets: u8, wall: u32, f: &StatusFacts<'_>) -> Publish {
        let targets = targets & self.up_mask();
        if targets == 0 {
            return Publish::Skipped;
        }
        let s = StatusJson {
            status: "online",
            epoch: wall,
            origin: cstr_bytes(&self.name),
            origin_id: &self.pub_hex,
            freq: f.radio.freq_mhz,
            bw: f.radio.bw_khz,
            sf: f.radio.sf,
            cr: f.radio.cr,
            model: f.model,
            firmware_version: f.firmware_version,
            battery_mv: f.battery_mv,
            uptime_secs: f.uptime_secs,
            debug_flags: f.debug_flags,
            queue_len: f.queue_len,
            noise_floor: f.noise_floor,
            tx_air_secs: f.tx_air_secs,
            rx_air_secs: f.rx_air_secs,
            recv_errors: f.recv_errors,
            packets_recv: f.packets_recv,
            packets_sent: f.packets_sent,
            repeat: f.repeat,
        };
        let r = write_status_json(&mut self.stage, &s);
        self.publish_json(targets, TopicKind::Status, r)
    }

    /// `publishSelfAdvert`: a signed zero-hop advert of this node to the packets topic of
    /// `targets`, when a position is set and the name is not the generated default.
    ///
    /// Unlike ZephCore, only with a trusted time (`trusted`): a signed advert with a
    /// far-future timestamp would make every node reject this identity's later adverts.
    pub fn publish_self_advert(
        &mut self,
        targets: u8,
        trusted: Option<u32>,
        id: &LocalIdentity,
    ) -> Publish {
        let (lat, lon) = (self.creds.lat_e6, self.creds.lon_e6);
        let name = cstr_bytes(&self.name);
        if !self_advert_wanted(lat, lon, name) {
            return Publish::Skipped;
        }
        let Some(ts) = trusted else {
            return Publish::Skipped;
        };
        let mut raw = [0u8; SELF_ADVERT_MAX];
        let n = build_self_advert(id, ts, lat, lon, name, &mut raw);
        let p = PacketJson {
            origin: name,
            origin_id: &self.pub_hex,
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
        let r = write_packet_json(&mut self.stage, &p);
        self.publish_json(targets, TopicKind::Packets, r)
    }

    /// Answers the token request of `slot`: a token for the slot's audience as last handed to
    /// the network side (its host when none is set), valid for [`TOKEN_TTL_S`] from `trusted`.
    /// Refused without a trusted time, with one outside the plausible window
    /// ([`token_time_ok`]: before 2026-03 or more than two years after the build), without an
    /// IATA code, for a slot with no host, or for a slot over the cap. The token is wiped after
    /// it is handed over.
    fn answer_token(&mut self, slot: usize, trusted: Option<u32>, id: &LocalIdentity) {
        let build = self.build_epoch;
        let iat = trusted.filter(|&t| token_time_ok(t, build));
        let ok = slot < self.broker_cap() && self.iata() != "XXX";
        let Some(iat) = iat.filter(|_| ok) else {
            self.port.post_token(slot, None);
            return;
        };
        let aud = utf8_prefix(cstr_bytes(&self.applied_aud[slot]));
        if aud.is_empty() {
            // No host was handed over for the slot: there is no broker to name.
            self.port.post_token(slot, None);
            return;
        }
        let mut buf = Zeroizing::new([0u8; TOKEN_MAX]);
        match write_token(&mut buf, id, aud, iat, iat.saturating_add(TOKEN_TTL_S)) {
            Ok(n) => self.port.post_token(slot, Some(&buf[..n])),
            Err(_) => self.port.post_token(slot, None),
        }
    }

    /// Publishes the connect-time status and self-advert still pending; one that could not be
    /// queued stays pending and is tried again after [`RETRY_MS`].
    fn retry_pending(
        &mut self,
        now: u32,
        trusted: Option<u32>,
        wall: u32,
        id: &LocalIdentity,
        f: &StatusFacts<'_>,
    ) {
        if (self.pending_status | self.pending_advert) == 0 || !is_due(now, self.retry_at) {
            return;
        }
        if self.pending_status != 0 {
            let t = self.pending_status;
            if self.publish_status(t, wall, f) != Publish::Dropped {
                self.pending_status = 0;
            }
        }
        if self.pending_advert != 0 {
            let t = self.pending_advert;
            if self.publish_self_advert(t, trusted, id) != Publish::Dropped {
                self.pending_advert = 0;
            }
        }
        self.retry_at = now.wrapping_add(RETRY_MS);
    }

    fn run_status_timer(&mut self, now: u32, wall: u32, f: &StatusFacts<'_>) {
        if !is_due(now, self.status_at) {
            return;
        }
        self.status_at = self.status_at.wrapping_add(STATUS_PERIOD_MS);
        if is_due(now, self.status_at) {
            // Far behind (a stalled loop): restart the period from now.
            self.status_at = now.wrapping_add(STATUS_PERIOD_MS);
        }
        self.publish_status(TARGETS_ALL, wall, f);
    }

    /// The next time [`UplinkHook::service`] has work.
    fn next_deadline(&self, now: u32) -> u32 {
        let mut best = self.status_at;
        if (self.pending_status | self.pending_advert) != 0
            && (self.retry_at.wrapping_sub(now) as i32) < (best.wrapping_sub(now) as i32)
        {
            best = self.retry_at;
        }
        best
    }

    /// Resets the broker slots to their defaults (the old values are wiped as they are
    /// replaced).
    fn reset_brokers(&mut self) {
        self.brokers.fill(BrokerCfg::BLANK);
        self.brokers[0] = BROKER0_DEFAULT;
    }

    /// Reads the extra brokers file over the defaults. A file with a wrong magic counts as
    /// missing (and is replaced at the next save); one of a layout version this firmware does
    /// not know (written by a newer one) is [`StoreError::Io`]: the defaults are used and the
    /// file is never written over.
    async fn load_brokers<S: Storage>(&mut self, st: &mut S) -> Result<(), StoreError> {
        let mut hdr = [0u8; BROKERS_HEADER_LEN];
        let got = read_at(st, BROKERS_PATH, 0, &mut hdr).await?;
        let n = match brokers_header_kind(&hdr[..got]) {
            BrokersHeader::Foreign => return Ok(()),
            BrokersHeader::UnknownVersion(_) => return Err(StoreError::Io),
            BrokersHeader::Records(n) => n,
        };
        let mut rec = Zeroizing::new([0u8; BROKER_REC_LEN]);
        for (i, cfg) in self.brokers.iter_mut().enumerate().take(n) {
            // At most 8 + 6 x 360 bytes, so it fits.
            let at = (BROKERS_HEADER_LEN + i * BROKER_REC_LEN) as u32;
            if read_at(st, BROKERS_PATH, at, &mut rec[..]).await? < BROKER_REC_LEN {
                break;
            }
            decode_broker_record(&rec, cfg);
        }
        Ok(())
    }
}

impl<U: UplinkPort> UplinkAddon<U> {
    /// Whether ZephCore's `set uplink.mqtt.tls <v>` would lower the main broker's protection: off
    /// its certificate check (2), or from TLS to plain while it logs in with a token. Raising it,
    /// or a password login between plain and TLS without the check, is ZephCore's.
    fn remote_tls_lowers(&self, v: &[u8]) -> bool {
        // The value as ZephCore's command stores it (`node_cli`): 1 for any non-zero number.
        let new = u8::from(atoi(v) != 0);
        let now = self.creds.mqtt_tls;
        new < now && (now == 2 || matches!(self.brokers[0].auth, Auth::Token))
    }

    /// A forwarding node's CA commands: `get mqtt.ca`, and `set mqtt.ca begin|clear` from the
    /// local console only. `None` for another line.
    fn ca_command(
        &mut self,
        line: &[u8],
        from: Sender,
        reply: &mut HString<CLI_REPLY_MAX>,
    ) -> Option<CliOutcome> {
        if line == b"get mqtt.ca" {
            if self.ca.is_empty() {
                let _ = reply.push_str("(not set)");
            } else {
                let _ = write!(reply, "{} bytes", self.ca.len());
            }
            return Some(CliOutcome::Done { save: false });
        }
        let val = line.strip_prefix(b"set mqtt.ca ")?;
        if from == Sender::Remote {
            let _ = reply.push_str(LOCAL_ONLY);
            return Some(CliOutcome::Done { save: false });
        }
        Some(match val {
            b"begin" => {
                // The paste (or nothing, if it fails) replaces the old CA.
                self.wipe_ca();
                self.pasting = true;
                self.paste_overflow = false;
                let _ = reply.push_str(
                    "mqtt.ca: paste the PEM certificate, then an empty line (ESC aborts)",
                );
                CliOutcome::Done { save: false }
            }
            b"clear" => {
                self.wipe_ca();
                self.reboot_required = true;
                let _ = reply.push_str("mqtt.ca cleared (reboot to apply)");
                CliOutcome::Done { save: true }
            }
            _ => {
                let _ = reply.push_str("ERR mqtt.ca: use begin or clear");
                CliOutcome::Done { save: false }
            }
        })
    }
}

impl<U: UplinkPort> UplinkHook for UplinkAddon<U> {
    /// Reads the credential file (ZephCore's defaults if it is missing or short), the CA
    /// (left out if it cannot be read or is over [`CA_MAX`]) and the extra brokers file.
    async fn load<S: Storage>(
        &mut self,
        st: &mut S,
        pubkey: &[u8; 32],
        name: &[u8],
        build_epoch: u32,
    ) -> Result<(), StoreError> {
        self.build_epoch = build_epoch;
        self.creds_dirty = false;
        let mut hex = HString::<64>::new();
        write_hex(&mut hex, pubkey);
        self.pub_hex.copy_from_slice(hex.as_bytes());
        self.set_name(name);
        let mut first = None;

        // A missing or short file gives ZephCore's defaults. A device error gives them too,
        // but then they are never written over the file.
        let mut img = Zeroizing::new([0u8; CREDS_LEN]);
        let read = read_at(st, CREDS_PATH, 0, &mut img[..]).await;
        self.creds_unreadable = matches!(read, Err(e) if e != StoreError::NotFound);
        if let Err(e) = read
            && e != StoreError::NotFound
        {
            first = Some(e);
        }
        let n = read.unwrap_or(0);
        self.creds = ObserverCreds::from_bytes(&img[..n]).unwrap_or(ObserverCreds::defaults());

        // The CA file is only written when the CA changes, so one that cannot be read (or is
        // too large) is left alone.
        self.ca.as_mut_slice().zeroize();
        self.ca.clear();
        self.ca_dirty = false;
        if let Ok(len) = st.len(CA_PATH).await
            && let Ok(len) = usize::try_from(len)
            && len <= CA_MAX
            && self.ca.resize(len, 0).is_ok()
            && read_at(st, CA_PATH, 0, &mut self.ca).await != Ok(len)
        {
            self.ca.as_mut_slice().zeroize();
            self.ca.clear();
        }

        self.reset_brokers();
        self.brokers_dirty = false;
        self.brokers_unreadable = false;
        match self.load_brokers(st).await {
            Ok(()) | Err(StoreError::NotFound) => {}
            Err(e) => {
                self.reset_brokers();
                self.brokers_unreadable = true;
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }

    fn start(&mut self, now_ms: u32) {
        self.status_at = now_ms.wrapping_add(STATUS_PERIOD_MS);
        self.pending_status = 0;
        self.pending_advert = 0;
        if self.enabled() {
            self.hand_over_ca();
            self.reconfigure(Reconnect::Wifi);
        }
    }

    /// The credential file (only when it changed; atomically, from a buffer wiped after use),
    /// the CA file (only when it changed; removed when there is no CA) and the extra brokers
    /// file (only when a byte of it changed).
    async fn save<S: Storage>(&mut self, st: &mut S) -> Result<(), StoreError> {
        let creds = if !self.creds_dirty {
            Ok(())
        } else if self.creds_unreadable {
            // The file is there but could not be read: keep it rather than write defaults
            // over the settings it holds.
            Err(StoreError::Io)
        } else {
            let img = self.creds.to_bytes();
            st.write_atomic(CREDS_PATH, &mut SliceSource::new(&img[..]))
                .await
        };
        if creds.is_ok() {
            self.creds_dirty = false;
        }
        let ca = if !self.ca_dirty {
            Ok(())
        } else if self.ca.is_empty() {
            match st.remove(CA_PATH).await {
                Err(StoreError::NotFound) => Ok(()),
                r => r,
            }
        } else {
            st.write_atomic(CA_PATH, &mut SliceSource::new(&self.ca))
                .await
        };
        if ca.is_ok() {
            self.ca_dirty = false;
        }
        let brokers = if !self.brokers_dirty {
            Ok(())
        } else if self.brokers_unreadable {
            Err(StoreError::Io)
        } else {
            let mut src = BrokerFile {
                brokers: &self.brokers,
                next: 0,
                buf: Zeroizing::new([0; BROKER_REC_LEN]),
                pos: 0,
                len: 0,
            };
            st.write_atomic(BROKERS_PATH, &mut src).await
        };
        if brokers.is_ok() {
            self.brokers_dirty = false;
        }
        creds.and(ca).and(brokers)
    }

    fn set_name(&mut self, name: &[u8]) {
        self.name.fill(0);
        let n = name.len().min(self.name.len() - 1);
        self.name[..n].copy_from_slice(&name[..n]);
    }

    /// The per-broker commands (see [`broker_cli`]). For the observer a change is handed to
    /// the network side at once (each broker whose settings moved reconnects). A forwarding
    /// node ([`Profile::Node`]) also answers ZephCore's `uplink.*` commands (see
    /// [`node_cli`]) and the CA commands (`set mqtt.ca begin|clear` from the local console,
    /// `get mqtt.ca`), and its changes apply at the next boot, as ZephCore's. A remote change
    /// of the main broker's host (`uplink.mqtt.host`) clears its token audience.
    fn cli(&mut self, line: &[u8], from: Sender, reply: &mut HString<CLI_REPLY_MAX>) -> CliOutcome {
        let live = self.profile == Profile::Observer;
        if line == b"get uplink.heap" {
            write_heap(reply, self.port.heap());
            return CliOutcome::Done { save: false };
        }
        if !live {
            // ZephCore's `uplink.mqtt.tls` takes 0 or 1. From a remote admin it may not lower the
            // main broker's protection: turn its certificate check (2) off, or move a token
            // login from TLS to plain TCP. Only the local console may, as with `mqtt.verify` and
            // `mqtt.transport`.
            if from == Sender::Remote
                && let Some(v) = line.strip_prefix(b"set uplink.mqtt.tls ")
                && self.remote_tls_lowers(v)
            {
                let _ = reply.push_str(LOCAL_ONLY);
                return CliOutcome::Done { save: false };
            }
            let link = self.port.link();
            match node_cli::run(line, &mut self.creds, link, self.reboot_required, reply) {
                NodeApplied::NotMine => {}
                NodeApplied::Shown => return CliOutcome::Done { save: false },
                NodeApplied::Changed => {
                    self.creds_dirty = true;
                    self.reboot_required = true;
                    if from == Sender::Remote
                        && line.starts_with(b"set uplink.mqtt.host ")
                        && self.brokers[0].audience[0] != 0
                    {
                        self.brokers[0].audience.fill(0);
                        self.brokers_dirty = true;
                    }
                    return CliOutcome::Done { save: true };
                }
            }
            if let Some(out) = self.ca_command(line, from, reply) {
                return out;
            }
        }
        // The extra brokers' keys and values are text; another line is not theirs.
        let Ok(line) = core::str::from_utf8(line) else {
            return CliOutcome::NotMine;
        };
        let cap = self.broker_cap();
        let port = &self.port;
        let mut t = BrokerTable {
            creds: &mut self.creds,
            brokers: &mut self.brokers,
            cap,
            live,
        };
        let applied = broker_cli::run(
            line,
            &mut t,
            |s| (port.slot_state(s), port.overruns(s)),
            from,
            reply,
        );
        match applied {
            Applied::NotMine => CliOutcome::NotMine,
            Applied::Shown => CliOutcome::Done { save: false },
            Applied::Changed { brokers, creds } => {
                self.brokers_dirty |= brokers;
                self.creds_dirty |= creds;
                if !live {
                    self.reboot_required = true;
                } else if self.enabled() {
                    self.reconfigure(Reconnect::Mqtt);
                }
                CliOutcome::Done { save: true }
            }
        }
    }

    fn ca_pasting(&self) -> bool {
        self.pasting
    }

    /// A line of the PEM text; the empty line checks the paste, keeps it (saved, applied at the
    /// next boot) or clears the CA, and replies. The line [`CA_PASTE_ABORT`] aborts.
    fn ca_paste_line(&mut self, line: &[u8], reply: &mut HString<CLI_REPLY_MAX>) -> CliOutcome {
        if !self.pasting {
            return CliOutcome::NotMine;
        }
        if line.trim_ascii() == CA_PASTE_ABORT {
            return self.ca_paste_abort(reply);
        }
        if !line.is_empty() {
            if self.ca.extend_from_slice(line).is_err() || self.ca.push(b'\n').is_err() {
                self.paste_overflow = true;
            }
            return CliOutcome::Done { save: false };
        }
        self.pasting = false;
        let overflow = core::mem::take(&mut self.paste_overflow);
        match check_ca_paste(&self.ca, overflow) {
            Ok(()) => {
                let _ = write!(
                    reply,
                    "mqtt.ca={} bytes (saved, reboot to apply)",
                    self.ca.len()
                );
            }
            Err(e) => {
                self.wipe_ca();
                let _ = write!(reply, "{e}");
            }
        }
        self.ca_dirty = true;
        self.reboot_required = true;
        CliOutcome::Done { save: true }
    }

    /// Ends the paste with no CA (`set mqtt.ca begin` cleared it), saved and applied at the
    /// next boot.
    fn ca_paste_abort(&mut self, reply: &mut HString<CLI_REPLY_MAX>) -> CliOutcome {
        if !self.pasting {
            return CliOutcome::NotMine;
        }
        self.pasting = false;
        self.paste_overflow = false;
        self.wipe_ca();
        self.ca_dirty = true;
        self.reboot_required = true;
        let _ = reply.push_str(CA_ABORTED);
        CliOutcome::Done { save: true }
    }

    fn on_rx_raw(&mut self, _snr: f32, rssi: f32, raw: &[u8]) {
        let n = raw.len().min(MAX_TRANS_UNIT);
        self.rx.rssi = rssi;
        self.rx.raw[..n].copy_from_slice(&raw[..n]);
        self.rx.len = n;
    }

    /// `enqueuePacket`: the packet JSON of the frame just received, for every broker (a
    /// forwarding node: for the brokers that are up, as ZephCore publishes only while
    /// connected).
    fn on_rx(&mut self, pkt: &Packet, score: f32, epoch: u32) {
        let targets = match self.profile {
            Profile::Observer => TARGETS_ALL,
            Profile::Node => self.up_mask(),
        };
        if !self.enabled() || targets == 0 {
            return;
        }
        let len = self.rx.len.min(MAX_TRANS_UNIT);
        let p = PacketJson {
            origin: cstr_bytes(&self.name),
            origin_id: &self.pub_hex,
            epoch,
            raw: &self.rx.raw[..len],
            packet_type: pkt.payload_type(),
            route_direct: pkt.is_route_direct(),
            payload_len: usize::from(pkt.payload_len),
            // C float-to-int conversions truncate toward zero, as `as` does.
            snr: pkt.snr() as i32,
            rssi: self.rx.rssi as i32,
            score_x1000: (score * 1000.0) as i32,
            hash: Some(zc_packet_hash(pkt)),
        };
        let r = write_packet_json(&mut self.stage, &p);
        self.publish_json(targets, TopicKind::Packets, r);
    }

    /// Takes the news: answers token requests, greets each broker that came up with the
    /// status and the self-advert (that broker only), retries what could not be queued, and
    /// runs the status timer. A time reading in the news is the status timestamp at once (the
    /// role sets its clock from it), but it is the role that decides whether to sign with it:
    /// while one is in the news, the tokens and the greetings wait for the next call, which is
    /// due at once, with the role's verdict in `trusted_epoch`.
    fn service(
        &mut self,
        now_ms: u32,
        trusted_epoch: Option<u32>,
        id: &LocalIdentity,
        f: &StatusFacts<'_>,
    ) -> (Option<SntpSample>, Option<u32>) {
        if !self.enabled() {
            self.next_at = None;
            return (None, None);
        }
        let news = self.port.take_news();
        self.pending_tokens |= news.token_wanted;
        if news.connected != 0 {
            self.pending_status |= news.connected;
            self.pending_advert |= news.connected;
            self.retry_at = now_ms;
        }
        if let Some(s) = news.sntp {
            let wall = s
                .unix_secs
                .saturating_add(now_ms.wrapping_sub(s.at_ms) / 1000);
            self.run_status_timer(now_ms, wall, f);
            self.next_at = Some(now_ms);
            return (news.sntp, self.next_at);
        }
        for slot in slots_of(core::mem::take(&mut self.pending_tokens)) {
            self.answer_token(slot, trusted_epoch, id);
        }
        self.retry_pending(now_ms, trusted_epoch, f.epoch, id, f);
        self.run_status_timer(now_ms, f.epoch, f);
        self.next_at = Some(self.next_deadline(now_ms));
        (None, self.next_at)
    }

    fn ask_time_again(&mut self, again: bool) {
        self.port.want_time(again);
    }

    fn enabled(&self) -> bool {
        match self.profile {
            Profile::Observer => true,
            Profile::Node => self.creds.reserved & 1 != 0,
        }
    }

    fn set_rx_clock(&mut self, epoch: u32) {
        self.rx_clock = epoch;
    }

    fn rx_clock(&self) -> u32 {
        self.rx_clock
    }

    fn next_service_at(&self) -> Option<u32> {
        self.next_at
    }

    /// The observer: the extra brokers' commands. A forwarding node: its `uplink.*` commands,
    /// then those.
    fn help_line(&self, i: usize) -> Option<&'static str> {
        match self.profile {
            Profile::Observer => BROKER_HELP.get(i).copied(),
            Profile::Node => NODE_HELP
                .get(i)
                .or_else(|| BROKER_HELP.get(i.checked_sub(NODE_HELP.len())?))
                .copied(),
        }
    }
}

#[cfg(test)]
mod tests;
