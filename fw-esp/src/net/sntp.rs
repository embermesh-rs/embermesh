//! The clock task: an SNTP query to `pool.ntp.org` (UDP 123, 8 s) after each new address lease,
//! once however many broker sessions run (each waits for that first attempt). A valid answer
//! (checked by `em_app::uplink::sntp::sntp_parse`: mode, stratum, the echoed request stamp with
//! its random nonce, a time no earlier than 2026-03 and at most 20 years after the build) goes
//! to the role as an `SntpSample`; the role decides whether it signs with it. A failed attempt is
//! retried 30 s later, then doubling up to 10 minutes, until one succeeds for the lease, and the
//! queries go on on that schedule while a broker slot waits for a trusted clock or the role for
//! an answer that confirms the last one (`crate::pure::sntp_retry`).

/// The NTP server queried.
pub const NTP_HOST: &str = "pool.ntp.org";
/// Its UDP port.
pub const NTP_PORT: u16 = 123;
/// Longest wait for the name and the answer together.
pub const SNTP_TIMEOUT_MS: u64 = 8_000;

/// How often the clock task looks for a new lease.
pub const LEASE_POLL_MS: u64 = 250;

#[cfg(target_os = "none")]
pub(crate) use hw::clock_task;

#[cfg(target_os = "none")]
mod hw {
    use em_app::TestedRng;
    use em_app::uplink::UPLINK;
    use em_app::uplink::sntp::{SNTP_LEN, sntp_parse, sntp_request};
    use embassy_net::dns::DnsQueryType;
    use embassy_net::udp::{PacketMetadata, UdpSocket};
    use embassy_net::{IpAddress, IpEndpoint};
    use embassy_time::{Duration, Instant, Timer, with_timeout};
    use embermesh::uplink::{MAX_BROKERS, SlotState, SntpSample};
    use log::{info, warn};
    use meshcore::rng::Rng as _;

    use super::{LEASE_POLL_MS, NTP_HOST, NTP_PORT, SNTP_TIMEOUT_MS};
    use crate::chip::rng::EspEntropy;
    use crate::net::{NetStack, bind_gen, link_ready, note_heap, set_clock_gen};
    use crate::pure::sntp_retry::SntpRetry;

    /// Whether a broker slot waits for a trusted clock, or the role for a reading that confirms
    /// the last one.
    fn clock_wanted() -> bool {
        UPLINK.time_wanted() || (0..MAX_BROKERS).any(|i| UPLINK.slot_state(i) == SlotState::NoClock)
    }

    /// Runs an SNTP query for every new address lease and records the lease it tried
    /// (`crate::net::clock_gen`), which the connectors wait for; then retries on the schedule of
    /// [`SntpRetry`]. A time goes to the role through `UPLINK.post_sntp`.
    #[embassy_executor::task]
    pub(crate) async fn clock_task(
        stack: NetStack,
        bufs: &'static mut SntpBufs,
        mut rng: TestedRng<EspEntropy>,
    ) -> ! {
        let mut retry = SntpRetry::new();
        loop {
            // This task wakes every 250 ms for as long as the uplink runs: it also samples the
            // heap for `get uplink.heap`.
            note_heap();
            let lease = bind_gen();
            let now = Instant::now().as_millis();
            let up = link_ready() && stack.is_config_up();
            if !up || !retry.due(lease, now, clock_wanted()) {
                Timer::after(Duration::from_millis(LEASE_POLL_MS)).await;
                continue;
            }
            let ok = query(stack, bufs, &mut rng).await;
            retry.record(lease, Instant::now().as_millis(), ok);
            if !ok {
                warn!("sntp: next try in {} s", retry.wait_s());
            }
            // The first attempt of a lease releases the connectors, whatever its outcome.
            set_clock_gen(lease);
        }
    }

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

    /// Queries the NTP server once and posts the time to the role; whether it gave one. Never
    /// fails the caller. `rng` supplies the request's nonce (the fraction of its transmit
    /// stamp), which the server must echo: an off-path forger cannot guess it.
    async fn query(stack: NetStack, bufs: &mut SntpBufs, rng: &mut TestedRng<EspEntropy>) -> bool {
        let timeout = Duration::from_millis(SNTP_TIMEOUT_MS);
        let mut nonce = [0u8; 4];
        rng.fill_bytes(&mut nonce);
        let nonce = u32::from_le_bytes(nonce);
        match with_timeout(timeout, query_inner(stack, bufs, nonce)).await {
            Ok(Ok(sample)) => {
                info!("sntp: time {}", sample.unix_secs);
                UPLINK.post_sntp(sample);
                true
            }
            Ok(Err(f)) => {
                warn!("sntp: no time ({f:?})");
                false
            }
            Err(_) => {
                warn!("sntp: no answer in {} s", SNTP_TIMEOUT_MS / 1000);
                false
            }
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
