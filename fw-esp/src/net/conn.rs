//! [`EspConnector`]: the `em_app::uplink::Connector` over the WiFi stack.
//!
//! `wait_ready` returns once the WiFi task has the link up with a DHCP lease, after one SNTP
//! query for each new lease. `connect` resolves the host (IPv4 literal, else a DNS A query),
//! opens TCP and, for the TLS modes, runs the TLS 1.2 handshake ([`super::tls`]). Each step has
//! its own bound, and together they stay inside the session's 30 s connect bound.
//!
//! The stream is a [`TcpSocket`] or a TLS session over one; it borrows the connector's static
//! socket buffers (4 KiB receive, 2 KiB transmit), so one connection is open at a time.
//! Dropping it aborts the TCP connection at once: the session flushes its last packets first.

/// Longest DNS lookup.
pub const DNS_TIMEOUT_MS: u64 = 8_000;
/// Longest TCP connect.
pub const TCP_TIMEOUT_MS: u64 = 8_000;
/// A connection that receives nothing (not even an ACK) for this long is aborted. MQTT's
/// keepalive answers every 45 s.
pub const SOCKET_TIMEOUT_MS: u64 = 90_000;
/// TCP receive buffer.
pub const TCP_RX: usize = 4096;
/// TCP transmit buffer.
pub const TCP_TX: usize = 2048;

/// Parses `host` as a dotted IPv4 literal (`a.b.c.d`, each 0..=255, no leading `+`).
pub fn ipv4_literal(host: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = host.split('.');
    for o in &mut out {
        let p = parts.next()?;
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *o = p.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

#[cfg(target_os = "none")]
pub use hw::{EspConnector, EspReader, EspStream, EspWriter};

#[cfg(target_os = "none")]
mod hw {
    extern crate alloc;

    use alloc::boxed::Box;
    use core::future::Future;
    use core::pin::Pin;
    use core::task::Poll;

    use em_app::TestedRng;
    use em_app::uplink::{Connector, NetError, Service, SplitStream, Wire};
    use embassy_futures::poll_once;
    use embassy_net::dns::DnsQueryType;
    use embassy_net::tcp::{TcpReader, TcpSocket, TcpWriter};
    use embassy_net::{IpAddress, IpEndpoint, Ipv4Address};
    use embassy_time::{Duration, Timer, with_timeout};
    use embedded_io_async::{ErrorKind, ErrorType, Read, Write};
    use embermesh::uplink::TlsMode;
    use log::{info, warn};
    use mbedtls_rs::{Session, Tls};
    use static_cell::ConstStaticCell;

    use super::{DNS_TIMEOUT_MS, SOCKET_TIMEOUT_MS, TCP_RX, TCP_TIMEOUT_MS, TCP_TX, ipv4_literal};
    use crate::chip::rng::EspEntropy;
    use crate::net::sntp::{self, SntpBufs};
    use crate::net::tls::TcpConn;
    use crate::net::{NetStack, bind_gen, link_ready, tls};

    /// How often `wait_ready` looks at the link.
    const READY_POLL: Duration = Duration::from_millis(250);

    /// Maps an I/O error to its kind.
    fn kind<E: embedded_io_async::Error>(e: E) -> ErrorKind {
        e.kind()
    }

    /// One open connection: plain TCP or TLS over TCP.
    pub enum EspStream<'a> {
        /// Plaintext MQTT.
        Plain(TcpSocket<'a>),
        /// MQTT over TLS (handshake done).
        Tls(Session<'a, TcpConn<'a>>),
    }

    impl core::fmt::Debug for EspStream<'_> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str(match self {
                Self::Plain(_) => "EspStream::Plain",
                Self::Tls(_) => "EspStream::Tls",
            })
        }
    }

    impl ErrorType for EspStream<'_> {
        type Error = ErrorKind;
    }

    impl Read for EspStream<'_> {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
            match self {
                Self::Plain(s) => s.read(buf).await.map_err(kind),
                Self::Tls(s) => s.read(buf).await.map_err(kind),
            }
        }
    }

    impl Write for EspStream<'_> {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
            match self {
                Self::Plain(s) => s.write(buf).await.map_err(kind),
                Self::Tls(s) => s.write(buf).await.map_err(kind),
            }
        }

        async fn flush(&mut self) -> Result<(), ErrorKind> {
            match self {
                Self::Plain(s) => s.flush().await.map_err(kind),
                Self::Tls(s) => s.flush().await.map_err(kind),
            }
        }
    }

    /// A boxed I/O future (the TLS halves' types cannot be named, so they are reached through
    /// the object-safe traits below; one small allocation per read or write call).
    type BoxIo<'s, T> = Pin<Box<dyn Future<Output = Result<T, ErrorKind>> + 's>>;

    /// A read half behind a trait object.
    trait DynRead {
        fn read_dyn<'s>(&'s mut self, buf: &'s mut [u8]) -> BoxIo<'s, usize>;
    }

    impl<R: Read> DynRead for R {
        fn read_dyn<'s>(&'s mut self, buf: &'s mut [u8]) -> BoxIo<'s, usize> {
            Box::pin(async move { self.read(buf).await.map_err(kind) })
        }
    }

    /// A write half behind a trait object.
    trait DynWrite {
        fn write_dyn<'s>(&'s mut self, buf: &'s [u8]) -> BoxIo<'s, usize>;
        fn flush_dyn(&mut self) -> BoxIo<'_, ()>;
    }

    impl<W: Write> DynWrite for W {
        fn write_dyn<'s>(&'s mut self, buf: &'s [u8]) -> BoxIo<'s, usize> {
            Box::pin(async move { self.write(buf).await.map_err(kind) })
        }

        fn flush_dyn(&mut self) -> BoxIo<'_, ()> {
            Box::pin(async move { self.flush().await.map_err(kind) })
        }
    }

    /// The read half of an [`EspStream`]. The TLS half is cancel-safe once the handshake is
    /// done (mbedtls-rs keeps the partial record state in the half, not in the future).
    pub struct EspReader<'a>(ReadHalf<'a>);

    /// The write half of an [`EspStream`].
    pub struct EspWriter<'a>(WriteHalf<'a>);

    enum ReadHalf<'a> {
        /// Plain TCP.
        Plain(TcpReader<'a>),
        /// TLS.
        Tls(Box<dyn DynRead + 'a>),
        /// The split failed (a TLS session that was not connected): every read fails.
        Closed,
    }

    enum WriteHalf<'a> {
        /// Plain TCP.
        Plain(TcpWriter<'a>),
        /// TLS.
        Tls(Box<dyn DynWrite + 'a>),
        /// The split failed: every write fails.
        Closed,
    }

    impl core::fmt::Debug for EspReader<'_> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("EspReader")
        }
    }

    impl core::fmt::Debug for EspWriter<'_> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("EspWriter")
        }
    }

    impl ErrorType for EspReader<'_> {
        type Error = ErrorKind;
    }

    impl Service for EspWriter<'_> {}

    impl ErrorType for EspWriter<'_> {
        type Error = ErrorKind;
    }

    impl Read for EspReader<'_> {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
            match &mut self.0 {
                ReadHalf::Plain(r) => r.read(buf).await.map_err(kind),
                ReadHalf::Tls(r) => r.read_dyn(buf).await,
                ReadHalf::Closed => Err(ErrorKind::NotConnected),
            }
        }
    }

    impl Write for EspWriter<'_> {
        async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
            match &mut self.0 {
                WriteHalf::Plain(w) => w.write(buf).await.map_err(kind),
                WriteHalf::Tls(w) => w.write_dyn(buf).await,
                WriteHalf::Closed => Err(ErrorKind::NotConnected),
            }
        }

        async fn flush(&mut self) -> Result<(), ErrorKind> {
            match &mut self.0 {
                WriteHalf::Plain(w) => w.flush().await.map_err(kind),
                WriteHalf::Tls(w) => w.flush_dyn().await,
                WriteHalf::Closed => Err(ErrorKind::NotConnected),
            }
        }
    }

    impl SplitStream for EspStream<'_> {
        type Reader<'b>
            = EspReader<'b>
        where
            Self: 'b;
        type Writer<'b>
            = EspWriter<'b>
        where
            Self: 'b;

        fn split(&mut self) -> (EspReader<'_>, EspWriter<'_>) {
            match self {
                Self::Plain(s) => {
                    let (r, w) = s.split();
                    (
                        EspReader(ReadHalf::Plain(r)),
                        EspWriter(WriteHalf::Plain(w)),
                    )
                }
                // `connect` returns a session only after its handshake, so mbedtls-rs's split
                // (which first makes sure the session is connected) is ready on the first poll.
                Self::Tls(s) => match poll_once(s.split()) {
                    Poll::Ready(Ok((r, w))) => (
                        EspReader(ReadHalf::Tls(Box::new(r))),
                        EspWriter(WriteHalf::Tls(Box::new(w))),
                    ),
                    _ => {
                        warn!("tls: the session could not be split");
                        (EspReader(ReadHalf::Closed), EspWriter(WriteHalf::Closed))
                    }
                },
            }
        }
    }

    /// The connector: the stack, TLS, the socket buffers and the SNTP bookkeeping.
    pub struct EspConnector {
        stack: NetStack,
        tls: Tls<'static>,
        rx: &'static mut [u8; TCP_RX],
        tx: &'static mut [u8; TCP_TX],
        sntp: &'static mut SntpBufs,
        /// SNTP request nonces.
        nonce_rng: TestedRng<EspEntropy>,
        /// The lease SNTP last ran for.
        sntp_for: u32,
    }

    impl core::fmt::Debug for EspConnector {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("EspConnector")
                .field("ready", &self.is_ready())
                .finish_non_exhaustive()
        }
    }

    impl EspConnector {
        /// The connector over `stack` with `tls`, drawing SNTP nonces from `nonce_rng`; `None`
        /// on a second call (the socket buffers are one-time statics).
        pub(crate) fn new(
            stack: NetStack,
            tls: Tls<'static>,
            nonce_rng: TestedRng<EspEntropy>,
        ) -> Option<Self> {
            static RX: ConstStaticCell<[u8; TCP_RX]> = ConstStaticCell::new([0; TCP_RX]);
            static TX: ConstStaticCell<[u8; TCP_TX]> = ConstStaticCell::new([0; TCP_TX]);
            static SNTP: ConstStaticCell<SntpBufs> = ConstStaticCell::new(SntpBufs::new());
            Some(Self {
                stack,
                tls,
                rx: RX.try_take()?,
                tx: TX.try_take()?,
                sntp: SNTP.try_take()?,
                nonce_rng,
                sntp_for: 0,
            })
        }

        /// Resolves `host` to an IPv4 address.
        async fn resolve(&self, host: &str) -> Result<Ipv4Address, NetError> {
            if let Some([a, b, c, d]) = ipv4_literal(host) {
                return Ok(Ipv4Address::new(a, b, c, d));
            }
            let found = with_timeout(
                Duration::from_millis(DNS_TIMEOUT_MS),
                self.stack.dns_query(host, DnsQueryType::A),
            )
            .await
            .map_err(|_| NetError::Timeout)?
            .map_err(|e| {
                warn!("net: DNS lookup failed: {e:?}");
                NetError::Dns
            })?;
            found
                .iter()
                .map(|a| match a {
                    IpAddress::Ipv4(v4) => *v4,
                })
                .next()
                .ok_or(NetError::Dns)
        }
    }

    impl Connector for EspConnector {
        type Stream<'a> = EspStream<'a>;

        async fn wait_ready(&mut self) {
            while !self.is_ready() {
                Timer::after(READY_POLL).await;
            }
            let lease = bind_gen();
            if lease != self.sntp_for {
                self.sntp_for = lease;
                sntp::query(self.stack, self.sntp, &mut self.nonce_rng).await;
            }
        }

        fn is_ready(&self) -> bool {
            link_ready() && self.stack.is_config_up()
        }

        async fn connect(
            &mut self,
            host: &str,
            port: u16,
            wire: Wire,
            ca: &[u8],
        ) -> Result<EspStream<'_>, NetError> {
            let mode = match wire {
                Wire::Tcp => TlsMode::Plain,
                Wire::Tls { verify: false } => TlsMode::NoVerify,
                Wire::Tls { verify: true } => TlsMode::VerifyCa,
            };
            if !self.is_ready() {
                return Err(NetError::NotReady);
            }
            // A CA that can never parse fails before any connection is opened.
            if mode == TlsMode::VerifyCa && !tls::pem_plausible(ca) {
                warn!("net: no usable CA for the verified mode");
                return Err(NetError::CaInvalid);
            }
            let ip = self.resolve(host).await?;
            let mut sock = TcpSocket::new(self.stack, &mut self.rx[..], &mut self.tx[..]);
            sock.set_timeout(Some(Duration::from_millis(SOCKET_TIMEOUT_MS)));
            let remote = IpEndpoint::new(IpAddress::Ipv4(ip), port);
            match with_timeout(Duration::from_millis(TCP_TIMEOUT_MS), sock.connect(remote)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!("net: TCP connect to port {port} failed: {e:?}");
                    return Err(NetError::Connect);
                }
                Err(_) => {
                    warn!("net: TCP connect to port {port} timed out");
                    return Err(NetError::Timeout);
                }
            }
            info!("net: TCP connected to port {port}");
            match mode {
                TlsMode::Plain => Ok(EspStream::Plain(sock)),
                TlsMode::NoVerify | TlsMode::VerifyCa => tls::open(&self.tls, sock, host, mode, ca)
                    .await
                    .map(EspStream::Tls),
            }
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn ipv4_literals() {
        assert_eq!(ipv4_literal("10.0.20.191"), Some([10, 0, 20, 191]));
        assert_eq!(ipv4_literal("0.0.0.0"), Some([0, 0, 0, 0]));
        assert_eq!(ipv4_literal("255.255.255.255"), Some([255; 4]));
    }

    #[test]
    fn host_names_are_not_literals() {
        for h in [
            "",
            "broker.example",
            "1.2.3",
            "1.2.3.4.5",
            "256.1.1.1",
            "1..2.3",
            "+1.2.3.4",
            "1.2.3.4 ",
            "0001.2.3.4",
            "a.b.c.d",
        ] {
            assert_eq!(ipv4_literal(h), None, "{h:?}");
        }
    }
}
