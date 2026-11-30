//! The observer's own advert (ZephCore `ObserverMesh::publishSelfAdvert`).
//!
//! The observer never transmits. Once per broker connection it publishes a signed zero-hop
//! advert frame of itself to the packets topic, so a map that reads the feed can place it.
//! The frame is built exactly as ZephCore builds it, signature included.

use meshcore::consts::{PAYLOAD_TYPE_ADVERT, PH_TYPE_SHIFT, PUB_KEY_SIZE, ROUTE_TYPE_DIRECT};
use meshcore::identity::LocalIdentity;

/// Size of ZephCore's frame buffer.
pub const SELF_ADVERT_MAX: usize = 192;
/// App data flags: chat node, has location, has name.
pub const SELF_ADVERT_FLAGS: u8 = 0x01 | 0x10 | 0x80;

const PUBKEY_AT: usize = 2;
const TS_AT: usize = PUBKEY_AT + PUB_KEY_SIZE;
const SIG_AT: usize = TS_AT + 4;
const APPDATA_AT: usize = SIG_AT + 64;
const NAME_AT: usize = APPDATA_AT + 9;
/// The app data ZephCore signs fits its 128-byte bound: flags, position, name and NUL.
const APPDATA_MAX: usize = SELF_ADVERT_MAX - APPDATA_AT;

/// Builds the frame into `out` and returns its length: header (DIRECT, ADVERT), path length 0,
/// public key, `ts` (LE), signature, flags `0x91`, `lat_e6` and `lon_e6` (LE), `name` and a
/// NUL. The signature covers public key, timestamp and app data (the NUL included). A name too
/// long for the buffer is cut, as ZephCore does (names are at most 31 bytes, so it never is).
pub fn build_self_advert(
    id: &LocalIdentity,
    ts: u32,
    lat_e6: i32,
    lon_e6: i32,
    name: &[u8],
    out: &mut [u8; SELF_ADVERT_MAX],
) -> usize {
    out[0] = (PAYLOAD_TYPE_ADVERT << PH_TYPE_SHIFT) | ROUTE_TYPE_DIRECT;
    out[1] = 0;
    out[PUBKEY_AT..TS_AT].copy_from_slice(&id.identity().pub_key);
    out[TS_AT..SIG_AT].copy_from_slice(&ts.to_le_bytes());
    out[SIG_AT..APPDATA_AT].fill(0);
    out[APPDATA_AT] = SELF_ADVERT_FLAGS;
    out[APPDATA_AT + 1..APPDATA_AT + 5].copy_from_slice(&lat_e6.to_le_bytes());
    out[APPDATA_AT + 5..NAME_AT].copy_from_slice(&lon_e6.to_le_bytes());
    // `if (name_len >= sizeof(raw) - pos - 1) name_len = sizeof(raw) - pos - 2;`
    let mut name_len = name.len();
    if name_len >= SELF_ADVERT_MAX - NAME_AT - 1 {
        name_len = SELF_ADVERT_MAX - NAME_AT - 2;
    }
    out[NAME_AT..NAME_AT + name_len].copy_from_slice(&name[..name_len]);
    let len = NAME_AT + name_len + 1;
    out[len - 1] = 0;

    let mut msg = [0u8; PUB_KEY_SIZE + 4 + APPDATA_MAX];
    let app = len - APPDATA_AT;
    msg[..PUB_KEY_SIZE + 4].copy_from_slice(&out[PUBKEY_AT..SIG_AT]);
    msg[PUB_KEY_SIZE + 4..PUB_KEY_SIZE + 4 + app].copy_from_slice(&out[APPDATA_AT..len]);
    let sig = id.sign(&msg[..PUB_KEY_SIZE + 4 + app]);
    out[SIG_AT..APPDATA_AT].copy_from_slice(&sig);
    len
}

/// Whether the self-advert is published: a position is set (either coordinate nonzero) and
/// the name is not still the generated `Observer-XXXXXXXX` (any name starting `Observer-`).
pub fn self_advert_wanted(lat_e6: i32, lon_e6: i32, name: &[u8]) -> bool {
    (lat_e6 != 0 || lon_e6 != 0) && !name.starts_with(b"Observer-")
}
