//! The OTA hotspot's DHCP server task and the frame tap that feeds it.
//!
//! The DHCP logic ([`crate::pure::dhcp`]) needs the link-layer source address of each request,
//! which a UDP socket does not report. So [`DhcpTap`] wraps the access point's network
//! interface: every received frame that is an IPv4 UDP datagram to port 67, for the broadcast
//! address or the access point, is copied out with its Ethernet source address
//! ([`dhcp_request`]) into a small queue and hidden from the stack (it is handed an empty
//! frame, which it drops). The server task answers from the queue, passing the source address
//! and the access point's station list to the pure handler, and sends each reply to
//! `255.255.255.255:68` from a UDP socket bound to port 67.
//!
//! The frames come from any station on the access point and are untrusted: the parser checks
//! every length before it reads and never panics.

/// The DHCP server port.
pub const SERVER_PORT: u16 = 67;
/// The DHCP client port.
pub const CLIENT_PORT: u16 = 68;
/// The largest DHCP request kept (larger ones are dropped; real requests are about 300 bytes,
/// and a client without a lease must not send IP datagrams over 576 bytes).
pub const MAX_REQUEST: usize = 576;

const ETH_HEADER: usize = 14;
const ETHERTYPE_IPV4: [u8; 2] = [0x08, 0x00];
const IPV4_MIN_HEADER: usize = 20;
const PROTO_UDP: u8 = 17;
const UDP_HEADER: usize = 8;

/// The station's Ethernet source address and the DHCP payload, if `frame` is an Ethernet II
/// frame carrying an unfragmented IPv4 UDP datagram to [`SERVER_PORT`] addressed to
/// `255.255.255.255` or to `server`. `None` for anything else (the stack handles it).
pub fn dhcp_request(frame: &[u8], server: [u8; 4]) -> Option<([u8; 6], &[u8])> {
    let eth = frame.get(..ETH_HEADER)?;
    if eth[12..14] != ETHERTYPE_IPV4 {
        return None;
    }
    let mut src = [0u8; 6];
    src.copy_from_slice(&eth[6..12]);
    let ip = &frame[ETH_HEADER..];
    let ihl = usize::from(*ip.first()? & 0x0F) * 4;
    if ip[0] >> 4 != 4 || ihl < IPV4_MIN_HEADER || ip.len() < ihl {
        return None;
    }
    let total = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
    // More fragments, or a fragment offset: a fragment is never a whole request.
    let frag = u16::from_be_bytes([ip[6], ip[7]]);
    if total < ihl || total > ip.len() || frag & 0x3FFF != 0 || ip[9] != PROTO_UDP {
        return None;
    }
    let dst = [ip[16], ip[17], ip[18], ip[19]];
    if dst != [255; 4] && dst != server {
        return None;
    }
    let udp = &ip[ihl..total];
    let head = udp.get(..UDP_HEADER)?;
    if u16::from_be_bytes([head[2], head[3]]) != SERVER_PORT {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([head[4], head[5]]));
    if len < UDP_HEADER || len > udp.len() {
        return None;
    }
    Some((src, &udp[UDP_HEADER..len]))
}

#[cfg(target_os = "none")]
pub(crate) use hw::{DhcpTap, spawn};

#[cfg(target_os = "none")]
mod hw {
    use core::task::Context;

    use embassy_executor::Spawner;
    use embassy_net::driver::{Capabilities, Driver, HardwareAddress, LinkState, RxToken};
    use embassy_net::udp::{PacketMetadata, UdpSocket};
    use embassy_net::{IpEndpoint, Ipv4Address};
    use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
    use embassy_sync::channel::Channel;
    use esp_radio::wifi::Interface;
    use log::{debug, warn};

    use super::{CLIENT_PORT, MAX_REQUEST, SERVER_PORT, dhcp_request};
    use crate::net::softap::{AP_ADDR, with_state};
    use crate::net::{NetStack, StartError};
    use crate::pure::dhcp::{self, MAX_PACKET};

    /// One request taken off the air.
    struct Request {
        mac: [u8; 6],
        len: usize,
        data: [u8; MAX_REQUEST],
    }

    /// Requests waiting for the server task; more are dropped (clients retry).
    static REQUESTS: Channel<CriticalSectionRawMutex, Request, 2> = Channel::new();

    /// The access point's interface with the DHCP requests taken out (see the module docs).
    pub(crate) struct DhcpTap {
        inner: Interface,
    }

    impl DhcpTap {
        /// Wraps the access point's interface.
        pub(crate) fn new(inner: Interface) -> Self {
            Self { inner }
        }
    }

    /// A received frame; DHCP requests are taken out when it is consumed.
    pub(crate) struct TapRx<T>(T);

    impl<T: RxToken> RxToken for TapRx<T> {
        fn consume<R, F>(self, f: F) -> R
        where
            F: FnOnce(&mut [u8]) -> R,
        {
            self.0.consume(|frame| {
                let Some((mac, payload)) = dhcp_request(frame, AP_ADDR) else {
                    return f(frame);
                };
                if payload.len() <= MAX_REQUEST {
                    let mut req = Request {
                        mac,
                        len: payload.len(),
                        data: [0; MAX_REQUEST],
                    };
                    req.data[..payload.len()].copy_from_slice(payload);
                    if REQUESTS.try_send(req).is_err() {
                        debug!("dhcpd: queue full, request dropped");
                    }
                }
                // The stack sees an empty frame and drops it.
                f(&mut frame[..0])
            })
        }
    }

    impl Driver for DhcpTap {
        type RxToken<'a>
            = TapRx<<Interface as Driver>::RxToken<'a>>
        where
            Self: 'a;
        type TxToken<'a>
            = <Interface as Driver>::TxToken<'a>
        where
            Self: 'a;

        fn receive(
            &mut self,
            cx: &mut Context<'_>,
        ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
            Driver::receive(&mut self.inner, cx).map(|(rx, tx)| (TapRx(rx), tx))
        }

        fn transmit(&mut self, cx: &mut Context<'_>) -> Option<Self::TxToken<'_>> {
            Driver::transmit(&mut self.inner, cx)
        }

        fn link_state(&mut self, cx: &mut Context<'_>) -> LinkState {
            Driver::link_state(&mut self.inner, cx)
        }

        fn capabilities(&self) -> Capabilities {
            Driver::capabilities(&self.inner)
        }

        fn hardware_address(&self) -> HardwareAddress {
            Driver::hardware_address(&self.inner)
        }
    }

    /// The server's UDP buffers: replies only (requests come through the tap).
    struct UdpBufs {
        rx_meta: [PacketMetadata; 1],
        rx: [u8; 64],
        tx_meta: [PacketMetadata; 2],
        tx: [u8; 2 * MAX_PACKET],
    }

    /// Spawns the DHCP server task on `stack`.
    pub(crate) fn spawn(spawner: Spawner, stack: NetStack) -> Result<(), StartError> {
        // From the heap: the OTA mode only. Called once, by `softap::start_ap`.
        let bufs: &'static mut UdpBufs = crate::net::try_leak(UdpBufs {
            rx_meta: [PacketMetadata::EMPTY; 1],
            rx: [0; 64],
            tx_meta: [PacketMetadata::EMPTY; 2],
            tx: [0; 2 * MAX_PACKET],
        })
        .ok_or(StartError::NoMemory)?;
        spawner.spawn(dhcpd_task(stack, bufs).map_err(|_| StartError::Spawn)?);
        Ok(())
    }

    /// Answers the queued requests.
    #[embassy_executor::task]
    async fn dhcpd_task(stack: NetStack, bufs: &'static mut UdpBufs) -> ! {
        let mut sock = UdpSocket::new(
            stack,
            &mut bufs.rx_meta,
            &mut bufs.rx,
            &mut bufs.tx_meta,
            &mut bufs.tx,
        );
        if let Err(e) = sock.bind(SERVER_PORT) {
            warn!("dhcpd: cannot bind port {SERVER_PORT}: {e:?}; no DHCP");
            core::future::pending::<()>().await;
        }
        let to = IpEndpoint::new(Ipv4Address::BROADCAST.into(), CLIENT_PORT);
        let mut out = [0u8; MAX_PACKET];
        loop {
            let req = REQUESTS.receive().await;
            let reply = with_state(|s| {
                let stations = &s.stations;
                dhcp::handle(
                    &mut s.pool,
                    &req.data[..req.len],
                    req.mac,
                    &|m| stations.is_associated(m),
                    &mut out,
                )
            });
            if let Some((kind, n)) = reply {
                debug!("dhcpd: {kind:?}");
                if let Err(e) = sock.send_to(&out[..n], to).await {
                    warn!("dhcpd: reply not sent: {e:?}");
                }
            }
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use std::vec::Vec;

    use super::*;

    const MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
    const SERVER: [u8; 4] = [192, 168, 100, 1];

    /// An Ethernet II / IPv4 / UDP frame from `MAC` to `dst:dport` with `payload`.
    fn frame(dst: [u8; 4], dport: u16, payload: &[u8]) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&[0xFF; 6]);
        f.extend_from_slice(&MAC);
        f.extend_from_slice(&[0x08, 0x00]);
        let total = (20 + 8 + payload.len()) as u16;
        f.extend_from_slice(&[0x45, 0x00]);
        f.extend_from_slice(&total.to_be_bytes());
        f.extend_from_slice(&[0, 0, 0, 0, 64, 17, 0, 0]);
        f.extend_from_slice(&[0, 0, 0, 0]);
        f.extend_from_slice(&dst);
        f.extend_from_slice(&CLIENT_PORT.to_be_bytes());
        f.extend_from_slice(&dport.to_be_bytes());
        f.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
        f.extend_from_slice(&[0, 0]);
        f.extend_from_slice(payload);
        f
    }

    #[test]
    fn takes_requests_to_the_server_port() {
        let f = frame([255; 4], 67, b"dhcp body");
        assert_eq!(dhcp_request(&f, SERVER), Some((MAC, &b"dhcp body"[..])));
        let f = frame(SERVER, 67, b"renew");
        assert_eq!(dhcp_request(&f, SERVER), Some((MAC, &b"renew"[..])));
        // Ethernet padding after the datagram is not payload.
        let mut f = frame([255; 4], 67, b"x");
        f.extend_from_slice(&[0; 20]);
        assert_eq!(dhcp_request(&f, SERVER), Some((MAC, &b"x"[..])));
        // Empty payload.
        let f = frame([255; 4], 67, b"");
        assert_eq!(dhcp_request(&f, SERVER), Some((MAC, &b""[..])));
    }

    #[test]
    fn leaves_everything_else_to_the_stack() {
        assert_eq!(dhcp_request(&frame([255; 4], 68, b"x"), SERVER), None);
        assert_eq!(dhcp_request(&frame([255; 4], 80, b"x"), SERVER), None);
        assert_eq!(dhcp_request(&frame([10, 0, 0, 1], 67, b"x"), SERVER), None);
        // Not IPv4 (ARP).
        let mut f = frame([255; 4], 67, b"x");
        f[12..14].copy_from_slice(&[0x08, 0x06]);
        assert_eq!(dhcp_request(&f, SERVER), None);
        // Not UDP.
        let mut f = frame([255; 4], 67, b"x");
        f[14 + 9] = 6;
        assert_eq!(dhcp_request(&f, SERVER), None);
        // IPv6 version nibble.
        let mut f = frame([255; 4], 67, b"x");
        f[14] = 0x65;
        assert_eq!(dhcp_request(&f, SERVER), None);
    }

    #[test]
    fn refuses_fragments() {
        let mut f = frame([255; 4], 67, b"x");
        f[14 + 6] = 0x20; // more fragments
        assert_eq!(dhcp_request(&f, SERVER), None);
        let mut f = frame([255; 4], 67, b"x");
        f[14 + 7] = 0x01; // offset 8
        assert_eq!(dhcp_request(&f, SERVER), None);
        // Don't-fragment alone is fine.
        let mut f = frame([255; 4], 67, b"x");
        f[14 + 6] = 0x40;
        assert!(dhcp_request(&f, SERVER).is_some());
    }

    #[test]
    fn honours_ip_options() {
        let mut f = frame([255; 4], 67, b"opt");
        // Insert 4 bytes of options (IHL 6) and fix the total length.
        f[14] = 0x46;
        let total = u16::from_be_bytes([f[16], f[17]]) + 4;
        f[16..18].copy_from_slice(&total.to_be_bytes());
        f.splice(34..34, [1, 1, 1, 0]);
        assert_eq!(dhcp_request(&f, SERVER), Some((MAC, &b"opt"[..])));
    }

    #[test]
    fn never_reads_past_a_truncated_frame() {
        let f = frame([255; 4], 67, b"payload");
        for n in 0..f.len() {
            // Every prefix is either refused or parsed inside its bounds.
            if let Some((_, p)) = dhcp_request(&f[..n], SERVER) {
                assert!(p.len() < 7);
            }
        }
        // Lengths that claim more than the frame holds.
        let mut f = frame([255; 4], 67, b"x");
        f[16..18].copy_from_slice(&1000u16.to_be_bytes());
        assert_eq!(dhcp_request(&f, SERVER), None);
        let mut f = frame([255; 4], 67, b"x");
        let udp_len = 14 + 20 + 4;
        f[udp_len..udp_len + 2].copy_from_slice(&500u16.to_be_bytes());
        assert_eq!(dhcp_request(&f, SERVER), None);
        let mut f = frame([255; 4], 67, b"x");
        f[udp_len..udp_len + 2].copy_from_slice(&7u16.to_be_bytes());
        assert_eq!(dhcp_request(&f, SERVER), None);
        // IHL below 5, total below the header.
        let mut f = frame([255; 4], 67, b"x");
        f[14] = 0x44;
        assert_eq!(dhcp_request(&f, SERVER), None);
        let mut f = frame([255; 4], 67, b"x");
        f[16..18].copy_from_slice(&10u16.to_be_bytes());
        assert_eq!(dhcp_request(&f, SERVER), None);
        // IHL 15 in a short frame.
        let mut f = frame([255; 4], 67, b"x");
        f[14] = 0x4F;
        assert_eq!(dhcp_request(&f, SERVER), None);
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let mut x: u32 = 0x1234_5678;
        for len in 0..200 {
            let mut v = Vec::with_capacity(len);
            for _ in 0..len {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                v.push(x as u8);
            }
            if len > 14 {
                v[12] = 8;
                v[13] = 0;
            }
            let _ = dhcp_request(&v, SERVER);
        }
    }
}
