//! The update URL: `http` or `https`, a host name or IPv4 address, an optional port and a path.
//!
//! The user's URL is at most [`URL_MAX`] bytes; a server's redirect (`Location`) at most
//! [`LOCATION_MAX`]. Longer input is refused, never cut. Userinfo (`user@host`), IPv6 literals,
//! fragments, relative references other than an absolute path, and any byte outside visible
//! ASCII are refused too, so the request line built from a parsed URL cannot carry anything the
//! parser did not check. Each redirect hop is parsed again from scratch ([`resolve_location`]),
//! so its host, SNI and port come from that hop alone.
//!
//! `Debug` on [`OtaUrl`] shows the scheme, the port and the lengths only: URLs are never logged.

use heapless::String;

/// Longest URL the user can store, in bytes.
pub const URL_MAX: usize = 200;
/// Longest redirect target (`Location` value, and the absolute URL resolved from it), in bytes.
pub const LOCATION_MAX: usize = 2048;
/// Longest host name, in bytes: the TLS layer's limit (`net::tls::HOST_MAX`; the host tests
/// check the two agree).
pub const HOST_MAX: usize = 128;
/// Most redirects followed for one download.
pub const MAX_REDIRECTS: u8 = 5;

/// A parsed URL; every part borrows the input.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OtaUrl<'a> {
    /// `https` (TLS) rather than `http`.
    pub tls: bool,
    /// The host name or IPv4 address, as written (no port).
    pub host: &'a str,
    /// The port: the URL's, else 443 for `https` and 80 for `http`.
    pub port: u16,
    /// The path and query, starting with `/` (`/` when the URL has none).
    pub path: &'a str,
}

impl core::fmt::Debug for OtaUrl<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OtaUrl")
            .field("tls", &self.tls)
            .field("host_len", &self.host.len())
            .field("port", &self.port)
            .field("path_len", &self.path.len())
            .finish()
    }
}

impl<'a> OtaUrl<'a> {
    /// The name to send as TLS SNI and to check the certificate against: the host, or `None`
    /// for an IPv4 address (SNI carries names only).
    pub fn sni(&self) -> Option<&'a str> {
        if ipv4_literal(self.host).is_some() {
            None
        } else {
            Some(self.host)
        }
    }

    /// The default port of the URL's scheme.
    pub const fn default_port(&self) -> u16 {
        if self.tls { 443 } else { 80 }
    }
}

/// Why a URL was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlError {
    /// Longer than the limit.
    TooLong,
    /// Not `http://` or `https://`.
    Scheme,
    /// Has userinfo (`user@host`).
    UserInfo,
    /// The host is empty, too long, an IPv6 literal, or not a valid name or IPv4 address.
    Host,
    /// The port is empty, not a decimal, 0 or over 65535.
    Port,
    /// The path does not start with `/`, has a fragment, a backslash, or a byte outside visible
    /// ASCII.
    Path,
    /// A redirect to a relative reference other than an absolute path (`foo`, `../x`, `?q`).
    Relative,
    /// A redirect from `https` to `http`.
    Downgrade,
}

/// Parses the user's update URL (at most [`URL_MAX`] bytes).
pub fn parse_url(s: &str) -> Result<OtaUrl<'_>, UrlError> {
    parse_with_max(s, URL_MAX)
}

/// Parses a redirect hop's URL again (at most [`LOCATION_MAX`] bytes): the downloader keeps
/// each hop's URL as text and parses it from there for the request.
pub fn parse_hop(s: &str) -> Result<OtaUrl<'_>, UrlError> {
    parse_with_max(s, LOCATION_MAX)
}

/// Whether an HTTP status is a redirect the downloader follows.
pub const fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Resolves a redirect's `Location` value against the URL that answered with it and parses the
/// result as a new URL, written to `out` (which must not be the buffer `base` borrows: a
/// downloader alternates two). Accepted: an absolute `http`/`https` URL, a scheme-relative
/// `//host/...`, or an absolute path `/...`; each at most [`LOCATION_MAX`] bytes, before and
/// after resolution. An `https` URL never redirects to `http`.
pub fn resolve_location<'o>(
    base: &OtaUrl<'_>,
    loc: &str,
    out: &'o mut String<LOCATION_MAX>,
) -> Result<OtaUrl<'o>, UrlError> {
    if loc.len() > LOCATION_MAX {
        return Err(UrlError::TooLong);
    }
    out.clear();
    let scheme = if base.tls { "https:" } else { "http:" };
    let built = if scheme_of(loc).is_some() {
        out.push_str(loc).ok()
    } else if loc.starts_with("//") {
        out.push_str(scheme)
            .ok()
            .and_then(|()| out.push_str(loc).ok())
    } else if loc.starts_with('/') {
        push_origin(out, scheme, base).and_then(|()| out.push_str(loc).ok())
    } else {
        return Err(UrlError::Relative);
    };
    // `push_str` adds nothing when the whole string does not fit.
    if built.is_none() {
        out.clear();
        return Err(UrlError::TooLong);
    }
    let url = parse_with_max(out.as_str(), LOCATION_MAX)?;
    if base.tls && !url.tls {
        return Err(UrlError::Downgrade);
    }
    Ok(url)
}

/// Writes `scheme//host[:port]` of `base` (the port only when it is not the default); `None`
/// when it does not fit.
fn push_origin(out: &mut String<LOCATION_MAX>, scheme: &str, base: &OtaUrl<'_>) -> Option<()> {
    use core::fmt::Write as _;
    out.push_str(scheme).ok()?;
    out.push_str("//").ok()?;
    out.push_str(base.host).ok()?;
    if base.port != base.default_port() {
        write!(out, ":{}", base.port).ok()?;
    }
    Some(())
}

/// `Some(tls)` and the rest after `http://` or `https://` (scheme in any case).
fn scheme_of(s: &str) -> Option<(bool, &str)> {
    let b = s.as_bytes();
    if b.len() >= 8 && b[..8].eq_ignore_ascii_case(b"https://") {
        Some((true, &s[8..]))
    } else if b.len() >= 7 && b[..7].eq_ignore_ascii_case(b"http://") {
        Some((false, &s[7..]))
    } else {
        None
    }
}

/// Parses `s` as an absolute `http`/`https` URL of at most `max` bytes.
fn parse_with_max(s: &str, max: usize) -> Result<OtaUrl<'_>, UrlError> {
    if s.len() > max {
        return Err(UrlError::TooLong);
    }
    let (tls, rest) = scheme_of(s).ok_or(UrlError::Scheme)?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (auth, tail) = rest.split_at(end);
    if auth.contains('@') {
        return Err(UrlError::UserInfo);
    }
    if auth.starts_with('[') {
        return Err(UrlError::Host);
    }
    let default = if tls { 443 } else { 80 };
    let (host, port) = match auth.rfind(':') {
        Some(i) => (&auth[..i], parse_port(&auth[i + 1..])?),
        None => (auth, default),
    };
    if !valid_host(host) {
        return Err(UrlError::Host);
    }
    let path = match tail {
        "" => "/",
        t if t.starts_with('/') => t,
        _ => return Err(UrlError::Path),
    };
    if !path
        .bytes()
        .all(|b| b.is_ascii_graphic() && b != b'#' && b != b'\\')
    {
        return Err(UrlError::Path);
    }
    Ok(OtaUrl {
        tls,
        host,
        port,
        path,
    })
}

/// A port: 1 to 5 digits, 1 to 65535.
fn parse_port(s: &str) -> Result<u16, UrlError> {
    if s.len() > 5 {
        return Err(UrlError::Port);
    }
    super::parse_decimal(s.as_bytes())
        .and_then(|n| u16::try_from(n).ok())
        .filter(|&n| n != 0)
        .ok_or(UrlError::Port)
}

/// A host: an IPv4 address in dotted-quad form, or a DNS name of letters, digits and hyphens in
/// dot-separated labels of 1 to 63 bytes (no hyphen at either end of a label), at most
/// [`HOST_MAX`] bytes. A name whose labels are all digits must be a valid IPv4 address, so
/// `1.2.3` or `010.0.0.1` (read as octal by some parsers) are refused.
fn valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > HOST_MAX {
        return false;
    }
    if host
        .split('.')
        .all(|l| l.bytes().all(|b| b.is_ascii_digit()))
    {
        return ipv4_literal(host).is_some();
    }
    host.split('.').all(|label| {
        let b = label.as_bytes();
        !b.is_empty()
            && b.len() <= 63
            && b.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'-')
            && b[0] != b'-'
            && b[b.len() - 1] != b'-'
    })
}

/// Whether an IPv4 address is on the public internet: not unspecified (`0/8`), loopback
/// (`127/8`), link-local (`169.254/16`), private (`10/8`, `172.16/12`, `192.168/16`), shared
/// (CGNAT, `100.64/10`), multicast (`224/4`), reserved (`240/4`) or the broadcast address.
pub const fn public_v4(a: [u8; 4]) -> bool {
    !matches!(
        a,
        [0 | 10 | 127, ..] | [169, 254, ..] | [192, 168, ..] | [224..=255, ..]
    ) && !matches!(a, [172, b, ..] if b & 0xF0 == 16)
        && !matches!(a, [100, b, ..] if b & 0xC0 == 64)
}

/// Whether the saved URL `url` counts as public: its host is a public IPv4 address, or a name
/// that does not look local ([`local_name`]). A fetch from a public URL may not reach a local
/// address at any hop ([`may_connect`]); one from a local address or a local-looking name may
/// stay on the local network.
pub fn public_origin(url: &OtaUrl<'_>) -> bool {
    match ipv4_literal(url.host) {
        Some(a) => public_v4(a),
        None => !local_name(url.host),
    }
}

/// Whether the host name `host` looks like a name on the local network: a single label (no
/// dot, such as `nas`), or a name in `.local` (mDNS), `.lan` or `.home.arpa` (or `home.arpa`
/// itself). Case-insensitive; a trailing dot is ignored. Only the saved URL's host is judged
/// this way: a redirect's host is checked by the address it resolves to ([`may_connect`]).
pub fn local_name(host: &str) -> bool {
    let h = host.strip_suffix('.').unwrap_or(host);
    if h.is_empty() {
        return false;
    }
    if !h.contains('.') {
        return true;
    }
    let ends_in = |zone: &str| {
        h.len() > zone.len() + 1
            && h.as_bytes()[h.len() - zone.len() - 1] == b'.'
            && h.as_bytes()[h.len() - zone.len()..].eq_ignore_ascii_case(zone.as_bytes())
    };
    ends_in("local")
        || ends_in("lan")
        || ends_in("home.arpa")
        || h.eq_ignore_ascii_case("home.arpa")
}

/// Whether a fetch whose saved URL is public ([`public_origin`]) may connect to `addr`, the
/// address a hop's host resolved to (checked after the lookup, so a name that resolves to a
/// local address is caught too).
pub const fn may_connect(public_origin: bool, addr: [u8; 4]) -> bool {
    !public_origin || public_v4(addr)
}

/// The address of a dotted-quad IPv4 literal: four decimals of 0 to 255 without leading zeros.
pub fn ipv4_literal(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = s.split('.');
    for o in &mut out {
        let p = parts.next()?;
        if p.len() > 3 || (p.len() > 1 && p.starts_with('0')) {
            return None;
        }
        *o = u8::try_from(super::parse_decimal(p.as_bytes())?).ok()?;
    }
    parts.next().is_none().then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::format;
    use std::string::String as StdString;

    fn ok(s: &str) -> OtaUrl<'_> {
        parse_url(s).unwrap_or_else(|e| panic!("{s}: {e:?}"))
    }

    #[test]
    fn parses_scheme_host_port_and_path() {
        let u = ok("https://example.org/fw/t.ota?x=1");
        assert_eq!(
            (u.tls, u.host, u.port, u.path),
            (true, "example.org", 443, "/fw/t.ota?x=1")
        );
        let u = ok("http://10.0.0.2:8080/a");
        assert_eq!(
            (u.tls, u.host, u.port, u.path),
            (false, "10.0.0.2", 8080, "/a")
        );
        // No path is `/`; the scheme is case-insensitive.
        assert_eq!(ok("HTTP://h").path, "/");
        assert_eq!(ok("HtTpS://h").port, 443);
        assert_eq!(ok("http://h:65535/").port, 65535);
        assert_eq!(ok("http://h:1").port, 1);
        assert_eq!(ok("http://a-b.c9/").host, "a-b.c9");
    }

    #[test]
    fn local_addresses_are_not_public() {
        for a in [
            [0, 0, 0, 0],
            [0, 1, 2, 3],
            [127, 0, 0, 1],
            [127, 255, 255, 254],
            [10, 0, 0, 1],
            [10, 255, 255, 255],
            [172, 16, 0, 1],
            [172, 31, 255, 255],
            [192, 168, 1, 1],
            [169, 254, 0, 1],
            [100, 64, 0, 1],
            [100, 127, 255, 255],
            [224, 0, 0, 1],
            [239, 255, 255, 250],
            [240, 0, 0, 1],
            [255, 255, 255, 255],
        ] {
            assert!(!public_v4(a), "{a:?}");
        }
        // Their neighbours are public.
        for a in [
            [1, 1, 1, 1],
            [9, 255, 255, 255],
            [11, 0, 0, 1],
            [126, 255, 255, 255],
            [128, 0, 0, 1],
            [172, 15, 255, 255],
            [172, 32, 0, 1],
            [192, 167, 255, 255],
            [192, 169, 0, 1],
            [169, 253, 0, 1],
            [169, 255, 0, 1],
            [100, 63, 255, 255],
            [100, 128, 0, 1],
            [223, 255, 255, 255],
            [140, 82, 112, 3],
        ] {
            assert!(public_v4(a), "{a:?}");
        }
    }

    #[test]
    fn a_public_url_never_reaches_a_local_address() {
        // A name that does not look local, or a public address: public.
        assert!(public_origin(&ok("https://github.com/x")));
        assert!(public_origin(&ok("http://8.8.8.8/x")));
        assert!(public_origin(&ok("http://evil.local.example.com/x")));
        // A local-looking name: local, like a local address.
        assert!(!public_origin(&ok("http://nas.local/x")));
        assert!(!public_origin(&ok("http://NAS.Lan:8480/x")));
        assert!(!public_origin(&ok("https://fw.home.arpa/x")));
        assert!(!public_origin(&ok("http://nas/x")));
        // A local address: local, and may go on to any address (the bench's LAN server).
        assert!(!public_origin(&ok("http://10.0.20.191:8480/x")));
        assert!(!public_origin(&ok("http://127.0.0.1/x")));
        assert!(may_connect(false, [10, 0, 20, 191]));
        assert!(may_connect(false, [140, 82, 112, 3]));
        // From a public URL only public addresses, whether a redirect names them or a name
        // resolves to them.
        assert!(may_connect(true, [140, 82, 112, 3]));
        for a in [
            [127, 0, 0, 1],
            [10, 0, 0, 1],
            [192, 168, 1, 1],
            [172, 20, 0, 1],
            [169, 254, 169, 254],
            [100, 100, 0, 1],
            [0, 0, 0, 0],
            [224, 0, 0, 251],
        ] {
            assert!(!may_connect(true, a), "{a:?}");
        }
    }

    #[test]
    fn local_looking_names() {
        for h in [
            "nas.local",
            "a.b.local",
            "NAS.LOCAL",
            "Nas.LoCaL",
            "nas.local.",
            "router.lan",
            "router.LAN.",
            "fw.home.arpa",
            "fw.Home.Arpa.",
            "home.arpa",
            "HOME.ARPA.",
            // A single label, with no dot.
            "nas",
            "local",
            "lan",
            "LOCALHOST",
            "nas.",
        ] {
            assert!(local_name(h), "{h}");
        }
        for h in [
            "evil.local.example.com",
            "local.example.com",
            "nas.locals",
            "nas.notlocal",
            "nas.xlan",
            "nas.lan.com",
            "fw.myhome.arpa",
            "fw.home.arpa.example.com",
            "example.com",
            "example.com.",
            ".local",
            ".",
            "",
        ] {
            assert!(!local_name(h), "{h}");
        }
    }

    #[test]
    fn a_local_looking_url_stays_local_after_redirects_only_by_address() {
        // The saved URL's name makes the fetch local: it may reach a LAN address.
        let local = public_origin(&ok("http://nas.local/fw.ota"));
        assert!(may_connect(local, [192, 168, 1, 20]));
        // A public origin that redirects to a local-looking name is still judged by the
        // address the name resolves to.
        let public = public_origin(&ok("https://example.com/fw.ota"));
        let hop = resolve("https://example.com/fw.ota", "https://nas.local/fw.ota");
        assert!(hop.is_ok());
        assert!(!may_connect(public, [192, 168, 1, 20]));
        assert!(may_connect(public, [140, 82, 112, 3]));
        // A public name that resolves to a private address stays refused.
        let public = public_origin(&ok("http://evil.local.example.com/fw.ota"));
        assert!(!may_connect(public, [10, 0, 0, 5]));
    }

    #[test]
    fn sni_is_the_name_never_an_address() {
        assert_eq!(ok("https://ex.org/").sni(), Some("ex.org"));
        assert_eq!(ok("https://192.168.1.4/").sni(), None);
    }

    #[test]
    fn refuses_other_schemes_and_userinfo() {
        for (s, e) in [
            ("ftp://h/", UrlError::Scheme),
            ("http:/h/", UrlError::Scheme),
            ("//h/", UrlError::Scheme),
            ("", UrlError::Scheme),
            ("https://user@h/", UrlError::UserInfo),
            ("https://user:pw@h/", UrlError::UserInfo),
            ("https://@h/", UrlError::UserInfo),
        ] {
            assert_eq!(parse_url(s), Err(e), "{s}");
        }
        // An `@` in the path is not userinfo.
        assert_eq!(ok("https://h/a@b").path, "/a@b");
    }

    #[test]
    fn refuses_bad_hosts() {
        for s in [
            "http:///p",
            "http://:80/",
            "http://[::1]/",
            "http://h_x/",
            "http://-h/",
            "http://h-/",
            "http://a..b/",
            "http://.a/",
            "http://a./",
            "http://1.2.3/",
            "http://1.2.3.4.5/",
            "http://256.1.1.1/",
            "http://010.0.0.1/",
            "http://h\\x/",
            "http://h%41/",
            "http://hé/",
        ] {
            assert_eq!(parse_url(s), Err(UrlError::Host), "{s}");
        }
        let long = format!("http://{}/", "a".repeat(64));
        assert_eq!(parse_url(&long), Err(UrlError::Host));
        // HOST_MAX in labels of 63: fine at the limit, refused one over.
        let at = [&"a".repeat(63)[..], &"b".repeat(62)[..], "c"].join(".");
        assert_eq!(at.len(), HOST_MAX);
        assert_eq!(ok(&format!("https://{at}/")).host.len(), HOST_MAX);
        let over = format!("https://{at}d/");
        assert_eq!(parse_url(&over), Err(UrlError::Host));
    }

    #[test]
    fn refuses_bad_ports() {
        for s in [
            "http://h:/",
            "http://h:0/",
            "http://h:65536/",
            "http://h:123456/",
            "http://h:-1/",
            "http://h:8a/",
            "http://h:+80/",
        ] {
            assert_eq!(parse_url(s), Err(UrlError::Port), "{s}");
        }
    }

    #[test]
    fn refuses_bad_paths() {
        for s in [
            "http://h?q",
            "http://h#f",
            "http://h/a#f",
            "http://h/a b",
            "http://h/a\tb",
            "http://h/a\r\nHost: x",
            "http://h/\\x",
            "http://h/ü",
        ] {
            assert_eq!(parse_url(s), Err(UrlError::Path), "{s:?}");
        }
    }

    #[test]
    fn the_length_limit_refuses_never_truncates() {
        let head = "https://h/";
        let at = format!("{head}{}", "p".repeat(URL_MAX - head.len()));
        assert_eq!(at.len(), URL_MAX);
        assert_eq!(ok(&at).path.len(), URL_MAX - "https://h".len());
        let over = format!("{at}p");
        assert_eq!(parse_url(&over), Err(UrlError::TooLong));
        // Even when the part over the limit would be harmless.
        let over = format!("{}/", &at);
        assert_eq!(parse_url(&over), Err(UrlError::TooLong));
    }

    #[test]
    fn debug_hides_the_url() {
        let u = ok("https://secret-host.example/token=abc");
        let d = format!("{u:?}");
        assert!(!d.contains("secret") && !d.contains("abc"), "{d}");
        assert!(d.contains("host_len: 19") && d.contains("port: 443"), "{d}");
    }

    fn resolve(base: &str, loc: &str) -> Result<(bool, StdString, u16, StdString), UrlError> {
        let b = ok(base);
        let mut out = String::<LOCATION_MAX>::new();
        resolve_location(&b, loc, &mut out).map(|u| (u.tls, u.host.into(), u.port, u.path.into()))
    }

    #[test]
    fn redirects_resolve_absolute_scheme_relative_and_absolute_path() {
        assert_eq!(
            resolve("https://a.org/x", "https://cdn.b.net:8443/y?sig=1"),
            Ok((true, "cdn.b.net".into(), 8443, "/y?sig=1".into()))
        );
        // Host, port and SNI come from the new hop, not the old one.
        assert_eq!(
            resolve("https://a.org:444/x", "//c.org/z"),
            Ok((true, "c.org".into(), 443, "/z".into()))
        );
        // An absolute path keeps the origin, a non-default port included.
        assert_eq!(
            resolve("http://a.org:8080/x", "/z/w"),
            Ok((false, "a.org".into(), 8080, "/z/w".into()))
        );
        assert_eq!(
            resolve("https://a.org/x", "/z"),
            Ok((true, "a.org".into(), 443, "/z".into()))
        );
        assert_eq!(
            resolve("http://a.org/x", "https://b.org/"),
            Ok((true, "b.org".into(), 443, "/".into()))
        );
    }

    #[test]
    fn redirects_refuse_relative_downgrade_and_bad_urls() {
        for (loc, e) in [
            ("z", UrlError::Relative),
            ("../z", UrlError::Relative),
            ("?q=1", UrlError::Relative),
            ("#f", UrlError::Relative),
            ("", UrlError::Relative),
            (" /z", UrlError::Relative),
            ("ftp://b.org/", UrlError::Relative),
            ("http://b.org/", UrlError::Downgrade),
            ("https://u@b.org/", UrlError::UserInfo),
            ("/a b", UrlError::Path),
            ("//[::1]/", UrlError::Host),
        ] {
            assert_eq!(resolve("https://a.org/x", loc), Err(e), "{loc:?}");
        }
    }

    #[test]
    fn redirects_allow_long_signed_urls_up_to_the_limit_only() {
        let head = "https://cdn.example/f?sig=";
        let at = format!("{head}{}", "s".repeat(LOCATION_MAX - head.len()));
        assert_eq!(at.len(), LOCATION_MAX);
        assert!(resolve("https://a.org/", &at).is_ok());
        let over = format!("{at}s");
        assert_eq!(resolve("https://a.org/", &over), Err(UrlError::TooLong));
        // An absolute path that only goes over once the origin is put in front.
        let path = format!("/{}", "p".repeat(LOCATION_MAX - 1));
        assert_eq!(path.len(), LOCATION_MAX);
        assert_eq!(resolve("https://a.org/", &path), Err(UrlError::TooLong));
        // The user's URL keeps its smaller limit.
        assert_eq!(parse_url(&at), Err(UrlError::TooLong));
    }

    #[test]
    fn hops_take_the_longer_limit() {
        let head = "https://cdn.example/f?sig=";
        let at = format!("{head}{}", "s".repeat(LOCATION_MAX - head.len()));
        assert_eq!(parse_hop(&at).map(|u| u.host), Ok("cdn.example"));
        assert_eq!(parse_hop(&format!("{at}s")), Err(UrlError::TooLong));
        assert_eq!(parse_hop("https://u@h/"), Err(UrlError::UserInfo));
    }

    #[test]
    fn redirect_statuses() {
        for s in [301, 302, 303, 307, 308] {
            assert!(is_redirect(s));
        }
        for s in [200, 204, 206, 300, 304, 305, 306, 400, 404] {
            assert!(!is_redirect(s));
        }
    }

    #[test]
    fn ipv4_literals() {
        assert_eq!(ipv4_literal("192.168.4.1"), Some([192, 168, 4, 1]));
        assert_eq!(ipv4_literal("0.0.0.0"), Some([0; 4]));
        for bad in [
            "",
            "1.2.3",
            "1.2.3.4.",
            "1.2.3.04",
            "1.2.3.256",
            "a.b.c.d",
            "1..2.3",
        ] {
            assert_eq!(ipv4_literal(bad), None, "{bad}");
        }
    }
}
