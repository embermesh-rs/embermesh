//! The answer to a request for a repeater's or room server's owner info
//! (`REQ_TYPE_GET_OWNER_INFO`).

use meshcore::consts::MAX_PACKET_PAYLOAD;
use meshcore::utf8::is_utf8_continuation;

use crate::prefs::{NodePrefs, cstr_bytes};
use crate::version::device_info_text;

/// Writes `<version>\n<node name>\n<owner info>` into `reply[4..]`, after the request's timestamp,
/// and returns the reply's length.
///
/// `max` is the most bytes the reply may have ([`meshcore::mesh::max_reply_len`] of the request).
/// When the reply is longer, a pre-release first leaves out the name in front of its version
/// ([`device_info_text`]); what is still too long is cut at the end, not inside a UTF-8 character
/// (ZephCore `utf8CutLen`).
pub(crate) fn owner_info_reply(
    version: &str,
    prefs: &NodePrefs,
    max: usize,
    reply: &mut [u8; MAX_PACKET_PAYLOAD],
) -> usize {
    let (name, owner) = (cstr_bytes(&prefs.node_name), cstr_bytes(&prefs.owner_info));
    let len = 4 + version.len() + 1 + name.len() + 1 + owner.len();
    let version = if len > max {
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
    if n > max {
        n = max.max(4);
        while n > 4 && is_utf8_continuation(reply[n]) {
            n -= 1;
        }
    }
    n
}

/// Both limits of the reply, for the tests of the two roles: the firmware version, the hops of the
/// flood request (`None` for a direct one), the length of node name and owner info together, and
/// the version in the answer. An answer longer than the limit is cut there.
#[cfg(test)]
pub(crate) fn limits() -> [(&'static str, Option<usize>, usize, &'static str); 26] {
    const FINAL: &str = "EmberMesh v1.19.0.1";
    const RC8: &str = "EmberMesh v1.19.0.1-rc.8";
    const RC99: &str = "EmberMesh v1.19.0.1-rc.99";
    const RC8_SHORT: &str = "v1.19.0.1-rc.8";
    const RC99_SHORT: &str = "v1.19.0.1-rc.99";
    // The lengths of the direct requests are for the V1 datagram limit, and move down with it.
    let less = meshcore::mesh::MAX_DATAGRAM_DATA - super::longpath::direct_max();
    [
        (FINAL, None, 142 - less, FINAL),
        (FINAL, None, 143 - less, FINAL),
        (RC8, None, 137 - less, RC8),
        (RC8, None, 138 - less, RC8_SHORT),
        (RC8, None, 142 - less, RC8_SHORT),
        (RC8, None, 147 - less, RC8_SHORT),
        (RC8, None, 148 - less, RC8_SHORT),
        (RC99, None, 136 - less, RC99),
        (RC99, None, 137 - less, RC99_SHORT),
        (RC99, None, 146 - less, RC99_SHORT),
        (RC99, None, 147 - less, RC99_SHORT),
        (FINAL, Some(0), 136, FINAL),
        (FINAL, Some(0), 137, FINAL),
        (RC8, Some(0), 131, RC8),
        (RC8, Some(0), 132, RC8_SHORT),
        (RC8, Some(0), 141, RC8_SHORT),
        (RC8, Some(0), 142, RC8_SHORT),
        // Each hop of the request takes a byte of the answer.
        (FINAL, Some(3), 133, FINAL),
        (FINAL, Some(3), 134, FINAL),
        (RC8, Some(3), 128, RC8),
        (RC8, Some(3), 129, RC8_SHORT),
        (RC8, Some(3), 133, RC8_SHORT),
        (RC8, Some(3), 138, RC8_SHORT),
        (RC8, Some(3), 139, RC8_SHORT),
        (FINAL, Some(63), 150, FINAL),
        (RC8, Some(63), 150, RC8_SHORT),
    ]
}

/// The answer [`limits`] expects: the full text, cut where the request's path leaves no room.
#[cfg(test)]
pub(crate) fn limited_answer(
    version: &str,
    hops: Option<usize>,
    name: &str,
    owner: &str,
) -> std::string::String {
    let mut text = std::format!("{version}\n{name}\n{owner}");
    let room = hops.map_or_else(super::longpath::direct_max, |h| 161 - h);
    text.truncate(room - 4);
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::set_cstr;

    /// The cut never falls inside a character, whatever room the path leaves.
    #[test]
    fn a_long_owner_info_is_cut_at_a_character_boundary() {
        let mut prefs = NodePrefs::default();
        set_cstr(&mut prefs.node_name, "n");
        set_cstr(&mut prefs.owner_info, &"\u{20ac}".repeat(39));
        let full = std::format!("v\nn\n{}", "\u{20ac}".repeat(39));
        for max in 8..=MAX_PACKET_PAYLOAD {
            let mut reply = [0u8; MAX_PACKET_PAYLOAD];
            let n = owner_info_reply("v", &prefs, max, &mut reply);
            assert!(n <= max, "{max}");
            let text = core::str::from_utf8(&reply[4..n]).expect("whole characters");
            assert!(full.starts_with(text), "{max}");
            // Nothing more than the split character is given up.
            assert!(n + 2 >= max.min(4 + full.len()), "{max}: {n}");
        }
    }
}
