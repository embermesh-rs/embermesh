//! The answer to a request for a repeater's or room server's owner info
//! (`REQ_TYPE_GET_OWNER_INFO`).

use meshcore::consts::{
    CIPHER_BLOCK_SIZE, CIPHER_MAC_SIZE, MAX_PACKET_PAYLOAD, PATH_COUNT_MASK, PATH_SIZE_SHIFT,
};
use meshcore::mesh::MAX_COMBINED_PATH;

use crate::prefs::{NodePrefs, cstr_bytes};
use crate::version::device_info_text;

/// The most bytes a reply to a request can have; the mesh sends no longer one. A flood request is
/// answered in a path return, which carries the request's path (of the encoded length `path_len`)
/// too.
fn reply_max(is_flood: bool, path_len: u8) -> usize {
    if is_flood {
        // The limit of `MeshCtx::create_path_return`.
        let hops = usize::from(path_len & PATH_COUNT_MASK);
        let path = hops * (usize::from(path_len >> PATH_SIZE_SHIFT) + 1);
        MAX_COMBINED_PATH.saturating_sub(path + 5)
    } else {
        // The limit of `MeshCtx::create_datagram`.
        MAX_PACKET_PAYLOAD - CIPHER_MAC_SIZE - (CIPHER_BLOCK_SIZE - 1)
    }
}

/// Writes `<version>\n<node name>\n<owner info>` into `reply[4..]`, after the request's timestamp,
/// and returns the reply's length.
///
/// When the reply is too long to be sent, a pre-release leaves out the name in front of its
/// version ([`device_info_text`]), so it answers wherever the final does. A final's text has no
/// shorter form: its reply stays as it is, and is not sent.
pub(crate) fn owner_info_reply(
    version: &str,
    prefs: &NodePrefs,
    is_flood: bool,
    path_len: u8,
    reply: &mut [u8; MAX_PACKET_PAYLOAD],
) -> usize {
    let (name, owner) = (cstr_bytes(&prefs.node_name), cstr_bytes(&prefs.owner_info));
    let len = 4 + version.len() + 1 + name.len() + 1 + owner.len();
    let version = if len > reply_max(is_flood, path_len) {
        device_info_text(version)
    } else {
        version
    };
    let mut n = 4;
    for part in [version.as_bytes(), b"\n", name, b"\n", owner] {
        let room = MAX_PACKET_PAYLOAD - n;
        let k = part.len().min(room);
        reply[n..n + k].copy_from_slice(&part[..k]);
        n += k;
    }
    n
}

/// Both limits of the reply, for the tests of the two roles: the firmware version, the hops of the
/// flood request (`None` for a direct one), the length of node name and owner info together, and
/// the version in the answer (`None`: no answer).
#[cfg(test)]
pub(crate) const LIMITS: [(&str, Option<usize>, usize, Option<&str>); 24] = {
    const FINAL: &str = "EmberMesh v1.19.0.1";
    const RC8: &str = "EmberMesh v1.19.0.1-rc.8";
    const RC99: &str = "EmberMesh v1.19.0.1-rc.99";
    const RC8_SHORT: Option<&str> = Some("v1.19.0.1-rc.8");
    const RC99_SHORT: Option<&str> = Some("v1.19.0.1-rc.99");
    [
        (FINAL, None, 142, Some(FINAL)),
        (FINAL, None, 143, None),
        (RC8, None, 137, Some(RC8)),
        (RC8, None, 138, RC8_SHORT),
        (RC8, None, 142, RC8_SHORT),
        (RC8, None, 147, RC8_SHORT),
        (RC8, None, 148, None),
        (RC99, None, 136, Some(RC99)),
        (RC99, None, 137, RC99_SHORT),
        (RC99, None, 146, RC99_SHORT),
        (RC99, None, 147, None),
        (FINAL, Some(0), 136, Some(FINAL)),
        (FINAL, Some(0), 137, None),
        (RC8, Some(0), 131, Some(RC8)),
        (RC8, Some(0), 132, RC8_SHORT),
        (RC8, Some(0), 141, RC8_SHORT),
        (RC8, Some(0), 142, None),
        // Each hop of the request takes a byte of the answer.
        (FINAL, Some(3), 133, Some(FINAL)),
        (FINAL, Some(3), 134, None),
        (RC8, Some(3), 128, Some(RC8)),
        (RC8, Some(3), 129, RC8_SHORT),
        (RC8, Some(3), 133, RC8_SHORT),
        (RC8, Some(3), 138, RC8_SHORT),
        (RC8, Some(3), 139, None),
    ]
};
