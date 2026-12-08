//! Conversions from the role's raw tables and received bytes to the UI's view types.
//!
//! Everything a peer sends (names, message text) is untrusted: any bytes, any length, not
//! necessarily UTF-8. Nothing here panics on such input; invalid UTF-8 becomes U+FFFD and
//! anything past the destination's capacity is cut at a character boundary.

use em_ui::model::{ChannelKind, ContactKind, Name, PathInfo, Route};
use meshcore::advert::{ADV_TYPE_CHAT, ADV_TYPE_REPEATER, ADV_TYPE_ROOM, ADV_TYPE_SENSOR};
use meshcore::chat::{ChannelDetails, OUT_PATH_UNKNOWN};
use meshcore::consts::PATH_COUNT_MASK;

/// `src` up to its first NUL (C strings in the tables and in received text).
pub(crate) fn c_str(src: &[u8]) -> &[u8] {
    let end = src.iter().position(|&b| b == 0).unwrap_or(src.len());
    &src[..end]
}

/// Appends `s` to `out`, whole characters only, as far as it fits. False once something did
/// not fit.
fn push_cut<const N: usize>(out: &mut heapless::String<N>, s: &str) -> bool {
    if out.push_str(s).is_ok() {
        return true;
    }
    for c in s.chars() {
        if out.push(c).is_err() {
            return false;
        }
    }
    true
}

/// Decodes `src` (cut at its first NUL) into `out`: valid UTF-8 as is, each invalid sequence as
/// one U+FFFD, cut at a character boundary when `out` is full.
pub(crate) fn lossy_into<const N: usize>(src: &[u8], out: &mut heapless::String<N>) {
    for chunk in c_str(src).utf8_chunks() {
        if !push_cut(out, chunk.valid()) {
            return;
        }
        if !chunk.invalid().is_empty() && !push_cut(out, "\u{FFFD}") {
            return;
        }
    }
}

/// [`lossy_into`] a fresh string.
pub(crate) fn lossy<const N: usize>(src: &[u8]) -> heapless::String<N> {
    let mut s = heapless::String::new();
    lossy_into(src, &mut s);
    s
}

/// A name from a NUL-padded table field.
pub(crate) fn name(src: &[u8]) -> Name {
    lossy(src)
}

/// The start of `s`, at most `N` bytes, cut at a character boundary.
pub(crate) fn prefix<const N: usize>(s: &str) -> heapless::String<N> {
    let mut out = heapless::String::new();
    push_cut(&mut out, s);
    out
}

/// Splits a received channel text into the sender's name and the message: MeshCore sends
/// `"<name>: <text>"`. Without a `": "` in the first [`em_ui::model::NAME_MAX`] + 1 bytes, or with
/// an empty name, there is no sender and the whole text is the message. The text is cut at its
/// first NUL first.
pub(crate) fn split_channel_text(text: &[u8]) -> (&[u8], &[u8]) {
    let text = c_str(text);
    let window = &text[..text.len().min(em_ui::model::NAME_MAX + 2)];
    match window.windows(2).position(|w| w == b": ") {
        Some(p) if p > 0 => (&text[..p], &text[p + 2..]),
        _ => (&[], text),
    }
}

/// The UI kind of an `ADV_TYPE_*`.
pub(crate) fn contact_kind(adv_type: u8) -> ContactKind {
    match adv_type {
        ADV_TYPE_CHAT => ContactKind::Companion,
        ADV_TYPE_REPEATER => ContactKind::Repeater,
        ADV_TYPE_ROOM => ContactKind::Room,
        ADV_TYPE_SENSOR => ContactKind::Sensor,
        _ => ContactKind::Unknown,
    }
}

/// The known path to a contact, from its encoded `out_path_len`.
pub(crate) fn path_info(out_path_len: u8) -> PathInfo {
    if out_path_len == OUT_PATH_UNKNOWN {
        PathInfo::Unknown
    } else {
        match out_path_len & PATH_COUNT_MASK {
            0 => PathInfo::Direct,
            n => PathInfo::Hops(n),
        }
    }
}

/// How a received message travelled: the tap's `path_len` is `OUT_PATH_UNKNOWN` for a direct
/// packet, else the flood path it carried.
pub(crate) fn route(path_len: u8) -> Route {
    if path_len == OUT_PATH_UNKNOWN {
        Route::Direct
    } else {
        Route::Flood {
            hops: path_len & PATH_COUNT_MASK,
        }
    }
}

/// The UI kind of a channel: the well-known public key, a `#name`, or a private key.
pub(crate) fn channel_kind(d: &ChannelDetails) -> ChannelKind {
    if embermesh::ui_tap::channel_kind_is_public(&d.channel) {
        ChannelKind::Public
    } else if d.name_bytes().first() == Some(&b'#') {
        ChannelKind::Hashtag
    } else {
        ChannelKind::Private
    }
}

/// A key prefix as lowercase hex, the name of a conversation with an unknown contact.
pub(crate) fn hex_name(p: &[u8]) -> Name {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = Name::new();
    for &b in p {
        let _ = s.push(char::from(HEX[usize::from(b >> 4)]));
        let _ = s.push(char::from(HEX[usize::from(b & 15)]));
    }
    s
}

/// `<hex> (<name>?)`: a contact name the packet only suggests (an unverified key or a shared
/// hash), beside the bytes it carries. The name is cut at a character boundary to fit.
pub(crate) fn guessed_name(hex: &Name, name: &Name) -> Name {
    let mut s = hex.clone();
    if name.is_empty() || s.push_str(" (").is_err() {
        return hex.clone();
    }
    for ch in name.chars() {
        // Room for the character and the closing "?)".
        if s.len() + ch.len_utf8() + 2 > s.capacity() {
            break;
        }
        let _ = s.push(ch);
    }
    let _ = s.push_str("?)");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guessed_names_fit_and_cut_at_a_character() {
        let n = |t: &str| Name::try_from(t).unwrap();
        assert_eq!(guessed_name(&n("b0"), &n("Bob")).as_str(), "b0 (Bob?)");
        assert_eq!(guessed_name(&n("b0"), &n("")).as_str(), "b0");
        let long = n("abcdefghijklmnopqrstuvwxyz\u{e9}12");
        let g = guessed_name(&n("c1c2c3c4"), &long);
        assert!(g.len() <= 32 && g.ends_with("?)"), "{g}");
        assert!(g.starts_with("c1c2c3c4 (abcdefghijklmnopqrst"), "{g}");
        let wide = n("\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}\u{1F600}");
        let g = guessed_name(&n("b0"), &wide);
        assert!(g.len() <= 32 && g.ends_with("?)"), "{g}");
    }

    /// A small deterministic byte generator for the fuzz-style tests.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u8 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) as u8
        }
    }

    #[test]
    fn channel_text_splits_at_the_first_colon_space() {
        assert_eq!(
            split_channel_text(b"alice: hi: there"),
            (&b"alice"[..], &b"hi: there"[..])
        );
        assert_eq!(
            split_channel_text(b"no prefix"),
            (&b""[..], &b"no prefix"[..])
        );
        assert_eq!(split_channel_text(b": empty"), (&b""[..], &b": empty"[..]));
        assert_eq!(split_channel_text(b"bob: "), (&b"bob"[..], &b""[..]));
        assert_eq!(split_channel_text(b"bob:"), (&b""[..], &b"bob:"[..]));
        assert_eq!(split_channel_text(b""), (&b""[..], &b""[..]));
        // Cut at the NUL first.
        assert_eq!(split_channel_text(b"a\0b: c"), (&b""[..], &b"a"[..]));
        // A ": " far into the text is part of the message, not a name.
        let mut long = [b'x'; 60];
        long[50] = b':';
        long[51] = b' ';
        assert_eq!(split_channel_text(&long).0, b"");
        // A name of exactly NAME_MAX bytes still counts.
        let mut edge = [b'n'; 40];
        edge[32] = b':';
        edge[33] = b' ';
        assert_eq!(split_channel_text(&edge).0.len(), 32);
    }

    #[test]
    fn invalid_utf8_becomes_replacement_and_never_overflows() {
        let s: heapless::String<16> = lossy(&[b'a', 0xFF, b'b', 0xC3]);
        assert_eq!(s.as_str(), "a\u{FFFD}b\u{FFFD}");
        let s: heapless::String<4> = lossy("ab\u{e9}\u{e9}".as_bytes());
        assert_eq!(
            s.as_str(),
            "ab\u{e9}",
            "cut before a character that does not fit"
        );
        let s: heapless::String<2> = lossy(&[0xFF, 0xFF]);
        assert_eq!(
            s.as_str(),
            "",
            "a replacement that does not fit is left out"
        );
        let s: Name = name(b"Node\0garbage");
        assert_eq!(s.as_str(), "Node");
    }

    #[test]
    fn hostile_bytes_never_panic() {
        let mut g = Lcg(7);
        for len in 0..400 {
            let buf: std::vec::Vec<u8> = (0..len).map(|_| g.next()).collect();
            let (n, t) = split_channel_text(&buf);
            let n: Name = lossy(n);
            let t: heapless::String<{ em_ui::model::TEXT_MAX }> = lossy(t);
            assert!(n.len() <= em_ui::model::NAME_MAX);
            assert!(t.len() <= em_ui::model::TEXT_MAX);
            let p: heapless::String<48> = prefix(&t);
            assert!(p.len() <= 48 && t.starts_with(p.as_str()));
        }
    }

    #[test]
    fn kinds_paths_and_routes() {
        assert_eq!(contact_kind(ADV_TYPE_CHAT), ContactKind::Companion);
        assert_eq!(contact_kind(ADV_TYPE_ROOM), ContactKind::Room);
        assert_eq!(contact_kind(99), ContactKind::Unknown);
        assert_eq!(path_info(OUT_PATH_UNKNOWN), PathInfo::Unknown);
        assert_eq!(path_info(0), PathInfo::Direct);
        assert_eq!(path_info(0x42), PathInfo::Hops(2));
        assert_eq!(route(OUT_PATH_UNKNOWN), Route::Direct);
        assert_eq!(route(3), Route::Flood { hops: 3 });
        assert_eq!(hex_name(&[0xAB, 0x01]).as_str(), "ab01");
        let mut d = ChannelDetails::default();
        d.name[..4].copy_from_slice(b"#ops");
        d.channel.secret[0] = 9;
        assert_eq!(channel_kind(&d), ChannelKind::Hashtag);
        d.name[0] = b'o';
        assert_eq!(channel_kind(&d), ChannelKind::Private);
    }
}
