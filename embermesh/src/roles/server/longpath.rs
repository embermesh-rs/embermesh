//! Test helpers: requests that arrived over a long flood path.

use std::vec::Vec;

use meshcore::consts::{MAX_TRANS_UNIT, PH_ROUTE_MASK, ROUTE_TYPE_DIRECT, ROUTE_TYPE_FLOOD};
use meshcore::mesh::max_reply_len;
use meshcore::packet::Packet;

/// Hash size, hops and the most bytes a reply may then have: a zero-hop flood, and the longest
/// paths of each hash size.
pub(crate) const PATHS: [(u8, u8, usize); 4] = [(1, 0, 161), (1, 63, 98), (3, 21, 98), (2, 32, 97)];

/// The most bytes the reply to a direct request may have: two fewer with the `crypto-v2` feature.
pub(crate) fn direct_max() -> usize {
    let mut p = Packet::new();
    p.header = ROUTE_TYPE_DIRECT;
    max_reply_len(&p)
}

/// `frame` as it arrives by flood after `hops` repeaters with `hash_size`-byte hashes.
pub(crate) fn as_flood(frame: &[u8], hash_size: u8, hops: u8) -> Vec<u8> {
    let mut p = Packet::new();
    p.read_from(frame).expect("valid frame");
    p.header = (p.header & !PH_ROUTE_MASK) | ROUTE_TYPE_FLOOD;
    p.path_len = ((hash_size - 1) << 6) | hops;
    p.path.fill(0x55);
    let mut buf = [0u8; MAX_TRANS_UNIT];
    let n = p.write_to(&mut buf);
    buf[..n].to_vec()
}

#[test]
fn the_limits_of_the_paths_are_the_meshs() {
    for (hash_size, hops, max) in PATHS {
        let mut p = Packet::new();
        p.header = ROUTE_TYPE_FLOOD;
        p.path_len = ((hash_size - 1) << 6) | hops;
        assert_eq!(max_reply_len(&p), max);
    }
}
