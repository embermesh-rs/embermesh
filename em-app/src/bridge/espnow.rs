//! The radio-independent half of the ESP-NOW bridge transport: what happens to one received frame
//! and to one outgoing packet. The firmware's ESP-NOW task (`fw-esp`) owns the radio and calls
//! these, so the byte handling is tested on the host.
//!
//! A frame is upstream's: the magic, then the Fletcher-16 of the packet and the packet, XORed with
//! the shared secret (`meshcore::bridge::encode_espnow`). Frames are broadcast and nothing
//! authenticates them: anyone on the channel can send one, and other ESP-NOW users on the same
//! channel are heard too. A frame that does not decode is dropped without a count, since foreign
//! traffic is normal.

use meshcore::bridge::{ESPNOW_MAX_FRAME, decode_espnow, encode_espnow};

use super::BridgeChannels;

/// What became of one received frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxOutcome {
    /// A mesh packet, queued for the mesh (the wake callback ran).
    Queued,
    /// Not one of ours: too short, longer than [`ESPNOW_MAX_FRAME`], a wrong magic, a bad
    /// checksum (a different secret) or an empty packet.
    Foreign,
    /// A good packet that was dropped and counted: the inbound queue was full.
    Dropped,
}

/// Handles one received ESP-NOW frame: decodes it with `secret` and queues the packet for the mesh,
/// calling `wake`. Frames longer than [`ESPNOW_MAX_FRAME`] are refused, although the radio
/// (ESP-NOW v2) delivers up to 1470 bytes.
pub fn receive_frame(
    chans: &BridgeChannels,
    frame: &[u8],
    secret: &[u8],
    wake: impl FnOnce(),
) -> RxOutcome {
    let mut scratch = [0u8; ESPNOW_MAX_FRAME];
    match decode_espnow(frame, secret, &mut scratch) {
        Some(raw) if !raw.is_empty() => {
            if chans.push_inbound(raw, wake) {
                RxOutcome::Queued
            } else {
                RxOutcome::Dropped
            }
        }
        _ => RxOutcome::Foreign,
    }
}

/// Encodes one outgoing packet into `out` with `secret`; the frame length. `None` (counted as a
/// dropped packet) for a packet longer than `meshcore::bridge::ESPNOW_MAX_PAYLOAD`, which no
/// frame holds. Upstream overflows its buffer there instead.
pub fn encode_frame(
    chans: &BridgeChannels,
    raw: &[u8],
    secret: &[u8],
    out: &mut [u8; ESPNOW_MAX_FRAME],
) -> Option<usize> {
    let n = encode_espnow(raw, secret, out);
    if n.is_none() {
        chans.count_tx_drop();
    }
    n
}

#[cfg(test)]
mod tests {
    use std::boxed::Box;
    use std::vec::Vec;

    use embermesh::bridge::{BridgePort, MAX_BRIDGE_RAW};
    use meshcore::bridge::ESPNOW_MAX_PAYLOAD;

    use super::super::{ChannelPort, QUEUE_DEPTH};
    use super::*;

    const SECRET: &[u8] = b"LVSITANOS";

    fn chans() -> &'static BridgeChannels {
        Box::leak(Box::new(BridgeChannels::new()))
    }

    fn pkt(seed: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| seed.wrapping_add(i as u8)).collect()
    }

    fn frame(raw: &[u8], secret: &[u8]) -> Vec<u8> {
        let mut out = [0u8; ESPNOW_MAX_FRAME];
        let n = encode_espnow(raw, secret, &mut out).unwrap();
        out[..n].to_vec()
    }

    #[test]
    fn round_trip_queues_and_wakes() {
        let c = chans();
        for len in [1, 64, ESPNOW_MAX_PAYLOAD] {
            let raw = pkt(len as u8, len);
            let mut out = [0u8; ESPNOW_MAX_FRAME];
            let n = encode_frame(c, &raw, SECRET, &mut out).unwrap();
            let mut woke = false;
            assert_eq!(
                receive_frame(c, &out[..n], SECRET, || woke = true),
                RxOutcome::Queued
            );
            assert!(woke);
            let mut got = [0u8; MAX_BRIDGE_RAW];
            let m = ChannelPort::new(c).recv(&mut got).unwrap();
            assert_eq!(&got[..m], &raw[..]);
        }
        assert_eq!((c.tx_dropped(), c.rx_dropped()), (0, 0));
    }

    #[test]
    fn oversize_packet_is_dropped_and_counted() {
        let c = chans();
        let mut out = [0u8; ESPNOW_MAX_FRAME];
        assert_eq!(
            encode_frame(c, &pkt(0, ESPNOW_MAX_PAYLOAD + 1), SECRET, &mut out),
            None
        );
        assert_eq!(c.tx_dropped(), 1);
    }

    #[test]
    fn foreign_frames_are_ignored_without_a_count() {
        let c = chans();
        let good = frame(&pkt(1, 20), SECRET);
        let mut corrupt = good.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 1;
        let mut long = good.clone();
        long.resize(ESPNOW_MAX_FRAME + 1, 0);
        let other_secret = frame(&pkt(1, 20), b"other");
        let no_secret = frame(&pkt(1, 20), b"");
        for f in [
            &[][..],
            &good[..3],
            &corrupt[..],
            &long[..],
            &other_secret[..],
            &no_secret[..],
            &[0x12; 40][..],
        ] {
            let mut woke = false;
            assert_eq!(
                receive_frame(c, f, SECRET, || woke = true),
                RxOutcome::Foreign
            );
            assert!(!woke);
        }
        // An empty packet decodes but is not a packet.
        assert_eq!(
            receive_frame(c, &frame(&[], SECRET), SECRET, || {}),
            RxOutcome::Foreign
        );
        assert_eq!(c.rx_dropped(), 0);
        let mut got = [0u8; MAX_BRIDGE_RAW];
        assert!(ChannelPort::new(c).recv(&mut got).is_none());
    }

    #[test]
    fn empty_secret_means_no_xor() {
        let c = chans();
        let raw = pkt(7, 30);
        let mut out = [0u8; ESPNOW_MAX_FRAME];
        let n = encode_frame(c, &raw, b"", &mut out).unwrap();
        assert_eq!(&out[4..n], &raw[..]);
        assert_eq!(receive_frame(c, &out[..n], b"", || {}), RxOutcome::Queued);
    }

    #[test]
    fn full_queue_drops_and_counts() {
        let c = chans();
        let f = frame(&pkt(2, 10), SECRET);
        for _ in 0..QUEUE_DEPTH {
            assert_eq!(receive_frame(c, &f, SECRET, || {}), RxOutcome::Queued);
        }
        assert_eq!(receive_frame(c, &f, SECRET, || {}), RxOutcome::Dropped);
        assert_eq!(c.rx_dropped(), 1);
    }
}
