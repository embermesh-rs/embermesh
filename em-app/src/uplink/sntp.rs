//! SNTP request and response codec (RFC 4330, client mode, 48-byte packets).
//!
//! Server bytes are untrusted: [`sntp_parse`] reads only the fixed 48-byte header, checks
//! the mode, the leap indicator, the stratum, that the originate timestamp echoes the
//! request byte for byte, and that the time is plausible, and never panics.
//!
//! The request carries 32 random bits in the fraction of its transmit timestamp, which the
//! server must echo. An off-path attacker who cannot see the request has to guess them to
//! get a forged answer accepted.

use crate::clock;

/// Seconds from the NTP epoch (1900) to the Unix epoch (1970).
const NTP_UNIX_OFFSET: u32 = 2_208_988_800;
/// Size of an SNTP packet without extensions.
pub const SNTP_LEN: usize = 48;
/// The earliest time accepted from a server: the same floor as the retained clock
/// ([`clock::MIN_VALID_TIME`]); anything earlier is a server that has not set its own
/// clock.
pub const MIN_VALID_TIME: u32 = clock::MIN_VALID_TIME;

const ORIGINATE_AT: usize = 24;
const TRANSMIT_AT: usize = 40;
const MODE_CLIENT: u8 = 3;
const MODE_SERVER: u8 = 4;
const VERSION: u8 = 4;
const LEAP_ALARM: u8 = 3;

/// Writes a client request into `out`: `transmit_secs` (Unix seconds; NTP seconds wrap in
/// 2036 and the low 32 bits go on the wire) and `nonce` as the fraction of the transmit
/// timestamp. `nonce` must come from the tested RNG, fresh for every request.
///
/// Returns the 8 timestamp bytes the server has to echo as its originate timestamp; pass
/// them to [`sntp_parse`].
pub fn sntp_request(out: &mut [u8; 48], transmit_secs: u32, nonce: u32) -> [u8; 8] {
    out.fill(0);
    // LI 0, version 4, mode 3 (client).
    out[0] = (VERSION << 3) | MODE_CLIENT;
    let mut stamp = [0u8; 8];
    stamp[..4].copy_from_slice(&transmit_secs.wrapping_add(NTP_UNIX_OFFSET).to_be_bytes());
    stamp[4..].copy_from_slice(&nonce.to_be_bytes());
    out[TRANSMIT_AT..TRANSMIT_AT + 8].copy_from_slice(&stamp);
    stamp
}

/// Checks a server response and returns the server's transmit time in Unix seconds
/// (fraction dropped). The checks: at least 48 bytes, mode 4, leap indicator not 3,
/// stratum 1 to 15, originate timestamp equal to `expected_origin` (from
/// [`sntp_request`]), and a time from [`MIN_VALID_TIME`] to
/// [`clock::max_valid`]`(build_epoch)` (20 years after the firmware build). `None` if any
/// check fails.
pub fn sntp_parse(resp: &[u8], expected_origin: &[u8; 8], build_epoch: u32) -> Option<u32> {
    let resp = resp.get(..SNTP_LEN)?;
    let mode = resp[0] & 0x07;
    let leap = resp[0] >> 6;
    let stratum = resp[1];
    if mode != MODE_SERVER || leap == LEAP_ALARM || !(1..=15).contains(&stratum) {
        return None;
    }
    if resp[ORIGINATE_AT..ORIGINATE_AT + 8] != expected_origin[..] {
        return None;
    }
    let ntp = u32::from_be_bytes([
        resp[TRANSMIT_AT],
        resp[TRANSMIT_AT + 1],
        resp[TRANSMIT_AT + 2],
        resp[TRANSMIT_AT + 3],
    ]);
    // Era 0 (to 2036) subtracts directly; in era 1 the 32-bit NTP seconds have wrapped and
    // the wrapping subtraction lands on the right Unix second up to 2106.
    let unix = ntp.wrapping_sub(NTP_UNIX_OFFSET);
    (MIN_VALID_TIME..=clock::max_valid(build_epoch))
        .contains(&unix)
        .then_some(unix)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u32 = 1_796_000_000; // 2026-11
    const BUILD: u32 = 1_795_000_000;
    const NONCE: u32 = 0xA5C3_0F96;

    fn request(sent: u32) -> [u8; 8] {
        let mut out = [0u8; 48];
        sntp_request(&mut out, sent, NONCE)
    }

    fn reply(origin: &[u8; 8], server_unix: u32) -> [u8; 48] {
        let mut r = [0u8; 48];
        r[0] = 0x24; // LI 0, VN 4, mode 4
        r[1] = 2;
        r[ORIGINATE_AT..ORIGINATE_AT + 8].copy_from_slice(origin);
        r[TRANSMIT_AT..TRANSMIT_AT + 4]
            .copy_from_slice(&server_unix.wrapping_add(NTP_UNIX_OFFSET).to_be_bytes());
        r[TRANSMIT_AT + 4] = 0xFF; // a fraction, ignored
        r
    }

    #[test]
    fn request_layout() {
        let mut out = [0xAAu8; 48];
        let o = sntp_request(&mut out, 0, 0x0102_0304);
        assert_eq!(out[0], 0x23);
        assert!(out[1..40].iter().all(|&b| b == 0));
        // Unix 0 is NTP 2208988800 = 0x83AA7E80; the nonce is the fraction.
        assert_eq!(&out[40..48], &[0x83, 0xAA, 0x7E, 0x80, 1, 2, 3, 4]);
        assert_eq!(o, out[40..48]);
        let o = sntp_request(&mut out, NOW, NONCE);
        assert_eq!(&out[40..44], &(NOW + NTP_UNIX_OFFSET).to_be_bytes());
        assert_eq!(&o[4..], &NONCE.to_be_bytes());
    }

    #[test]
    fn accepts_a_good_reply() {
        let o = request(5);
        assert_eq!(sntp_parse(&reply(&o, NOW), &o, BUILD), Some(NOW));
        // Longer input (extension fields) is fine.
        let mut long = [0u8; 68];
        long[..48].copy_from_slice(&reply(&o, NOW));
        assert_eq!(sntp_parse(&long, &o, BUILD), Some(NOW));
        // Version 3 servers answer too; stratum bounds.
        let mut r = reply(&o, NOW);
        r[0] = 0x1C;
        assert_eq!(sntp_parse(&r, &o, BUILD), Some(NOW));
        for s in [1u8, 15] {
            r[1] = s;
            assert_eq!(sntp_parse(&r, &o, BUILD), Some(NOW));
        }
        // Leap indicator 1 and 2 are warnings only.
        r[0] = 0x64;
        assert_eq!(sntp_parse(&r, &o, BUILD), Some(NOW));
    }

    #[test]
    fn rejects_bad_replies() {
        let o = request(77);
        let good = reply(&o, NOW);
        assert_eq!(sntp_parse(&good[..47], &o, BUILD), None);
        assert_eq!(sntp_parse(&[], &o, BUILD), None);
        for mode in [0u8, 1, 2, 3, 5, 6, 7] {
            let mut r = good;
            r[0] = (r[0] & !7) | mode;
            assert_eq!(sntp_parse(&r, &o, BUILD), None, "mode {mode}");
        }
        let mut r = good;
        r[0] |= 0xC0; // LI 3: server not synchronised
        assert_eq!(sntp_parse(&r, &o, BUILD), None);
        for s in [0u8, 16, 255] {
            let mut r = good;
            r[1] = s; // 0 is a kiss-o'-death
            assert_eq!(sntp_parse(&r, &o, BUILD), None, "stratum {s}");
        }
    }

    #[test]
    fn origin_must_echo_the_nonce() {
        let o = request(77);
        // Right seconds, wrong nonce: what an off-path forger who knows the uptime sends.
        let mut forged = o;
        forged[4..].copy_from_slice(&0u32.to_be_bytes());
        assert_eq!(sntp_parse(&reply(&forged, NOW), &o, BUILD), None);
        for i in 0..8 {
            let mut r = reply(&o, NOW);
            r[ORIGINATE_AT + i] ^= 1;
            assert_eq!(sntp_parse(&r, &o, BUILD), None, "byte {i}");
        }
        // Two requests with the same seconds but fresh nonces do not match each other.
        let mut out = [0u8; 48];
        let a = sntp_request(&mut out, 77, 1);
        let b = sntp_request(&mut out, 77, 2);
        assert_eq!(sntp_parse(&reply(&a, NOW), &b, BUILD), None);
    }

    #[test]
    fn plausibility_window() {
        let o = request(1);
        let top = clock::max_valid(BUILD);
        assert_eq!(sntp_parse(&reply(&o, 0), &o, BUILD), None);
        assert_eq!(sntp_parse(&reply(&o, MIN_VALID_TIME - 1), &o, BUILD), None);
        assert_eq!(
            sntp_parse(&reply(&o, MIN_VALID_TIME), &o, BUILD),
            Some(MIN_VALID_TIME)
        );
        assert_eq!(sntp_parse(&reply(&o, top), &o, BUILD), Some(top));
        assert_eq!(sntp_parse(&reply(&o, top + 1), &o, BUILD), None);
        assert_eq!(sntp_parse(&reply(&o, u32::MAX), &o, BUILD), None);
        // A build epoch near the end of u32 saturates instead of wrapping.
        assert_eq!(
            sntp_parse(&reply(&o, u32::MAX), &o, u32::MAX - 5),
            Some(u32::MAX)
        );
    }

    #[test]
    fn era_rollover_2036() {
        // 2036-02-07 06:28:16 UTC is NTP 2^32, era 1 second 0.
        let rollover = 2_085_978_496u32;
        let o = request(1);
        assert_eq!(sntp_parse(&reply(&o, rollover), &o, BUILD), Some(rollover));
        assert_eq!(
            sntp_parse(&reply(&o, rollover - 1), &o, BUILD),
            Some(rollover - 1)
        );
        // A request stamped after the rollover carries the wrapped seconds and round-trips.
        let mut req = [0u8; 48];
        let o = sntp_request(&mut req, rollover + 10, NONCE);
        assert_eq!(&req[40..44], &10u32.to_be_bytes());
        assert_eq!(
            sntp_parse(&reply(&o, rollover + 11), &o, rollover),
            Some(rollover + 11)
        );
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut buf = [0u8; 64];
        let o = request(0);
        let mut accepted = 0;
        for _ in 0..50_000 {
            for b in &mut buf {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *b = x as u8;
            }
            let len = (x >> 40) as usize % 65;
            if sntp_parse(&buf[..len], &o, BUILD).is_some() {
                accepted += 1;
            }
        }
        // Random bytes match the 8-byte origin echo essentially never.
        assert_eq!(accepted, 0);
    }
}
