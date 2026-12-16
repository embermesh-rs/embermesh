//! TLS 1.2 to the broker over MbedTLS (mbedtls-rs, the from-C `tls-min` profile).
//!
//! A session offers TLS 1.2 only (ZephCore's observer pins 1.2: many brokers mishandle a 1.3
//! client hello) with the P-256 and P-384 key-exchange groups, and sends the broker's host name
//! as SNI. [`TlsMode::NoVerify`](embermesh::uplink::TlsMode::NoVerify) checks no certificate
//! (ZephCore's behaviour; open to a man in the middle). `VerifyCa` requires the broker's chain
//! to end at the stored CA and its certificate to name the host. This MbedTLS has no
//! wall clock, so certificate dates are not checked.
//!
//! The `tls-min` build has exactly four TLS 1.2 suites: ECDHE-ECDSA and ECDHE-RSA with AES-128-GCM
//! and AES-256-GCM (a superset of what ZephCore restricts itself to); mbedtls-rs does not expose
//! the suite list for certificate sessions. Certificates signed with SHA-1 or RSA-PSS parse and
//! verify (MbedTLS parses the chain in both modes); chains on P-521 do not.
//!
//! The uplink images (feature `tls-small-records`, part of `wifi`) build MbedTLS with 8 KiB
//! incoming and 2 KiB outgoing record buffers (`pure::net_limits`), which saves about 22 KiB of
//! heap per session against the 16 KiB default. A broker that sends a record over 8 KiB (in
//! practice only a certificate message in one record) fails the handshake with a bad-record
//! error, and the writers split a long write into several records. The handheld's update
//! fetcher keeps the 16 KiB default: a download server sends full-size records. The sizes are
//! compile-time only: MbedTLS's max-fragment-length extension is not offered (mbedtls-rs has no
//! option for it), so a broker is never told to keep its records short.
//!
//! Randomness: [`TlsRng`] adapts the firmware's key-grade RNG (`meshcore::rng::CryptoRng`) to
//! the `rand_core` traits MbedTLS takes. MbedTLS draws directly from it (no DRBG in between).

use core::ffi::CStr;

/// Longest host name the TLS layer takes (the creds field is 128 bytes, NUL-padded).
pub const HOST_MAX: usize = 128;

/// Copies `host` into `buf` with a NUL terminator, for MbedTLS's SNI and host-name check.
/// `None` if `host` is empty, longer than [`HOST_MAX`] or holds a NUL byte.
pub fn host_cstr<'b>(host: &str, buf: &'b mut [u8; HOST_MAX + 1]) -> Option<&'b CStr> {
    let b = host.as_bytes();
    if b.is_empty() || b.len() > HOST_MAX || b.contains(&0) {
        return None;
    }
    buf[..b.len()].copy_from_slice(b);
    buf[b.len()] = 0;
    CStr::from_bytes_with_nul(&buf[..=b.len()]).ok()
}

/// Whether `pem` looks like a PEM certificate MbedTLS can be handed: starts (after leading
/// whitespace) with a `-----BEGIN CERTIFICATE-----` line and holds no NUL byte. MbedTLS parses
/// it fully at connect time; this only rejects what can never parse.
pub fn pem_plausible(pem: &[u8]) -> bool {
    const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
    let start = pem
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(pem.len());
    pem[start..].starts_with(BEGIN) && !pem.contains(&0)
}

/// Fills 4 bytes from `fill` and returns them as a little-endian `u32`.
pub fn u32_from(mut fill: impl FnMut(&mut [u8])) -> u32 {
    let mut b = [0u8; 4];
    fill(&mut b);
    u32::from_le_bytes(b)
}

/// Fills 8 bytes from `fill` and returns them as a little-endian `u64`.
pub fn u64_from(mut fill: impl FnMut(&mut [u8])) -> u64 {
    let mut b = [0u8; 8];
    fill(&mut b);
    u64::from_le_bytes(b)
}

/// The firmware's key-grade RNG as the `rand_core` 0.10 RNG MbedTLS takes. Every byte comes
/// from the wrapped RNG, which runs its health tests on each fill (a failed test is an entropy
/// fault and resets the chip; MbedTLS never sees weak bytes).
pub struct TlsRng<R>(R);

impl<R> TlsRng<R> {
    /// Wraps `rng`.
    pub const fn new(rng: R) -> Self {
        Self(rng)
    }

    /// The wrapped RNG.
    pub fn inner(&mut self) -> &mut R {
        &mut self.0
    }
}

impl<R> core::fmt::Debug for TlsRng<R> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TlsRng").finish_non_exhaustive()
    }
}

#[cfg(target_os = "none")]
mod rng_impl {
    use core::convert::Infallible;

    use super::{TlsRng, u32_from, u64_from};
    use meshcore::rng::CryptoRng;

    impl<R: CryptoRng> rand_core::TryRng for TlsRng<R> {
        type Error = Infallible;

        fn try_next_u32(&mut self) -> Result<u32, Infallible> {
            Ok(u32_from(|b| self.0.fill_bytes(b)))
        }

        fn try_next_u64(&mut self) -> Result<u64, Infallible> {
            Ok(u64_from(|b| self.0.fill_bytes(b)))
        }

        fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
            self.0.fill_bytes(dst);
            Ok(())
        }
    }

    // Key-grade only: `R` is a `meshcore::rng::CryptoRng` (the startup-tested TRNG handle).
    impl<R: CryptoRng> rand_core::TryCryptoRng for TlsRng<R> {}
}

#[cfg(target_os = "none")]
pub use hw::TcpConn;
#[cfg(all(target_os = "none", feature = "wifi-station"))]
pub(crate) use hw::open;
#[cfg(all(target_os = "none", feature = "handheld-ota"))]
pub(crate) use hw::open_maybe_named;

#[cfg(target_os = "none")]
mod hw {
    extern crate alloc;

    #[cfg(feature = "wifi-station")]
    use alloc::vec::Vec;

    use em_app::uplink::NetError;
    use embassy_net::tcp::{self, TcpReader, TcpSocket, TcpWriter};
    use embassy_time::{Duration, with_timeout};
    use embedded_io_async::{ErrorType, Read, Write};
    // The CA and the mode are the uplink's (`open`); the handheld's fetcher checks no
    // certificate (`open_maybe_named`).
    #[cfg(feature = "wifi-station")]
    use embermesh::uplink::TlsMode;
    use log::{info, warn};
    use mbedtls_rs::{
        AuthMode, ClientSessionConfig, Session, SessionConfig, Split, Tls, TlsGroup, TlsVersion,
    };
    #[cfg(feature = "wifi-station")]
    use mbedtls_rs::{Certificate, X509};

    #[cfg(feature = "wifi-station")]
    use super::pem_plausible;
    use super::{HOST_MAX, host_cstr};

    /// The TCP connection under a TLS session: a socket that mbedtls-rs can split into its
    /// read and write halves.
    pub struct TcpConn<'a>(TcpSocket<'a>);

    impl core::fmt::Debug for TcpConn<'_> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("TcpConn")
        }
    }

    impl ErrorType for TcpConn<'_> {
        type Error = tcp::Error;
    }

    impl Read for TcpConn<'_> {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, tcp::Error> {
            self.0.read(buf).await
        }
    }

    impl Write for TcpConn<'_> {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, tcp::Error> {
            self.0.write(buf).await
        }

        async fn flush(&mut self) -> Result<(), tcp::Error> {
            self.0.flush().await
        }
    }

    impl Split for TcpConn<'_> {
        type Read<'b>
            = TcpReader<'b>
        where
            Self: 'b;
        type Write<'b>
            = TcpWriter<'b>
        where
            Self: 'b;

        fn split(&mut self) -> (TcpReader<'_>, TcpWriter<'_>) {
            self.0.split()
        }
    }

    /// Longest TLS handshake (software P-384 or RSA-4096 verification included).
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);

    /// The key-exchange groups offered, in order.
    const GROUPS: [TlsGroup; 2] = [TlsGroup::Secp256r1, TlsGroup::Secp384r1];

    /// Parses the CA PEM `ca` (copied with a NUL terminator, as MbedTLS's PEM parser wants;
    /// the copy lives only until the parse).
    #[cfg(feature = "wifi-station")]
    fn parse_ca(ca: &[u8]) -> Result<Certificate<'static>, NetError> {
        if !pem_plausible(ca) {
            return Err(NetError::CaInvalid);
        }
        let mut pem = Vec::new();
        pem.try_reserve_exact(ca.len() + 1)
            .map_err(|_| NetError::CaInvalid)?;
        pem.extend_from_slice(ca);
        pem.push(0);
        let parsed = core::ffi::CStr::from_bytes_with_nul(&pem)
            .map_err(|_| NetError::CaInvalid)
            .and_then(|c| Certificate::new(X509::PEM(c)).map_err(|_| NetError::CaInvalid));
        if parsed.is_err() {
            warn!("tls: the stored CA does not parse");
        }
        parsed
    }

    /// Runs the TLS 1.2 handshake over the connected `sock` to `host` in `mode` (not
    /// [`TlsMode::Plain`]). `ca` is the PEM for [`TlsMode::VerifyCa`].
    #[cfg(feature = "wifi-station")]
    pub(crate) async fn open<'a>(
        tls: &'a Tls<'static>,
        sock: TcpSocket<'a>,
        host: &str,
        mode: TlsMode,
        ca: &[u8],
    ) -> Result<Session<'a, TcpConn<'a>>, NetError> {
        let mut name = [0u8; HOST_MAX + 1];
        let sni = host_cstr(host, &mut name).ok_or(NetError::Tls)?;
        let (auth_mode, ca_chain) = match mode {
            TlsMode::VerifyCa => (AuthMode::Required, Some(parse_ca(ca)?)),
            TlsMode::NoVerify | TlsMode::Plain => (AuthMode::None, None),
        };
        let conf = SessionConfig::Client(ClientSessionConfig {
            ca_chain,
            auth_mode,
            min_version: TlsVersion::Tls1_2,
            max_version: Some(TlsVersion::Tls1_2),
            key_exchange_groups: Some(&GROUPS),
            ..ClientSessionConfig::new()
        });
        let mut session = Session::new(tls.reference(), TcpConn(sock), &conf).map_err(|e| {
            warn!("tls: session setup failed: {e}");
            NetError::Tls
        })?;
        // SNI and the host-name check (MbedTLS keeps its own copy of the name).
        session.set_server_name(sni).map_err(|_| NetError::Tls)?;
        let started = embassy_time::Instant::now();
        match with_timeout(HANDSHAKE_TIMEOUT, session.connect()).await {
            Ok(Ok(())) => {
                info!(
                    "tls: handshake done in {} ms ({})",
                    started.elapsed().as_millis(),
                    if mode == TlsMode::VerifyCa {
                        "verified"
                    } else {
                        "not verified"
                    }
                );
                Ok(session)
            }
            Ok(Err(e)) => {
                warn!(
                    "tls: handshake failed: {e} (verify flags {:#x})",
                    session.tls_verification_details()
                );
                Err(NetError::Tls)
            }
            Err(_) => {
                warn!("tls: handshake timed out");
                Err(NetError::Timeout)
            }
        }
    }

    /// `open` for a server that may have no name, in `TlsMode::NoVerify` (the handheld's
    /// update fetcher): `host` `None` (the URL names an address) sends no SNI, as an address
    /// is never sent as a server name. Kept apart from `open` so that the uplink and
    /// observer images are built from unchanged code.
    #[cfg(feature = "handheld-ota")]
    pub(crate) async fn open_maybe_named<'a>(
        tls: &'a Tls<'static>,
        sock: TcpSocket<'a>,
        host: Option<&str>,
    ) -> Result<Session<'a, TcpConn<'a>>, NetError> {
        let mut name = [0u8; HOST_MAX + 1];
        let sni = match host {
            Some(h) => Some(host_cstr(h, &mut name).ok_or(NetError::Tls)?),
            None => None,
        };
        let conf = SessionConfig::Client(ClientSessionConfig {
            ca_chain: None,
            auth_mode: AuthMode::None,
            min_version: TlsVersion::Tls1_2,
            max_version: Some(TlsVersion::Tls1_2),
            key_exchange_groups: Some(&GROUPS),
            ..ClientSessionConfig::new()
        });
        let mut session = Session::new(tls.reference(), TcpConn(sock), &conf).map_err(|e| {
            warn!("tls: session setup failed: {e}");
            NetError::Tls
        })?;
        if let Some(sni) = sni {
            session.set_server_name(sni).map_err(|_| NetError::Tls)?;
        }
        let started = embassy_time::Instant::now();
        match with_timeout(HANDSHAKE_TIMEOUT, session.connect()).await {
            Ok(Ok(())) => {
                info!(
                    "tls: handshake done in {} ms (not verified)",
                    started.elapsed().as_millis()
                );
                Ok(session)
            }
            Ok(Err(e)) => {
                warn!("tls: handshake failed: {e}");
                Err(NetError::Tls)
            }
            Err(_) => {
                warn!("tls: handshake timed out");
                Err(NetError::Timeout)
            }
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn host_name_gets_a_terminator() {
        let mut buf = [0xAAu8; HOST_MAX + 1];
        let c = host_cstr("broker.example", &mut buf).expect("valid");
        assert_eq!(c.to_bytes(), b"broker.example");
        assert_eq!(buf[14], 0);
    }

    #[test]
    fn host_name_edges() {
        let mut buf = [0u8; HOST_MAX + 1];
        assert!(host_cstr("", &mut buf).is_none());
        assert!(host_cstr("a\0b", &mut buf).is_none());
        let max = "h".repeat(HOST_MAX);
        assert_eq!(
            host_cstr(&max, &mut buf).map(|c| c.to_bytes().len()),
            Some(HOST_MAX)
        );
        let over = "h".repeat(HOST_MAX + 1);
        assert!(host_cstr(&over, &mut buf).is_none());
    }

    #[test]
    fn pem_check() {
        assert!(pem_plausible(
            b"-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n"
        ));
        assert!(pem_plausible(b"\r\n  -----BEGIN CERTIFICATE-----\n"));
        assert!(!pem_plausible(b""));
        assert!(!pem_plausible(b"   \n"));
        assert!(!pem_plausible(b"-----BEGIN PRIVATE KEY-----\n"));
        assert!(!pem_plausible(b"-----BEGIN CERTIFICATE-----\n\0"));
        assert!(!pem_plausible(b"MIIB-----BEGIN CERTIFICATE-----"));
    }

    #[test]
    fn words_are_little_endian_from_the_fill() {
        let mut n = 0u8;
        let mut counter = |b: &mut [u8]| {
            for x in b {
                n += 1;
                *x = n;
            }
        };
        assert_eq!(u32_from(&mut counter), 0x0403_0201);
        assert_eq!(u64_from(&mut counter), 0x0c0b_0a09_0807_0605);
    }
}
