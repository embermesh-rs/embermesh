//! Uplink types shared by the observer role and the network side: the credential file,
//! the TLS mode, the published topics and the port the role talks to.
//!
//! Pure data and one trait; no I/O. The credential file is the raw `struct ObserverCreds`
//! that ZephCore writes to `/repeater/obs_creds`, so a node can move between the two
//! firmwares without losing its WiFi and broker settings.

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

/// What the network side needs to run a session.
#[derive(Clone, Debug, Zeroize)]
pub struct UplinkConfig {
    /// The credentials.
    pub creds: ObserverCreds,
    /// `meshcore/{iata|XXX}/{PUBKEY64}/packets`.
    pub packets_topic: HString<TOPIC_MAX>,
    /// `meshcore/{iata|XXX}/{PUBKEY64}/status`.
    pub status_topic: HString<TOPIC_MAX>,
    /// The MQTT client id: the node name when the configuration was built.
    pub client_id: HString<32>,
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

/// News from the network side since the last call to [`UplinkPort::take_news`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UplinkNews {
    /// A broker session came up.
    pub connected: bool,
    /// A new time reading, if any.
    pub sntp: Option<SntpSample>,
}

/// The role's view of the network. Synchronous and non-blocking.
pub trait UplinkPort {
    /// Applies a new configuration; `reconnect` says what to tear down.
    fn configure(&mut self, cfg: &UplinkConfig, reconnect: Reconnect);
    /// Sets the broker CA (PEM) for the next connect; empty clears it.
    fn set_ca(&mut self, pem: &[u8]);
    /// Queues a QoS 0, not retained message. `false` means it was dropped.
    fn publish(&mut self, topic: TopicKind, payload: &[u8]) -> bool;
    /// The current link state.
    fn link(&self) -> LinkState;
    /// Takes the news since the last call.
    fn take_news(&mut self) -> UplinkNews;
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
        let cfg = UplinkConfig {
            creds: c,
            packets_topic: HString::new(),
            status_topic: HString::new(),
            client_id: HString::new(),
        };
        assert!(!std::format!("{cfg:?}").contains("passVal"));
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
}
