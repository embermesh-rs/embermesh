//! Uplink types shared by the observer role and the network side: the credential file,
//! the TLS mode, the published topics and the port the role talks to.
//!
//! Pure data and one trait; no I/O. The credential file is the raw `struct ObserverCreds`
//! that ZephCore writes to `/repeater/obs_creds`, so a node can move between the two
//! firmwares without losing its WiFi and broker settings.

pub mod addon;
pub mod broker_cli;
pub mod node_cli;
#[cfg(test)]
pub(crate) mod test_port;
pub mod token;

use core::fmt;

use heapless::String as HString;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// Where the credentials live on the flash volume.
pub const CREDS_PATH: &str = "/repeater/obs_creds";
/// Where the optional broker CA certificate (PEM) lives.
pub const CA_PATH: &str = "/repeater/obs_ca.pem";
/// Size of the credential file: 4-byte aligned, little endian.
pub const CREDS_LEN: usize = 404;
/// Largest accepted CA certificate, in bytes.
pub const CA_MAX: usize = 4096;
/// Largest MQTT payload the role publishes.
pub const PUB_PAYLOAD_MAX: usize = 1024;
/// Longest MQTT topic.
pub const TOPIC_MAX: usize = 160;

const SSID_AT: usize = 0;
const PSK_AT: usize = 64;
const HOST_AT: usize = 128;
const PORT_AT: usize = 256;
const TLS_AT: usize = 258;
const USER_AT: usize = 259;
const PASS_AT: usize = 323;
const IATA_AT: usize = 387;
const RESERVED_AT: usize = 395;
const LAT_AT: usize = 396;
const LON_AT: usize = 400;

/// WiFi, broker and location settings. Text fields are NUL padded; a field with no NUL
/// ends at its size.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct ObserverCreds {
    /// WiFi network name.
    pub wifi_ssid: [u8; 64],
    /// WiFi password; empty means an open network.
    pub wifi_psk: [u8; 64],
    /// MQTT broker host name.
    pub mqtt_host: [u8; 128],
    /// MQTT broker port.
    pub mqtt_port: u16,
    /// TLS mode byte; see [`ObserverCreds::tls_mode`].
    pub mqtt_tls: u8,
    /// MQTT user name.
    pub mqtt_user: [u8; 64],
    /// MQTT password.
    pub mqtt_password: [u8; 64],
    /// IATA location code used in the topics.
    pub mqtt_iata: [u8; 8],
    /// Padding byte; kept as read so a save does not change it.
    pub reserved: u8,
    /// Latitude in micro-degrees.
    pub lat_e6: i32,
    /// Longitude in micro-degrees.
    pub lon_e6: i32,
}

impl ObserverCreds {
    /// Every byte zero.
    pub const BLANK: Self = Self {
        wifi_ssid: [0; 64],
        wifi_psk: [0; 64],
        mqtt_host: [0; 128],
        mqtt_port: 0,
        mqtt_tls: 0,
        mqtt_user: [0; 64],
        mqtt_password: [0; 64],
        mqtt_iata: [0; 8],
        reserved: 0,
        lat_e6: 0,
        lon_e6: 0,
    };

    /// A fresh file: port 8883, TLS without verification, everything else empty.
    pub const fn defaults() -> Self {
        let mut c = Self::BLANK;
        c.mqtt_port = 8883;
        c.mqtt_tls = 1;
        c
    }

    /// Reads the first [`CREDS_LEN`] bytes of `b`; `None` if `b` is shorter. A caller that
    /// wants ZephCore's behaviour falls back to [`ObserverCreds::defaults`].
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let b = b.get(..CREDS_LEN)?;
        let mut c = Self::BLANK;
        c.wifi_ssid.copy_from_slice(&b[SSID_AT..PSK_AT]);
        c.wifi_psk.copy_from_slice(&b[PSK_AT..HOST_AT]);
        c.mqtt_host.copy_from_slice(&b[HOST_AT..PORT_AT]);
        c.mqtt_port = u16::from_le_bytes([b[PORT_AT], b[PORT_AT + 1]]);
        c.mqtt_tls = b[TLS_AT];
        c.mqtt_user.copy_from_slice(&b[USER_AT..PASS_AT]);
        c.mqtt_password.copy_from_slice(&b[PASS_AT..IATA_AT]);
        c.mqtt_iata.copy_from_slice(&b[IATA_AT..RESERVED_AT]);
        c.reserved = b[RESERVED_AT];
        c.lat_e6 = i32::from_le_bytes([b[LAT_AT], b[LAT_AT + 1], b[LAT_AT + 2], b[LAT_AT + 3]]);
        c.lon_e6 = i32::from_le_bytes([b[LON_AT], b[LON_AT + 1], b[LON_AT + 2], b[LON_AT + 3]]);
        Some(c)
    }

    /// The file image. The buffer is wiped when dropped.
    pub fn to_bytes(&self) -> Zeroizing<[u8; CREDS_LEN]> {
        let mut b = Zeroizing::new([0u8; CREDS_LEN]);
        b[SSID_AT..PSK_AT].copy_from_slice(&self.wifi_ssid);
        b[PSK_AT..HOST_AT].copy_from_slice(&self.wifi_psk);
        b[HOST_AT..PORT_AT].copy_from_slice(&self.mqtt_host);
        b[PORT_AT..PORT_AT + 2].copy_from_slice(&self.mqtt_port.to_le_bytes());
        b[TLS_AT] = self.mqtt_tls;
        b[USER_AT..PASS_AT].copy_from_slice(&self.mqtt_user);
        b[PASS_AT..IATA_AT].copy_from_slice(&self.mqtt_password);
        b[IATA_AT..RESERVED_AT].copy_from_slice(&self.mqtt_iata);
        b[RESERVED_AT] = self.reserved;
        b[LAT_AT..LAT_AT + 4].copy_from_slice(&self.lat_e6.to_le_bytes());
        b[LON_AT..LON_AT + 4].copy_from_slice(&self.lon_e6.to_le_bytes());
        b
    }

    /// The TLS mode: 0 plain, 2 verify against the CA, anything else TLS without
    /// verification (ZephCore treats every nonzero value as TLS).
    pub const fn tls_mode(&self) -> TlsMode {
        match self.mqtt_tls {
            0 => TlsMode::Plain,
            2 => TlsMode::VerifyCa,
            _ => TlsMode::NoVerify,
        }
    }

    /// A text field up to its first NUL; invalid UTF-8 reads as empty.
    pub fn field_str(f: &[u8]) -> &str {
        let end = f.iter().position(|&b| b == 0).unwrap_or(f.len());
        core::str::from_utf8(&f[..end]).unwrap_or("")
    }
}

impl fmt::Debug for ObserverCreds {
    /// Shows the network name, broker, port, TLS mode and IATA code; the password, user
    /// name and location are redacted.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObserverCreds")
            .field("wifi_ssid", &Self::field_str(&self.wifi_ssid))
            .field("wifi_psk", &"***")
            .field("mqtt_host", &Self::field_str(&self.mqtt_host))
            .field("mqtt_port", &self.mqtt_port)
            .field("mqtt_tls", &self.mqtt_tls)
            .field("mqtt_user", &"***")
            .field("mqtt_password", &"***")
            .field("mqtt_iata", &Self::field_str(&self.mqtt_iata))
            .field("lat_e6", &"***")
            .field("lon_e6", &"***")
            .finish()
    }
}

/// How the broker connection is secured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsMode {
    /// No TLS (byte 0).
    Plain,
    /// TLS without certificate checks (byte 1 and 3..=255).
    NoVerify,
    /// TLS with the certificate checked against the stored CA (byte 2).
    VerifyCa,
}

/// Which topic a payload goes to.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopicKind {
    /// `.../packets`.
    Packets = 0,
    /// `.../status`.
    Status = 1,
}

/// How much of the connection a configuration change tears down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reconnect {
    /// Nothing; the new values apply when they are next read.
    None,
    /// Reconnect to the broker.
    Mqtt,
    /// Reconnect WiFi, which implies the broker.
    Wifi,
}

/// What the network side reports about the link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkState {
    /// WiFi is associated and has an address.
    pub wifi_ready: bool,
    /// The MQTT session is up.
    pub mqtt_connected: bool,
}

/// A network time reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SntpSample {
    /// Seconds since the Unix epoch.
    pub unix_secs: u32,
    /// The monotonic millisecond clock when the reading arrived.
    pub at_ms: u32,
}

/// How many broker slots the firmware has room for (the static slot count).
pub const MAX_BROKERS: usize = 6;
/// Where the extra broker settings live on the flash volume.
pub const BROKERS_PATH: &str = "/repeater/uplink_brokers";
/// Longest authentication token, in bytes.
pub const TOKEN_MAX: usize = 512;
/// How long a token stays valid, in seconds.
pub const TOKEN_TTL_S: u32 = 3600;
/// The earliest token issue time (UNIX seconds, 2026-03-01): an earlier clock has not been set.
/// The same floor as the retained clock's.
pub const TOKEN_MIN_IAT: u32 = 1_772_323_200;
/// How far past the firmware build a token issue time may lie (730 days, the ceiling of the
/// mesh time sync's bootstrap step): a later clock is wrong, and a token signed with it would
/// stay valid until then.
pub const TOKEN_MAX_AHEAD_SECS: u32 = 730 * 24 * 3600;

/// Whether `t` is at most [`TOKEN_MAX_AHEAD_SECS`] after the firmware build at `build_epoch`:
/// the ceiling of a clock the node signs with (login tokens and the self-advert). A retained
/// clock past it is not trusted for signing; its floor is the platform's (the retained clock
/// is only kept from 2026-03 on).
pub const fn below_sign_ceiling(t: u32, build_epoch: u32) -> bool {
    t <= build_epoch.saturating_add(TOKEN_MAX_AHEAD_SECS)
}

/// Whether `iat` may be a token's issue time for firmware built at `build_epoch`: from
/// [`TOKEN_MIN_IAT`] to [`TOKEN_MAX_AHEAD_SECS`] after the build.
pub const fn token_time_ok(iat: u32, build_epoch: u32) -> bool {
    iat >= TOKEN_MIN_IAT && below_sign_ceiling(iat, build_epoch)
}

/// How far a network time reading may move the time the node signs with from its current
/// trusted time without corroboration: 24 hours.
pub const NET_STEP_TRUST_SECS: u32 = 24 * 3600;

/// Whether a network time reading `t` may become the time the node signs with (login tokens and
/// the self-advert). It must be a plausible token time ([`token_time_ok`]). With no trusted
/// time yet (`trusted_now` is `None`) that is enough; otherwise it must lie within
/// [`NET_STEP_TRUST_SECS`] of `trusted_now`, or `corroborated` (asked only then; the mesh time
/// sync's consensus) must agree with it. A forged or broken time server can then move the wall
/// clock, as ZephCore lets it, but not far what the node signs.
pub fn net_time_signable(
    t: u32,
    build_epoch: u32,
    trusted_now: Option<u32>,
    corroborated: impl FnOnce() -> bool,
) -> bool {
    if !token_time_ok(t, build_epoch) {
        return false;
    }
    match trusted_now {
        None => true,
        Some(cur) if cur.abs_diff(t) <= NET_STEP_TRUST_SECS => true,
        Some(_) => corroborated(),
    }
}

/// The target mask that addresses every broker slot.
pub const TARGETS_ALL: u8 = (1u16 << MAX_BROKERS).wrapping_sub(1) as u8;

/// How a broker connection is carried.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transport {
    /// Plain TCP.
    #[default]
    Tcp = 0,
    /// TLS over TCP.
    Tls = 1,
    /// WebSocket over plain TCP.
    Ws = 2,
    /// WebSocket over TLS.
    Wss = 3,
}

impl Transport {
    /// The transport for a file byte; `None` for an unknown value.
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Tcp),
            1 => Some(Self::Tls),
            2 => Some(Self::Ws),
            3 => Some(Self::Wss),
            _ => None,
        }
    }

    /// Whether the connection runs TLS.
    pub const fn is_tls(self) -> bool {
        matches!(self, Self::Tls | Self::Wss)
    }

    /// Whether MQTT runs inside WebSocket frames.
    pub const fn is_ws(self) -> bool {
        matches!(self, Self::Ws | Self::Wss)
    }
}

/// How the node proves itself to a broker.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Auth {
    /// No user name.
    #[default]
    None = 0,
    /// The configured user name and password.
    Password = 1,
    /// A signed token made from the node's identity key.
    Token = 2,
}

impl Auth {
    /// The mode for a file byte; `None` for an unknown value.
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Password),
            2 => Some(Self::Token),
            _ => Option::None,
        }
    }
}

/// One broker. Text fields are NUL padded like [`ObserverCreds`]; an empty `audience` means
/// "use the host".
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct BrokerCfg {
    /// The slot is in use.
    pub enabled: bool,
    /// How the connection is carried.
    #[zeroize(skip)]
    pub transport: Transport,
    /// With TLS, check the certificate against the CA bundle.
    pub verify_ca: bool,
    /// How the node logs in.
    #[zeroize(skip)]
    pub auth: Auth,
    /// TCP port.
    pub port: u16,
    /// Host name or address.
    pub host: [u8; 128],
    /// MQTT user name (password mode).
    pub user: [u8; 64],
    /// MQTT password (password mode).
    pub password: [u8; 64],
    /// Token audience; empty means the host.
    pub audience: [u8; 64],
    /// WebSocket request path.
    pub ws_path: [u8; 32],
}

impl BrokerCfg {
    /// Every field empty and the slot disabled.
    pub const BLANK: Self = Self {
        enabled: false,
        transport: Transport::Tcp,
        verify_ca: false,
        auth: Auth::None,
        port: 0,
        host: [0; 128],
        user: [0; 64],
        password: [0; 64],
        audience: [0; 64],
        ws_path: [0; 32],
    };

    /// The host as text (up to the first NUL).
    pub fn host_str(&self) -> &str {
        ObserverCreds::field_str(&self.host)
    }

    /// The token audience as text; empty means the host.
    pub fn audience_str(&self) -> &str {
        ObserverCreds::field_str(&self.audience)
    }

    /// The WebSocket path as text.
    pub fn ws_path_str(&self) -> &str {
        ObserverCreds::field_str(&self.ws_path)
    }
}

impl BrokerCfg {
    /// Whether the slot logs in with a token over a link that does not prove the broker's
    /// identity: plain TCP or WebSocket, or TLS without the certificate check. Whoever sits on
    /// the path (or poses as the broker) can then reuse the token until it expires.
    pub const fn token_exposed(&self) -> bool {
        matches!(self.auth, Auth::Token) && !(self.transport.is_tls() && self.verify_ca)
    }
}

impl Default for BrokerCfg {
    fn default() -> Self {
        Self::BLANK
    }
}

impl fmt::Debug for BrokerCfg {
    /// Shows everything except the user name and password.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrokerCfg")
            .field("enabled", &self.enabled)
            .field("transport", &self.transport)
            .field("verify_ca", &self.verify_ca)
            .field("auth", &self.auth)
            .field("port", &self.port)
            .field("host", &self.host_str())
            .field("user", &"***")
            .field("password", &"***")
            .field("audience", &self.audience_str())
            .field("ws_path", &self.ws_path_str())
            .finish()
    }
}

/// Magic at the start of the broker file.
const BROKERS_MAGIC: [u8; 4] = *b"EMUB";
/// Version of the broker file layout.
const BROKERS_VERSION: u8 = 1;
/// Bytes before the first record.
pub const BROKERS_HEADER_LEN: usize = 8;
/// Bytes per record.
pub const BROKER_REC_LEN: usize = 360;
/// Size of the largest broker file.
pub const BROKERS_FILE_MAX: usize = BROKERS_HEADER_LEN + MAX_BROKERS * BROKER_REC_LEN;

const REC_FLAGS: usize = 0;
const REC_TRANSPORT: usize = 1;
const REC_AUTH: usize = 2;
const REC_PORT: usize = 4;
const REC_HOST: usize = 6;
const REC_USER: usize = REC_HOST + 128;
const REC_PASS: usize = REC_USER + 64;
const REC_AUD: usize = REC_PASS + 64;
const REC_PATH: usize = REC_AUD + 64;
const FLAG_ENABLED: u8 = 1;
const FLAG_VERIFY: u8 = 2;

/// What the header of a broker file says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrokersHeader {
    /// Too short or a wrong magic: not a broker file (a save replaces it).
    Foreign,
    /// A broker file of a layout version this firmware does not know (a newer firmware wrote
    /// it): kept as it is, never overwritten.
    UnknownVersion(u8),
    /// A broker file of this many records, cut to [`MAX_BROKERS`].
    Records(usize),
}

/// Reads the header at the start of `b`.
pub fn brokers_header_kind(b: &[u8]) -> BrokersHeader {
    let Some(h) = b.get(..BROKERS_HEADER_LEN) else {
        return BrokersHeader::Foreign;
    };
    if h[..4] != BROKERS_MAGIC {
        return BrokersHeader::Foreign;
    }
    if h[4] != BROKERS_VERSION {
        return BrokersHeader::UnknownVersion(h[4]);
    }
    BrokersHeader::Records(usize::from(h[5]).min(MAX_BROKERS))
}

/// Reads the broker file `b` into `out` and returns how many records were read; 0 for a
/// wrong magic or version, or a header with no complete record. A count above
/// [`MAX_BROKERS`] or above what `b` holds is cut to fit. A record with an unknown transport
/// or login mode comes out disabled. Entries of `out` from the returned count on are left
/// as they were.
pub fn decode_brokers(b: &[u8], out: &mut [BrokerCfg; MAX_BROKERS]) -> usize {
    let Some(n) = brokers_header_count(b) else {
        return 0;
    };
    let body = &b[BROKERS_HEADER_LEN..];
    let n = n.min(body.len() / BROKER_REC_LEN);
    for (cfg, r) in out
        .iter_mut()
        .zip(body.as_chunks::<BROKER_REC_LEN>().0)
        .take(n)
    {
        decode_broker_record(r, cfg);
    }
    n
}

/// The record count of a broker file header (`b` holds at least the header), cut to
/// [`MAX_BROKERS`]; `None` for a short header or a wrong magic or version.
pub fn brokers_header_count(b: &[u8]) -> Option<usize> {
    match brokers_header_kind(b) {
        BrokersHeader::Records(n) => Some(n),
        BrokersHeader::Foreign | BrokersHeader::UnknownVersion(_) => None,
    }
}

/// Reads one broker record into `cfg`. A record with an unknown transport or login mode comes
/// out disabled, with plain TCP and no login.
pub fn decode_broker_record(r: &[u8; BROKER_REC_LEN], cfg: &mut BrokerCfg) {
    let known = Transport::from_u8(r[REC_TRANSPORT]).zip(Auth::from_u8(r[REC_AUTH]));
    cfg.enabled = r[REC_FLAGS] & FLAG_ENABLED != 0 && known.is_some();
    cfg.verify_ca = r[REC_FLAGS] & FLAG_VERIFY != 0;
    (cfg.transport, cfg.auth) = known.unwrap_or_default();
    cfg.port = u16::from_le_bytes([r[REC_PORT], r[REC_PORT + 1]]);
    cfg.host.copy_from_slice(&r[REC_HOST..REC_USER]);
    cfg.user.copy_from_slice(&r[REC_USER..REC_PASS]);
    cfg.password.copy_from_slice(&r[REC_PASS..REC_AUD]);
    cfg.audience.copy_from_slice(&r[REC_AUD..REC_PATH]);
    cfg.ws_path.copy_from_slice(&r[REC_PATH..REC_PATH + 32]);
}

/// Writes one broker record for `cfg` into `r` (padding zeroed). The caller wipes `r`
/// afterwards: it holds the password.
pub fn encode_broker_record(cfg: &BrokerCfg, r: &mut [u8; BROKER_REC_LEN]) {
    r.fill(0);
    r[REC_FLAGS] = (u8::from(cfg.enabled) * FLAG_ENABLED) | (u8::from(cfg.verify_ca) * FLAG_VERIFY);
    r[REC_TRANSPORT] = cfg.transport as u8;
    r[REC_AUTH] = cfg.auth as u8;
    r[REC_PORT..REC_PORT + 2].copy_from_slice(&cfg.port.to_le_bytes());
    r[REC_HOST..REC_USER].copy_from_slice(&cfg.host);
    r[REC_USER..REC_PASS].copy_from_slice(&cfg.user);
    r[REC_PASS..REC_AUD].copy_from_slice(&cfg.password);
    r[REC_AUD..REC_PATH].copy_from_slice(&cfg.audience);
    r[REC_PATH..REC_PATH + 32].copy_from_slice(&cfg.ws_path);
}

/// The header of a broker file of `count` records (at most [`MAX_BROKERS`]).
pub fn brokers_header(count: usize) -> [u8; BROKERS_HEADER_LEN] {
    let mut h = [0u8; BROKERS_HEADER_LEN];
    h[..4].copy_from_slice(&BROKERS_MAGIC);
    h[4] = BROKERS_VERSION;
    // Cut to MAX_BROKERS, so it fits.
    h[5] = count.min(MAX_BROKERS) as u8;
    h
}

/// Writes the broker file for `t` (at most [`MAX_BROKERS`] records, and only as many as fit
/// in `out`) and returns the bytes used; 0 if `out` cannot hold the header. The caller wipes
/// `out` afterwards: it holds passwords.
pub fn encode_brokers(t: &[BrokerCfg], out: &mut [u8]) -> usize {
    let Some(body) = out.get_mut(BROKERS_HEADER_LEN..) else {
        return 0;
    };
    let mut n = 0;
    for (cfg, r) in t
        .iter()
        .take(MAX_BROKERS)
        .zip(body.as_chunks_mut::<BROKER_REC_LEN>().0)
    {
        encode_broker_record(cfg, r);
        n += 1;
    }
    out[..BROKERS_HEADER_LEN].copy_from_slice(&brokers_header(n));
    BROKERS_HEADER_LEN + n * BROKER_REC_LEN
}

/// Broker 0: host, port, user and password from the ZephCore credential file, the rest
/// (enabled, authentication, audience, WebSocket path) from `ext`. The credential file's TLS
/// byte decides plain or TLS (2 also verifies the certificate); `ext.transport` only decides
/// whether the connection is carried in WebSocket frames.
pub fn broker0_from_creds(c: &ObserverCreds, ext: &BrokerCfg) -> BrokerCfg {
    let mut b = ext.clone();
    b.host = c.mqtt_host;
    b.port = c.mqtt_port;
    b.user = c.mqtt_user;
    b.password = c.mqtt_password;
    b.verify_ca = c.tls_mode() == TlsMode::VerifyCa;
    b.transport = broker0_transport(c, ext);
    b
}

/// Broker 0's transport: plain or TLS from the credential file's TLS byte, WebSocket or not
/// from `ext.transport`.
pub fn broker0_transport(c: &ObserverCreds, ext: &BrokerCfg) -> Transport {
    match (c.tls_mode() == TlsMode::Plain, ext.transport.is_ws()) {
        (true, false) => Transport::Tcp,
        (false, false) => Transport::Tls,
        (true, true) => Transport::Ws,
        (false, true) => Transport::Wss,
    }
}

/// What every broker session shares: WiFi, the topics, the client id and the key-auth user.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct UplinkCommon {
    /// WiFi network name.
    pub wifi_ssid: [u8; 64],
    /// WiFi password; empty means an open network.
    pub wifi_psk: [u8; 64],
    /// `meshcore/{iata|XXX}/{PUBKEY64}/packets`.
    pub packets_topic: HString<TOPIC_MAX>,
    /// `meshcore/{iata|XXX}/{PUBKEY64}/status`.
    pub status_topic: HString<TOPIC_MAX>,
    /// The MQTT client id.
    pub client_id: HString<32>,
    /// The user name for token login: `v1_` and the 64 hex digits of the public key.
    pub key_user: HString<67>,
}

impl UplinkCommon {
    /// Everything empty.
    pub const BLANK: Self = Self {
        wifi_ssid: [0; 64],
        wifi_psk: [0; 64],
        packets_topic: HString::new(),
        status_topic: HString::new(),
        client_id: HString::new(),
        key_user: HString::new(),
    };
}

impl Default for UplinkCommon {
    fn default() -> Self {
        Self::BLANK
    }
}

impl fmt::Debug for UplinkCommon {
    /// Shows everything except the WiFi password.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UplinkCommon")
            .field("wifi_ssid", &ObserverCreds::field_str(&self.wifi_ssid))
            .field("wifi_psk", &"***")
            .field("packets_topic", &self.packets_topic)
            .field("status_topic", &self.status_topic)
            .field("client_id", &self.client_id)
            .field("key_user", &self.key_user)
            .finish()
    }
}

/// News from the network side since the last call to [`UplinkPort::take_news`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UplinkNews {
    /// Slots whose session came up, one bit per slot.
    pub connected: u8,
    /// Slots waiting for a token, one bit per slot.
    pub token_wanted: u8,
    /// A new time reading, if any.
    pub sntp: Option<SntpSample>,
}

/// Where one broker slot stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SlotState {
    /// Not enabled.
    #[default]
    Disabled,
    /// Enabled, waiting for the network or the first configuration.
    Waiting,
    /// A token slot waiting for a trusted clock or an IATA code.
    NoClock,
    /// Connecting (TCP, TLS, WebSocket, CONNECT).
    Connecting,
    /// The session is up.
    Up,
    /// Waiting this many seconds before the next try.
    Backoff(u16),
    /// The broker refused the login with this CONNACK code.
    Refused(u8),
}

/// The heap as the network side last measured it, bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapStats {
    /// Internal RAM free now (the WiFi driver and the thread stacks need it).
    pub internal_free: u32,
    /// The lowest internal free seen since boot (sampled, so a short dip can be missed).
    pub internal_min: u32,
    /// PSRAM free now (0 without PSRAM).
    pub psram_free: u32,
}

/// The role's view of the network. Synchronous; no call blocks.
pub trait UplinkPort {
    /// Applies a new configuration to the first `brokers.len()` slots; `reconnect` says what
    /// to tear down.
    fn configure(&mut self, common: &UplinkCommon, brokers: &[BrokerCfg], reconnect: Reconnect);
    /// Sets the CA bundle (PEM, possibly several certificates) for the next connects; empty
    /// clears it.
    fn set_ca(&mut self, pem: &[u8]);
    /// Queues a QoS 0, not retained message for the slots in the `targets` bit mask (see
    /// [`TARGETS_ALL`]). `false` only if the payload is over [`PUB_PAYLOAD_MAX`].
    fn publish(&mut self, targets: u8, topic: TopicKind, payload: &[u8]) -> bool;
    /// Answers a token request for `slot`; `None` refuses it (no trusted clock, no IATA).
    fn post_token(&mut self, slot: usize, token: Option<&[u8]>);
    /// The current link state; `mqtt_connected` is true when any slot is up.
    fn link(&self) -> LinkState;
    /// The state of one slot ([`SlotState::Disabled`] for a slot out of range).
    fn slot_state(&self, slot: usize) -> SlotState;
    /// Takes the news since the last call.
    fn take_news(&mut self) -> UplinkNews;
    /// Whether the network side should ask the time server again soon although the last query of
    /// the lease succeeded: the role has a reading that nothing confirms yet. It stands until
    /// the next call. The default does nothing.
    fn want_time(&mut self, _wanted: bool) {}
    /// Queue overruns of `slot`: messages it lost because its broker fell a whole queue
    /// behind (0 when the network side does not count them, or for a slot out of range).
    fn overruns(&self, _slot: usize) -> u32 {
        0
    }
    /// The heap as last measured (`get uplink.heap`); `None` when not measured (the default).
    fn heap(&self) -> Option<HeapStats> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled() -> [u8; CREDS_LEN] {
        let mut b = [0u8; CREDS_LEN];
        for (i, v) in b.iter_mut().enumerate() {
            *v = (i % 251) as u8 + 1;
        }
        b
    }

    #[test]
    fn creds_layout_offsets_match_the_c_struct() {
        let mut c = ObserverCreds::BLANK;
        c.wifi_ssid[0] = 1;
        c.wifi_psk[0] = 2;
        c.mqtt_host[0] = 3;
        c.mqtt_port = 0x0201;
        c.mqtt_tls = 4;
        c.mqtt_user[0] = 5;
        c.mqtt_password[0] = 6;
        c.mqtt_iata[0] = 7;
        c.reserved = 8;
        c.lat_e6 = -2;
        c.lon_e6 = 0x0403_0201;
        let b = c.to_bytes();
        assert_eq!(b.len(), 404);
        let mut want = [0u8; CREDS_LEN];
        want[0] = 1;
        want[64] = 2;
        want[128] = 3;
        want[256] = 0x01;
        want[257] = 0x02;
        want[258] = 4;
        want[259] = 5;
        want[323] = 6;
        want[387] = 7;
        want[395] = 8;
        want[396..400].copy_from_slice(&[0xFE, 0xFF, 0xFF, 0xFF]);
        want[400..404].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(*b, want);
    }

    #[test]
    fn creds_round_trip_keeps_every_byte() {
        let src = filled();
        let c = ObserverCreds::from_bytes(&src).expect("full length");
        assert_eq!(*c.to_bytes(), src);
    }

    #[test]
    fn creds_from_bytes_uses_the_first_404_bytes_only() {
        let mut long = [0u8; CREDS_LEN + 9];
        long[..CREDS_LEN].copy_from_slice(&filled());
        long[CREDS_LEN..].fill(0xEE);
        let c = ObserverCreds::from_bytes(&long).expect("long enough");
        assert_eq!(*c.to_bytes(), filled());
    }

    #[test]
    fn creds_from_bytes_rejects_short_input() {
        assert!(ObserverCreds::from_bytes(&[]).is_none());
        assert!(ObserverCreds::from_bytes(&[0u8; CREDS_LEN - 1]).is_none());
        assert!(ObserverCreds::from_bytes(&[0u8; CREDS_LEN]).is_some());
    }

    #[test]
    fn creds_defaults_are_port_8883_tls_1() {
        let d = ObserverCreds::defaults();
        assert_eq!(d.mqtt_port, 8883);
        assert_eq!(d.mqtt_tls, 1);
        assert_eq!(d.tls_mode(), TlsMode::NoVerify);
        let b = d.to_bytes();
        assert_eq!(&b[256..259], &[0xB3, 0x22, 1]);
        assert!(b[..256].iter().all(|&x| x == 0));
        assert!(b[259..].iter().all(|&x| x == 0));
        assert_eq!(ObserverCreds::BLANK.to_bytes()[..], [0u8; CREDS_LEN]);
    }

    #[test]
    fn tls_mode_mapping() {
        let mut c = ObserverCreds::BLANK;
        let want = |c: &ObserverCreds| c.tls_mode();
        assert_eq!(want(&c), TlsMode::Plain);
        c.mqtt_tls = 1;
        assert_eq!(want(&c), TlsMode::NoVerify);
        c.mqtt_tls = 2;
        assert_eq!(want(&c), TlsMode::VerifyCa);
        for v in [3u8, 4, 128, 255] {
            c.mqtt_tls = v;
            assert_eq!(want(&c), TlsMode::NoVerify);
        }
    }

    #[test]
    fn field_str_edges() {
        assert_eq!(ObserverCreds::field_str(&[]), "");
        assert_eq!(ObserverCreds::field_str(&[0, b'a']), "");
        assert_eq!(ObserverCreds::field_str(b"ab\0cd"), "ab");
        assert_eq!(ObserverCreds::field_str(b"abcd"), "abcd");
        assert_eq!(ObserverCreds::field_str(&[0xFF, 0xFE, 0]), "");
        assert_eq!(ObserverCreds::field_str(&[b'a', 0xC3]), "");
    }

    #[test]
    fn creds_debug_redacts_secrets() {
        let mut c = ObserverCreds::defaults();
        c.wifi_ssid[..4].copy_from_slice(b"lab1");
        c.wifi_psk[..6].copy_from_slice(b"pskVal");
        c.mqtt_user[..7].copy_from_slice(b"userVal");
        c.mqtt_password[..7].copy_from_slice(b"passVal");
        c.lat_e6 = 47_497_900;
        let s = std::format!("{c:?}");
        assert!(s.contains("lab1"));
        for secret in ["pskVal", "userVal", "passVal", "47497900"] {
            assert!(!s.contains(secret), "{secret} leaked");
        }
    }

    #[test]
    fn creds_zeroize_clears_every_field() {
        let mut c = ObserverCreds::from_bytes(&filled()).expect("full length");
        c.zeroize();
        assert_eq!(*c.to_bytes(), [0u8; CREDS_LEN]);
    }

    #[test]
    fn topic_kind_discriminants() {
        assert_eq!(TopicKind::Packets as u8, 0);
        assert_eq!(TopicKind::Status as u8, 1);
    }

    fn sample_broker(n: u8) -> BrokerCfg {
        let mut b = BrokerCfg::BLANK;
        b.enabled = n.is_multiple_of(2);
        b.verify_ca = n.is_multiple_of(3);
        b.transport = Transport::from_u8(n % 4).expect("known");
        b.auth = Auth::from_u8(n % 3).expect("known");
        b.port = 1000 + u16::from(n);
        b.host[..5].copy_from_slice(b"h.exa");
        b.host[127] = n;
        b.user[0] = n;
        b.password[63] = n + 1;
        b.audience[..3].copy_from_slice(b"aud");
        b.ws_path[..4].copy_from_slice(b"/mqt");
        b
    }

    fn same(a: &BrokerCfg, b: &BrokerCfg) -> bool {
        a.enabled == b.enabled
            && a.transport == b.transport
            && a.verify_ca == b.verify_ca
            && a.auth == b.auth
            && a.port == b.port
            && a.host == b.host
            && a.user == b.user
            && a.password == b.password
            && a.audience == b.audience
            && a.ws_path == b.ws_path
    }

    #[test]
    fn brokers_file_round_trip() {
        let t: [BrokerCfg; MAX_BROKERS] = core::array::from_fn(|i| sample_broker(i as u8));
        let mut file = [0xAAu8; BROKERS_FILE_MAX];
        let n = encode_brokers(&t, &mut file);
        assert_eq!(n, BROKERS_FILE_MAX);
        assert_eq!(&file[..8], b"EMUB\x01\x06\0\0");
        let mut out = [BrokerCfg::BLANK; MAX_BROKERS];
        assert_eq!(decode_brokers(&file[..n], &mut out), MAX_BROKERS);
        for (a, b) in t.iter().zip(&out) {
            assert!(same(a, b));
        }
        // Record 0 layout: flags, transport, auth, pad, port, then the text fields.
        assert_eq!(&file[8..14], &[3, 0, 0, 0, 0xE8, 0x03]);
        assert_eq!(&file[8 + 6..8 + 11], b"h.exa");
        assert_eq!(&file[8 + 358..8 + 360], &[0, 0]);
        file.zeroize();
    }

    #[test]
    fn brokers_encode_partial_and_short_buffers() {
        let t = [sample_broker(0), sample_broker(1)];
        let mut file = [0u8; BROKERS_HEADER_LEN + BROKER_REC_LEN + 10];
        assert_eq!(
            encode_brokers(&t, &mut file),
            BROKERS_HEADER_LEN + BROKER_REC_LEN
        );
        assert_eq!(file[5], 1);
        let mut out = [BrokerCfg::BLANK; MAX_BROKERS];
        assert_eq!(decode_brokers(&file, &mut out), 1);
        assert_eq!(encode_brokers(&t, &mut [0u8; 7]), 0);
        let mut hdr = [0u8; 8];
        assert_eq!(encode_brokers(&t, &mut hdr), 8);
        assert_eq!(hdr[5], 0);
        assert_eq!(encode_brokers(&[], &mut hdr), 8);
        // More records than slots are cut.
        let many = [BrokerCfg::BLANK; MAX_BROKERS + 2];
        let mut big = [0u8; BROKERS_FILE_MAX + 2 * BROKER_REC_LEN];
        assert_eq!(encode_brokers(&many, &mut big), BROKERS_FILE_MAX);
    }

    #[test]
    fn brokers_decode_rejects_bad_headers() {
        let t = [sample_broker(2)];
        let mut file = [0u8; BROKERS_HEADER_LEN + BROKER_REC_LEN];
        assert_eq!(encode_brokers(&t, &mut file), file.len());
        let mut out = [BrokerCfg::BLANK; MAX_BROKERS];
        assert_eq!(decode_brokers(&file, &mut out), 1);
        let mut bad = file;
        bad[0] = b'X';
        assert_eq!(decode_brokers(&bad, &mut out), 0);
        for v in [0u8, 2, 255] {
            let mut bad = file;
            bad[4] = v;
            assert_eq!(decode_brokers(&bad, &mut out), 0, "version {v}");
        }
        assert_eq!(decode_brokers(&[], &mut out), 0);
        assert_eq!(decode_brokers(&file[..7], &mut out), 0);
        // Header only, or a record cut short: no complete record.
        assert_eq!(decode_brokers(&file[..8], &mut out), 0);
        assert_eq!(decode_brokers(&file[..file.len() - 1], &mut out), 0);
        // A count above what the file holds or the slots hold is cut.
        let mut cnt = file;
        cnt[5] = 200;
        assert_eq!(decode_brokers(&cnt, &mut out), 1);
        let mut full = [0u8; BROKERS_FILE_MAX];
        let all = [BrokerCfg::BLANK; MAX_BROKERS];
        encode_brokers(&all, &mut full);
        full[5] = 200;
        assert_eq!(decode_brokers(&full, &mut out), MAX_BROKERS);
    }

    #[test]
    fn brokers_decode_disables_unknown_modes() {
        let mut t = [sample_broker(0)];
        t[0].enabled = true;
        let mut file = [0u8; BROKERS_HEADER_LEN + BROKER_REC_LEN];
        encode_brokers(&t, &mut file);
        file[8 + 1] = 9;
        let mut out = [BrokerCfg::BLANK; MAX_BROKERS];
        assert_eq!(decode_brokers(&file, &mut out), 1);
        assert!(!out[0].enabled);
        assert_eq!(
            (out[0].transport, out[0].auth),
            (Transport::Tcp, Auth::None)
        );
        assert_eq!(Transport::from_u8(4), None);
        assert_eq!(Auth::from_u8(3), None);
    }

    #[test]
    fn broker_debug_redacts_user_and_password() {
        let mut b = sample_broker(1);
        b.user[..7].copy_from_slice(b"userVal");
        b.password[..7].copy_from_slice(b"passVal");
        let s = std::format!("{b:?}");
        assert!(s.contains("h.exa") && s.contains("aud"));
        assert!(!s.contains("userVal") && !s.contains("passVal"));
        let mut c = UplinkCommon::BLANK;
        c.wifi_psk[..6].copy_from_slice(b"pskVal");
        c.wifi_ssid[..4].copy_from_slice(b"lab1");
        let s = std::format!("{c:?}");
        assert!(s.contains("lab1") && !s.contains("pskVal"));
    }

    #[test]
    fn broker_zeroize_clears_secrets() {
        let mut b = sample_broker(1);
        b.zeroize();
        assert!(
            b.host
                .iter()
                .chain(&b.user)
                .chain(&b.password)
                .all(|&x| x == 0)
        );
        assert_eq!(b.port, 0);
    }

    #[test]
    fn broker0_takes_the_creds_and_maps_the_tls_byte() {
        let mut c = ObserverCreds::defaults();
        c.mqtt_host[..4].copy_from_slice(b"host");
        c.mqtt_user[..2].copy_from_slice(b"us");
        c.mqtt_password[..2].copy_from_slice(b"pw");
        let mut ext = sample_broker(5);
        ext.enabled = true;
        ext.transport = Transport::Tcp;
        let want = |tls: u8, ext_t: Transport| {
            let mut c = c.clone();
            c.mqtt_tls = tls;
            let mut e = ext.clone();
            e.transport = ext_t;
            let b = broker0_from_creds(&c, &e);
            (b.transport, b.verify_ca)
        };
        assert_eq!(want(0, Transport::Tcp), (Transport::Tcp, false));
        assert_eq!(want(1, Transport::Tcp), (Transport::Tls, false));
        assert_eq!(want(2, Transport::Tcp), (Transport::Tls, true));
        assert_eq!(want(7, Transport::Tcp), (Transport::Tls, false));
        assert_eq!(want(0, Transport::Ws), (Transport::Ws, false));
        assert_eq!(want(1, Transport::Wss), (Transport::Wss, false));
        assert_eq!(want(2, Transport::Ws), (Transport::Wss, true));
        assert_eq!(want(2, Transport::Tls), (Transport::Tls, true));
        let b = broker0_from_creds(&c, &ext);
        assert_eq!((b.host_str(), b.port), ("host", 8883));
        assert_eq!(ObserverCreds::field_str(&b.user), "us");
        assert_eq!(ObserverCreds::field_str(&b.password), "pw");
        // Everything else is the extension record's.
        assert!(b.enabled);
        assert_eq!(
            (b.auth, b.audience_str(), b.ws_path_str()),
            (ext.auth, "aud", "/mqt")
        );
    }

    #[test]
    fn brokers_header_kinds() {
        let mut h = brokers_header(2);
        assert_eq!(brokers_header_kind(&h), BrokersHeader::Records(2));
        h[5] = 99;
        assert_eq!(brokers_header_kind(&h), BrokersHeader::Records(MAX_BROKERS));
        h[4] = 2;
        assert_eq!(brokers_header_kind(&h), BrokersHeader::UnknownVersion(2));
        h[4] = 0;
        assert_eq!(brokers_header_kind(&h), BrokersHeader::UnknownVersion(0));
        h[0] = b'X';
        assert_eq!(brokers_header_kind(&h), BrokersHeader::Foreign);
        assert_eq!(brokers_header_kind(&[]), BrokersHeader::Foreign);
        assert_eq!(
            brokers_header_kind(b"EMUB\x01\x01\0"),
            BrokersHeader::Foreign
        );
    }

    #[test]
    fn token_time_window() {
        let build = 1_790_000_000;
        assert!(!token_time_ok(0, build));
        assert!(!token_time_ok(TOKEN_MIN_IAT - 1, build));
        assert!(token_time_ok(TOKEN_MIN_IAT, build));
        let top = build + TOKEN_MAX_AHEAD_SECS;
        assert!(token_time_ok(top, build));
        assert!(!token_time_ok(top + 1, build));
        assert!(!token_time_ok(u32::MAX, build));
        // A build near the end of u32 saturates instead of wrapping.
        assert!(token_time_ok(u32::MAX, u32::MAX - 5));
        // The signing ceiling alone has no floor.
        assert!(below_sign_ceiling(0, build));
        assert!(below_sign_ceiling(top, build));
        assert!(!below_sign_ceiling(top + 1, build));
    }

    #[test]
    fn network_time_trust_for_signing() {
        let build = 1_790_000_000;
        let t = 1_795_000_000;
        let never = || -> bool { panic!("not asked") };
        // No trusted time: any plausible reading.
        assert!(net_time_signable(t, build, None, never));
        // Outside the token window: never, corroborated or not.
        assert!(!net_time_signable(TOKEN_MIN_IAT - 1, build, None, never));
        let far = build + TOKEN_MAX_AHEAD_SECS + 1;
        assert!(!net_time_signable(far, build, None, never));
        assert!(!net_time_signable(far, build, Some(far), never));
        // Within a day of the trusted time, either way.
        let day = NET_STEP_TRUST_SECS;
        assert!(net_time_signable(t, build, Some(t - day), never));
        assert!(net_time_signable(t, build, Some(t + day), never));
        // Further: only when corroborated.
        assert!(!net_time_signable(t, build, Some(t - day - 1), || false));
        assert!(net_time_signable(t, build, Some(t - day - 1), || true));
        assert!(!net_time_signable(t, build, Some(t + day + 1), || false));
    }

    #[test]
    fn a_token_is_exposed_unless_tls_checks_the_broker() {
        let mut b = BrokerCfg::BLANK;
        b.auth = Auth::Token;
        for (t, verify, exposed) in [
            (Transport::Tcp, false, true),
            (Transport::Tcp, true, true),
            (Transport::Ws, true, true),
            (Transport::Tls, false, true),
            (Transport::Wss, false, true),
            (Transport::Tls, true, false),
            (Transport::Wss, true, false),
        ] {
            b.transport = t;
            b.verify_ca = verify;
            assert_eq!(b.token_exposed(), exposed, "{t:?} {verify}");
        }
        b.auth = Auth::Password;
        b.transport = Transport::Tcp;
        assert!(!b.token_exposed());
    }

    #[test]
    fn targets_all_covers_every_slot() {
        assert_eq!(TARGETS_ALL, 0x3F);
        assert_eq!(SlotState::default(), SlotState::Disabled);
        assert_eq!(UplinkNews::default().connected, 0);
    }
}
