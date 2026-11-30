//! One SNTP query to `pool.ntp.org` (UDP 123, 8 s), after each new address lease. A valid
//! answer (checked by `em_app::uplink::sntp::sntp_parse`: mode, stratum, the echoed request
//! stamp with its random nonce, a time no earlier than 2025 and at most 20 years after the
//! build) goes to the role as an `SntpSample`; a failure is logged and otherwise ignored (the
//! mesh time sync can still set the clock).

/// The NTP server queried.
pub const NTP_HOST: &str = "pool.ntp.org";
/// Its UDP port.
pub const NTP_PORT: u16 = 123;
/// Longest wait for the name and the answer together.
pub const SNTP_TIMEOUT_MS: u64 = 8_000;

#[cfg(target_os = "none")]
pub(crate) use hw::query;

#[cfg(target_os = "none")]
mod hw {
    use em_app::TestedRng;
    use em_app::uplink::UPLINK;
    use em_app::uplink::sntp::{SNTP_LEN, sntp_parse, sntp_request};
    use embassy_net::dns::DnsQueryType;
    use embassy_net::udp::{PacketMetadata, UdpSocket};
    use embassy_net::{IpAddress, IpEndpoint};
    use embassy_time::{Duration, Instant, with_timeout};
    use embermesh::uplink::SntpSample;
    use log::{info, warn};
    use meshcore::rng::Rng as _;

    use super::{NTP_HOST, NTP_PORT, SNTP_TIMEOUT_MS};
    use crate::chip::rng::EspEntropy;
    use crate::net::NetStack;

    /// The UDP socket's buffers (one packet each way).
    pub(crate) struct SntpBufs {
        rx_meta: [PacketMetadata; 1],
        rx: [u8; 64],
        tx_meta: [PacketMetadata; 1],
        tx: [u8; 64],
    }

    impl SntpBufs {
        /// Empty buffers.
        pub(crate) const fn new() -> Self {
            Self {
                rx_meta: [PacketMetadata::EMPTY; 1],
                rx: [0; 64],
                tx_meta: [PacketMetadata::EMPTY; 1],
                tx: [0; 64],
            }
        }
    }

    /// Why a query gave no time.
    #[derive(Debug)]
    enum Failure {
        Dns,
        Socket,
        Send,
        Receive,
        Invalid,
    }

    /// Queries the NTP server once and posts the time to the role. Never fails the caller.
    /// `rng` supplies the request's nonce (the fraction of its transmit stamp), which the
    /// server must echo: an off-path forger cannot guess it.
    pub(crate) async fn query(
        stack: NetStack,
        bufs: &mut SntpBufs,
        rng: &mut TestedRng<EspEntropy>,
    ) {
        let timeout = Duration::from_millis(SNTP_TIMEOUT_MS);
        let mut nonce = [0u8; 4];
        rng.fill_bytes(&mut nonce);
        let nonce = u32::from_le_bytes(nonce);
        match with_timeout(timeout, query_inner(stack, bufs, nonce)).await {
            Ok(Ok(sample)) => {
                info!("sntp: time {}", sample.unix_secs);
                UPLINK.post_sntp(sample);
            }
            Ok(Err(f)) => warn!("sntp: no time ({f:?})"),
            Err(_) => warn!("sntp: no answer in {} s", SNTP_TIMEOUT_MS / 1000),
        }
    }

    async fn query_inner(
        stack: NetStack,
        bufs: &mut SntpBufs,
        nonce: u32,
    ) -> Result<SntpSample, Failure> {
        let addrs = stack
            .dns_query(NTP_HOST, DnsQueryType::A)
            .await
            .map_err(|_| Failure::Dns)?;
        let server: IpAddress = *addrs.first().ok_or(Failure::Dns)?;
        let mut sock = UdpSocket::new(
            stack,
            &mut bufs.rx_meta,
            &mut bufs.rx,
            &mut bufs.tx_meta,
            &mut bufs.tx,
        );
        sock.bind(0).map_err(|_| Failure::Socket)?;
        // The stamp only has to come back as the originate time: the uptime and the nonce do.
        let sent = Instant::now().as_secs() as u32;
        let mut pkt = [0u8; SNTP_LEN];
        let origin = sntp_request(&mut pkt, sent, nonce);
        let to = IpEndpoint::new(server, NTP_PORT);
        sock.send_to(&pkt, to).await.map_err(|_| Failure::Send)?;
        let mut resp = [0u8; SNTP_LEN];
        loop {
            let (n, meta) = sock
                .recv_from(&mut resp)
                .await
                .map_err(|_| Failure::Receive)?;
            // Only the server's answer counts; anything else on the port is dropped.
            if meta.endpoint != to {
                continue;
            }
            let at_ms = Instant::now().as_millis() as u32;
            let unix_secs =
                sntp_parse(&resp[..n], &origin, crate::BUILD_EPOCH).ok_or(Failure::Invalid)?;
            return Ok(SntpSample { unix_secs, at_ms });
        }
    }
}

#[cfg(target_os = "none")]
pub(crate) use hw::SntpBufs;
