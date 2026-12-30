//! The meshcoretomqtt JSON the observer publishes (ZephCore `helpers/MeshcoreJson.h`).
//!
//! Byte for byte what `meshcore_build_packet_json` and `meshcore_build_status_json` print, for a
//! node name that is valid UTF-8. The name (`origin`) is escaped as a JSON string and cut at
//! [`ORIGIN_MAX`] bytes, as ZephCore does since 1.19.2; a byte that is not UTF-8 becomes `\u00XX`,
//! and a cut keeps characters whole, where ZephCore copies such bytes and emits invalid JSON. Every
//! other text field is copied as it is, as ZephCore does.
//!
//! The writers follow `snprintf`'s capacity rule: the text must fit in `out.len() - 1` bytes
//! (room for the terminator ZephCore writes), otherwise the result is [`Truncated`] and the
//! caller drops the message rather than publishing a cut one.

use core::fmt::{self, Write};

use crate::cli::util::{gmtime, write_fixed};

/// Most bytes of the escaped node name (ZephCore's 64-byte buffer, less the terminator).
const ORIGIN_MAX: usize = 63;

/// The JSON did not fit the output buffer. `needed` is its full length (what `snprintf`
/// returns), without the terminator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Truncated {
    /// Length of the whole text.
    pub needed: usize,
}

impl fmt::Display for Truncated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON of {} bytes does not fit", self.needed)
    }
}

impl core::error::Error for Truncated {}

/// One received (or self-made) packet (`struct MeshcorePacketJson`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketJson<'a> {
    /// The node name (escaped on output).
    pub origin: &'a [u8],
    /// The public key as upper-case hex (copied as it is).
    pub origin_id: &'a [u8],
    /// UNIX seconds for `timestamp`, `time` and `date`.
    pub epoch: u32,
    /// The raw frame; `len` and `raw` (upper-case hex) come from it.
    pub raw: &'a [u8],
    /// Payload type (`packet_type`).
    pub packet_type: u8,
    /// `route` is `D` when true, `F` otherwise.
    pub route_direct: bool,
    /// Payload length (`payload_len`).
    pub payload_len: usize,
    /// SNR in dB, already truncated to an integer (`(int)getSNR()`).
    pub snr: i32,
    /// RSSI in dBm, truncated.
    pub rssi: i32,
    /// Score times 1000, truncated.
    pub score_x1000: i32,
    /// The packet hash; `None` prints sixteen zeros (the self-advert).
    pub hash: Option<[u8; 8]>,
}

/// The status message (`struct MeshcoreStatusJson`, ZephCore 1.18.3). The observer
/// (`ObserverMesh::buildStatusJson`) has no battery, debug flags or queue and sends 0 for each;
/// it sends its receive airtime and packet counters, and 0 transmit airtime and packets sent as
/// it never transmits. The repeater and room server (`RepeaterMesh::publishUplinkStatus`) fill
/// every counter. `repeat` is `off` for the observer, which never forwards.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StatusJson<'a> {
    /// `online` (the only value the role sends; the network side builds `offline`).
    pub status: &'a str,
    /// UNIX seconds for `timestamp`.
    pub epoch: u32,
    /// The node name (escaped on output).
    pub origin: &'a [u8],
    /// The public key as upper-case hex.
    pub origin_id: &'a [u8],
    /// Frequency, MHz (`%.3f`).
    pub freq: f32,
    /// Bandwidth, kHz (`%.1f`).
    pub bw: f32,
    /// Spreading factor.
    pub sf: u8,
    /// Coding rate.
    pub cr: u8,
    /// The board name.
    pub model: &'a str,
    /// The firmware version.
    pub firmware_version: &'a str,
    /// Battery voltage, mV (0 when unknown).
    pub battery_mv: u16,
    /// Seconds since the role started.
    pub uptime_secs: u32,
    /// The mesh error flags (`_err_flags`).
    pub debug_flags: u32,
    /// Packets waiting to be sent.
    pub queue_len: u32,
    /// Radio noise floor, dBm.
    pub noise_floor: i16,
    /// Seconds spent transmitting.
    pub tx_air_secs: u32,
    /// Seconds spent receiving.
    pub rx_air_secs: u32,
    /// Radio receive errors.
    pub recv_errors: u32,
    /// Frames the radio received with a good CRC.
    pub packets_recv: u32,
    /// Frames the radio sent.
    pub packets_sent: u32,
    /// The node forwards packets (`repeat` is `on`); false for the observer.
    pub repeat: bool,
}

/// `gmtime` of a UNIX time: `(year, month, day, hour, minute, second)`.
pub fn utc_parts(epoch: u32) -> (u16, u8, u8, u8, u8, u8) {
    let u = gmtime(epoch);
    // A u32 time ends in 2106 and the other parts are calendar fields, so every cast fits.
    (
        u.year as u16,
        u.month as u8,
        u.day as u8,
        u.hour as u8,
        u.min as u8,
        (epoch % 60) as u8,
    )
}

/// A bounded writer that keeps counting past the end, as `snprintf` does.
struct Out<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> Out<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    fn bytes(&mut self, b: &[u8]) {
        if let Some(dst) = self.buf.get_mut(self.len..self.len + b.len()) {
            dst.copy_from_slice(b);
        }
        self.len += b.len();
    }

    fn hex(&mut self, b: &[u8]) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        for &x in b {
            self.bytes(&[HEX[usize::from(x >> 4)], HEX[usize::from(x & 15)]]);
        }
    }

    /// The node name as a JSON string body (ZephCore `meshcore_json_escape`): `"` and `\` get a
    /// backslash, control bytes become `\u00XX`. A byte that is not valid UTF-8 is written that
    /// way too, so the result is always valid JSON. It ends before the first character that would
    /// take it past [`ORIGIN_MAX`] bytes.
    fn origin(&mut self, name: &[u8]) {
        let end = self.len + ORIGIN_MAX;
        for chunk in name.utf8_chunks() {
            for c in chunk.valid().chars() {
                let fits = match c {
                    '"' => self.bytes_to(end, b"\\\""),
                    '\\' => self.bytes_to(end, b"\\\\"),
                    '\0'..='\x1f' => self.bytes_to(end, &u_escape(c as u8)),
                    _ => self.bytes_to(end, c.encode_utf8(&mut [0; 4]).as_bytes()),
                };
                if !fits {
                    return;
                }
            }
            for &b in chunk.invalid() {
                if !self.bytes_to(end, &u_escape(b)) {
                    return;
                }
            }
        }
    }

    /// Writes `b` unless the text would then be longer than `end`; false if so.
    fn bytes_to(&mut self, end: usize, b: &[u8]) -> bool {
        let fits = self.len + b.len() <= end;
        if fits {
            self.bytes(b);
        }
        fits
    }

    fn finish(self) -> Result<usize, Truncated> {
        if self.len < self.buf.len() {
            Ok(self.len)
        } else {
            Err(Truncated { needed: self.len })
        }
    }
}

/// `\u00XX` for byte `c`.
fn u_escape(c: u8) -> [u8; 6] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    [
        b'\\',
        b'u',
        b'0',
        b'0',
        HEX[usize::from(c >> 4)],
        HEX[usize::from(c & 15)],
    ]
}

impl Write for Out<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.bytes(s.as_bytes());
        Ok(())
    }
}

/// `"%04d-%02d-%02dT%02d:%02d:%02d.000000"`.
fn write_timestamp(o: &mut Out<'_>, epoch: u32) {
    let (y, mo, d, h, mi, s) = utc_parts(epoch);
    let _ = write!(o, "{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.000000");
}

/// Writes the packet JSON into `out` (`meshcore_build_packet_json`).
///
/// # Errors
///
/// [`Truncated`] when the text needs `out.len()` bytes or more.
pub fn write_packet_json(out: &mut [u8], p: &PacketJson<'_>) -> Result<usize, Truncated> {
    let mut o = Out::new(out);
    let (y, mo, d, h, mi, s) = utc_parts(p.epoch);
    o.bytes(b"{\"type\":\"PACKET\",\"origin\":\"");
    o.origin(p.origin);
    o.bytes(b"\",\"origin_id\":\"");
    o.bytes(p.origin_id);
    o.bytes(b"\",\"timestamp\":\"");
    write_timestamp(&mut o, p.epoch);
    let _ = write!(
        o,
        "\",\"direction\":\"rx\",\"time\":\"{h:02}:{mi:02}:{s:02}\",\"date\":\"{d}/{mo}/{y:04}\",\
         \"len\":\"{}\",\"packet_type\":\"{}\",\"route\":\"{}\",\"payload_len\":\"{}\",\"raw\":\"",
        p.raw.len(),
        p.packet_type,
        if p.route_direct { "D" } else { "F" },
        p.payload_len,
    );
    o.hex(p.raw);
    let _ = write!(
        o,
        "\",\"SNR\":\"{}\",\"RSSI\":\"{}\",\"score\":\"{}\",\"hash\":\"",
        p.snr, p.rssi, p.score_x1000
    );
    match &p.hash {
        Some(hash) => o.hex(hash),
        None => o.bytes(b"0000000000000000"),
    }
    o.bytes(b"\"}");
    o.finish()
}

/// Writes the status JSON into `out` (`meshcore_build_status_json`).
///
/// # Errors
///
/// [`Truncated`] when the text needs `out.len()` bytes or more.
pub fn write_status_json(out: &mut [u8], s: &StatusJson<'_>) -> Result<usize, Truncated> {
    let mut o = Out::new(out);
    o.bytes(b"{\"status\":\"");
    o.bytes(s.status.as_bytes());
    o.bytes(b"\",\"timestamp\":\"");
    write_timestamp(&mut o, s.epoch);
    o.bytes(b"\",\"origin\":\"");
    o.origin(s.origin);
    o.bytes(b"\",\"origin_id\":\"");
    o.bytes(s.origin_id);
    o.bytes(b"\",\"radio\":\"");
    let _ = write_fixed(&mut o, f64::from(s.freq), 3);
    o.bytes(b",");
    let _ = write_fixed(&mut o, f64::from(s.bw), 1);
    let _ = write!(o, ",{},{}", s.sf, s.cr);
    o.bytes(b"\",\"model\":\"");
    o.bytes(s.model.as_bytes());
    o.bytes(b"\",\"firmware_version\":\"");
    o.bytes(s.firmware_version.as_bytes());
    let _ = write!(
        o,
        "\",\"client_version\":\"zephcoretomqtt/1.1\",\"repeat\":\"{}\",\"stats\":{{\
         \"battery_mv\":{},\"uptime_secs\":{},\"debug_flags\":{},\"queue_len\":{},\
         \"noise_floor\":{},\"tx_air_secs\":{},\"rx_air_secs\":{},\"recv_errors\":{},\
         \"packets_recv\":{},\"packets_sent\":{}}}}}",
        if s.repeat { "on" } else { "off" },
        s.battery_mv,
        s.uptime_secs,
        s.debug_flags,
        s.queue_len,
        s.noise_floor,
        s.tx_air_secs,
        s.rx_air_secs,
        s.recv_errors,
        s.packets_recv,
        s.packets_sent
    );
    o.finish()
}
