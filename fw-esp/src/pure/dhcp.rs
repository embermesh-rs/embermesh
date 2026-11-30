//! A minimal DHCP server (RFC 2131) for the OTA hotspot: a /24 with a fixed pool of
//! [`POOL_SIZE`] leases. Pure, `no_std`, no heap, no clock: the caller sends the reply the
//! packet functions return, to the broadcast address (the broadcast flag is honoured by always
//! broadcasting), and calls [`Pool::clear`] when the access point restarts.
//!
//! Handled: DISCOVER (answered with an OFFER) and REQUEST (ACK or NAK). Everything else
//! (DECLINE, RELEASE, INFORM, replies, bad or truncated packets) is ignored. The options sent
//! are the subnet mask, the router (the server itself), the lease time and the server id; there
//! is no DNS option on purpose (the hotspot has no route out). The input is untrusted and
//! [`handle`] never panics.
//!
//! Leases have no expiry (the lease time only tells the client); with 8 leases and an access
//! point that takes 4 stations, a MAC that is back gets its old address, and addresses that were
//! only offered (never requested) are given up first when the pool is full.

/// Number of addresses the pool leases.
pub const POOL_SIZE: usize = 8;
/// Host number (last octet) of the first leased address.
pub const FIRST_HOST: u8 = 10;
/// Lease time handed to clients, seconds.
pub const LEASE_SECS: u32 = 3600;
/// Size of the reply buffer, and the largest reply.
pub const MAX_PACKET: usize = 576;

const SUBNET_MASK: [u8; 4] = [255, 255, 255, 0];
/// Fixed part of a BOOTP packet (236 bytes) plus the magic cookie.
const FIXED_LEN: usize = 240;
/// Replies are padded to the classic BOOTP minimum, which some old clients insist on.
const MIN_REPLY: usize = 300;
const COOKIE: [u8; 4] = [0x63, 0x82, 0x53, 0x63];
const BROADCAST_FLAG: u16 = 0x8000;

const OPT_PAD: u8 = 0;
const OPT_SUBNET_MASK: u8 = 1;
const OPT_ROUTER: u8 = 3;
const OPT_REQUESTED_IP: u8 = 50;
const OPT_LEASE_TIME: u8 = 51;
const OPT_MSG_TYPE: u8 = 53;
const OPT_SERVER_ID: u8 = 54;
const OPT_END: u8 = 255;

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;

/// What [`handle`] answers with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// DHCPOFFER, to a DISCOVER.
    Offer,
    /// DHCPACK, to a REQUEST.
    Ack,
    /// DHCPNAK, to a REQUEST for an address that cannot be had.
    Nak,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lease {
    mac: [u8; 6],
    /// Offered, not yet requested: may be given up when the pool is full.
    tentative: bool,
}

/// The address pool: the server's own address and which MAC holds which of the leased addresses.
/// The server must be in a /24 and its last octet below [`FIRST_HOST`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pool {
    server: [u8; 4],
    leases: [Option<Lease>; POOL_SIZE],
}

impl Pool {
    /// An empty pool in the /24 of `server`, leasing `x.y.z.10` to `x.y.z.17`.
    pub const fn new(server: [u8; 4]) -> Self {
        Self {
            server,
            leases: [None; POOL_SIZE],
        }
    }

    /// The server's address.
    pub const fn server(&self) -> [u8; 4] {
        self.server
    }

    /// Drops every lease.
    pub fn clear(&mut self) {
        self.leases = [None; POOL_SIZE];
    }

    /// The address leased (or offered) to `mac`, if any.
    pub fn lease_of(&self, mac: &[u8; 6]) -> Option<[u8; 4]> {
        self.leases
            .iter()
            .position(|l| l.is_some_and(|l| l.mac == *mac))
            .map(|i| self.ip_of(i))
    }

    /// Number of addresses leased or offered.
    pub fn in_use(&self) -> usize {
        self.leases.iter().flatten().count()
    }

    fn ip_of(&self, slot: usize) -> [u8; 4] {
        let host = FIRST_HOST.saturating_add(u8::try_from(slot).unwrap_or(u8::MAX));
        [self.server[0], self.server[1], self.server[2], host]
    }

    fn slot_of(&self, ip: [u8; 4]) -> Option<usize> {
        if ip[..3] != self.server[..3] {
            return None;
        }
        let slot = usize::from(ip[3].checked_sub(FIRST_HOST)?);
        (slot < POOL_SIZE).then_some(slot)
    }

    /// Frees the lease of a station that left (disassociated), if it has one.
    pub fn release(&mut self, mac: &[u8; 6]) {
        for l in &mut self.leases {
            if l.is_some_and(|l| l.mac == *mac) {
                *l = None;
            }
        }
    }

    /// The slot for a DISCOVER: the MAC's own, else a free one, else one whose MAC is gone, else
    /// an unconfirmed offer.
    fn offer_slot(&mut self, mac: [u8; 6], assoc: &dyn Fn(&[u8; 6]) -> bool) -> Option<usize> {
        let slot = self
            .leases
            .iter()
            .position(|l| l.is_some_and(|l| l.mac == mac))
            .or_else(|| self.leases.iter().position(Option::is_none))
            .or_else(|| {
                self.leases
                    .iter()
                    .position(|l| l.is_some_and(|l| !assoc(&l.mac)))
            })
            .or_else(|| {
                self.leases
                    .iter()
                    .position(|l| l.is_some_and(|l| l.tentative))
            })?;
        let tentative = self.leases[slot].is_none_or(|l| l.tentative);
        self.leases[slot] = Some(Lease { mac, tentative });
        Some(slot)
    }

    /// Binds `slot` to `mac` for good, unless another MAC that is still associated holds it.
    /// Frees the MAC's other slots.
    fn bind(&mut self, slot: usize, mac: [u8; 6], assoc: &dyn Fn(&[u8; 6]) -> bool) -> bool {
        if self.leases[slot].is_some_and(|l| l.mac != mac && assoc(&l.mac)) {
            return false;
        }
        for l in &mut self.leases {
            if l.is_some_and(|l| l.mac == mac) {
                *l = None;
            }
        }
        self.leases[slot] = Some(Lease {
            mac,
            tentative: false,
        });
        true
    }
}

/// The fields of a request this server looks at.
struct Request {
    msg_type: u8,
    mac: [u8; 6],
    xid: [u8; 4],
    flags: [u8; 2],
    ciaddr: [u8; 4],
    giaddr: [u8; 4],
    chaddr: [u8; 16],
    requested_ip: Option<[u8; 4]>,
    server_id: Option<[u8; 4]>,
}

fn parse_request(req: &[u8]) -> Option<Request> {
    if req.len() < FIXED_LEN {
        return None;
    }
    // op = BOOTREQUEST, htype = Ethernet, hlen = 6, then the magic cookie.
    if req[0] != 1 || req[1] != 1 || req[2] != 6 || req[236..240] != COOKIE {
        return None;
    }
    let word = |at: usize| -> [u8; 4] { [req[at], req[at + 1], req[at + 2], req[at + 3]] };
    let mut chaddr = [0u8; 16];
    chaddr.copy_from_slice(&req[28..44]);
    let mut mac = [0u8; 6];
    mac.copy_from_slice(&req[28..34]);

    let mut msg_type = None;
    let mut requested_ip = None;
    let mut server_id = None;
    let mut opts = &req[FIXED_LEN..];
    loop {
        let (&code, rest) = opts.split_first()?; // no END: truncated
        match code {
            OPT_END => break,
            OPT_PAD => opts = rest,
            _ => {
                let (&len, rest) = rest.split_first()?;
                let len = usize::from(len);
                if rest.len() < len {
                    return None; // the option runs past the packet
                }
                let (val, rest) = rest.split_at(len);
                match (code, val) {
                    (OPT_MSG_TYPE, &[t]) => msg_type = Some(t),
                    (OPT_REQUESTED_IP, &[a, b, c, d]) => requested_ip = Some([a, b, c, d]),
                    (OPT_SERVER_ID, &[a, b, c, d]) => server_id = Some([a, b, c, d]),
                    _ => {}
                }
                opts = rest;
            }
        }
    }
    Some(Request {
        msg_type: msg_type?,
        mac,
        xid: word(4),
        flags: [req[10], req[11]],
        ciaddr: word(12),
        giaddr: word(24),
        chaddr,
        requested_ip,
        server_id,
    })
}

/// Handles one DHCP packet from the station `src_mac` (the link-layer source, from the access
/// point; the packet's own `chaddr` is client-controlled and must match it, else the packet is
/// ignored). `is_associated` tells whether a MAC is still associated with the access point: when
/// the pool is full, leases of departed stations are reclaimed. Returns the kind of reply and its length in `out`, or `None` if the
/// packet is to be ignored (not a DISCOVER or REQUEST, malformed, meant for another server, or no
/// address left for a DISCOVER). Never panics.
pub fn handle(
    pool: &mut Pool,
    req: &[u8],
    src_mac: [u8; 6],
    is_associated: &dyn Fn(&[u8; 6]) -> bool,
    out: &mut [u8; MAX_PACKET],
) -> Option<(Reply, usize)> {
    let r = parse_request(req)?;
    if r.mac != src_mac {
        return None; // a forged chaddr
    }
    let (kind, yiaddr) = match r.msg_type {
        DISCOVER => {
            let slot = pool.offer_slot(r.mac, is_associated)?;
            (Reply::Offer, pool.ip_of(slot))
        }
        REQUEST => {
            if r.server_id.is_some_and(|s| s != pool.server) {
                return None; // the client chose another server
            }
            let wanted = r.requested_ip.or((r.ciaddr != [0; 4]).then_some(r.ciaddr));
            match wanted
                .and_then(|ip| pool.slot_of(ip))
                .filter(|&slot| pool.bind(slot, r.mac, is_associated))
            {
                Some(slot) => (Reply::Ack, pool.ip_of(slot)),
                None => (Reply::Nak, [0; 4]),
            }
        }
        _ => return None,
    };
    Some((kind, build_reply(pool, &r, kind, yiaddr, out)))
}

fn build_reply(
    pool: &Pool,
    r: &Request,
    kind: Reply,
    yiaddr: [u8; 4],
    out: &mut [u8; MAX_PACKET],
) -> usize {
    out.fill(0);
    out[0] = 2; // BOOTREPLY
    out[1] = 1;
    out[2] = 6;
    out[4..8].copy_from_slice(&r.xid);
    let mut flags = u16::from_be_bytes(r.flags);
    if kind == Reply::Nak {
        flags |= BROADCAST_FLAG; // RFC 2131 4.3.2: a NAK without relay is broadcast
    }
    out[10..12].copy_from_slice(&flags.to_be_bytes());
    if kind == Reply::Ack {
        out[12..16].copy_from_slice(&r.ciaddr);
    }
    out[16..20].copy_from_slice(&yiaddr);
    out[20..24].copy_from_slice(&pool.server);
    out[24..28].copy_from_slice(&r.giaddr);
    out[28..44].copy_from_slice(&r.chaddr);
    out[236..240].copy_from_slice(&COOKIE);

    let mut at = FIXED_LEN;
    let mut put = |code: u8, val: &[u8]| {
        out[at] = code;
        out[at + 1] = val.len() as u8; // at most 4
        out[at + 2..at + 2 + val.len()].copy_from_slice(val);
        at += 2 + val.len();
    };
    let msg = match kind {
        Reply::Offer => OFFER,
        Reply::Ack => ACK,
        Reply::Nak => NAK,
    };
    put(OPT_MSG_TYPE, &[msg]);
    put(OPT_SERVER_ID, &pool.server);
    if kind != Reply::Nak {
        put(OPT_LEASE_TIME, &LEASE_SECS.to_be_bytes());
        put(OPT_SUBNET_MASK, &SUBNET_MASK);
        put(OPT_ROUTER, &pool.server);
    }
    out[at] = OPT_END;
    (at + 1).max(MIN_REPLY)
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;
    use std::vec::Vec;

    const SERVER: [u8; 4] = [192, 168, 100, 1];
    const MAC: [u8; 6] = [0x00, 0x0b, 0x82, 0x01, 0xfc, 0x42];

    /// A client packet like RFC 2131's examples: `opts` after the cookie (END appended).
    fn packet(mac: [u8; 6], ciaddr: [u8; 4], opts: &[u8]) -> Vec<u8> {
        let mut p = std::vec![0u8; FIXED_LEN];
        p[0] = 1;
        p[1] = 1;
        p[2] = 6;
        p[4..8].copy_from_slice(&[0x39, 0x03, 0xF3, 0x26]);
        p[10] = 0x80; // broadcast flag
        p[12..16].copy_from_slice(&ciaddr);
        p[28..34].copy_from_slice(&mac);
        p[236..240].copy_from_slice(&COOKIE);
        p.extend_from_slice(opts);
        p.push(OPT_END);
        p
    }

    fn discover(mac: [u8; 6]) -> Vec<u8> {
        // 53=DISCOVER, 61 client id, 55 parameter request list.
        packet(
            mac,
            [0; 4],
            &[53, 1, 1, 61, 3, 1, 0xAA, 0xBB, 55, 3, 1, 3, 6],
        )
    }

    fn request(mac: [u8; 6], ip: [u8; 4], server: Option<[u8; 4]>) -> Vec<u8> {
        let mut o = std::vec![53, 1, 3, 50, 4, ip[0], ip[1], ip[2], ip[3]];
        if let Some(s) = server {
            o.extend_from_slice(&[54, 4, s[0], s[1], s[2], s[3]]);
        }
        packet(mac, [0; 4], &o)
    }

    fn mac_of(req: &[u8]) -> [u8; 6] {
        let mut m = [0u8; 6];
        if let Some(s) = req.get(28..34) {
            m.copy_from_slice(s);
        }
        m
    }

    fn run(pool: &mut Pool, req: &[u8]) -> Option<(Reply, std::boxed::Box<[u8; MAX_PACKET]>)> {
        let mut out = std::boxed::Box::new([0xEEu8; MAX_PACKET]);
        let (k, n) = handle(pool, req, mac_of(req), &|_| true, &mut out)?;
        assert!((MIN_REPLY..=MAX_PACKET).contains(&n));
        assert!(out[n..].iter().all(|&b| b == 0), "tail is zeroed");
        Some((k, out))
    }

    fn options(out: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut v = Vec::new();
        let mut o = &out[FIXED_LEN..];
        while o[0] != OPT_END {
            let len = usize::from(o[1]);
            v.push((o[0], o[2..2 + len].to_vec()));
            o = &o[2 + len..];
        }
        v
    }

    fn opt(out: &[u8], code: u8) -> Option<Vec<u8>> {
        options(out).into_iter().find(|o| o.0 == code).map(|o| o.1)
    }

    #[test]
    fn discover_gets_an_offer() {
        let mut pool = Pool::new(SERVER);
        let (k, out) = run(&mut pool, &discover(MAC)).unwrap();
        assert_eq!(k, Reply::Offer);
        assert_eq!(out[0], 2);
        assert_eq!(&out[1..3], &[1, 6]);
        assert_eq!(&out[4..8], &[0x39, 0x03, 0xF3, 0x26], "xid echoed");
        assert_eq!(&out[10..12], &[0x80, 0], "flags echoed");
        assert_eq!(&out[12..16], &[0; 4]);
        assert_eq!(&out[16..20], &[192, 168, 100, 10]);
        assert_eq!(&out[20..24], &SERVER);
        assert_eq!(&out[28..34], &MAC);
        assert_eq!(&out[236..240], &COOKIE);
        assert_eq!(opt(&*out, 53), Some(std::vec![2]));
        assert_eq!(opt(&*out, 54), Some(SERVER.to_vec()));
        assert_eq!(opt(&*out, 51), Some(3600u32.to_be_bytes().to_vec()));
        assert_eq!(opt(&*out, 1), Some(std::vec![255, 255, 255, 0]));
        assert_eq!(opt(&*out, 3), Some(SERVER.to_vec()));
        assert_eq!(opt(&*out, 6), None, "no DNS");
        assert_eq!(options(&*out).len(), 5);
    }

    #[test]
    fn rfc_2131_selecting_exchange() {
        let mut pool = Pool::new(SERVER);
        let (_, offer) = run(&mut pool, &discover(MAC)).unwrap();
        let ip = [offer[16], offer[17], offer[18], offer[19]];
        let (k, ack) = run(&mut pool, &request(MAC, ip, Some(SERVER))).unwrap();
        assert_eq!(k, Reply::Ack);
        assert_eq!(&ack[16..20], &ip);
        assert_eq!(opt(&*ack, 53), Some(std::vec![5]));
        assert_eq!(opt(&*ack, 51), Some(3600u32.to_be_bytes().to_vec()));
        assert_eq!(pool.lease_of(&MAC), Some(ip));
    }

    #[test]
    fn renewing_uses_ciaddr() {
        let mut pool = Pool::new(SERVER);
        let ip = [192, 168, 100, 12];
        let p = packet(MAC, ip, &[53, 1, 3]);
        let (k, ack) = run(&mut pool, &p).unwrap();
        assert_eq!(k, Reply::Ack);
        assert_eq!(&ack[12..16], &ip, "ciaddr echoed in an ACK");
        assert_eq!(&ack[16..20], &ip);
    }

    #[test]
    fn init_reboot_known_and_unknown() {
        let mut pool = Pool::new(SERVER);
        // Not leased to anyone, in range: bound.
        let (k, _) = run(&mut pool, &request(MAC, [192, 168, 100, 11], None)).unwrap();
        assert_eq!(k, Reply::Ack);
        // Another MAC asks for the same one.
        let other = [2, 0, 0, 0, 0, 1];
        let (k, nak) = run(&mut pool, &request(other, [192, 168, 100, 11], None)).unwrap();
        assert_eq!(k, Reply::Nak);
        assert_eq!(&nak[16..20], &[0; 4]);
        assert_eq!(&nak[10..12], &[0x80, 0]);
        assert_eq!(opt(&*nak, 53), Some(std::vec![6]));
        assert_eq!(opt(&*nak, 54), Some(SERVER.to_vec()));
        assert_eq!(options(&*nak).len(), 2);
    }

    #[test]
    fn nak_for_out_of_pool_and_missing_addresses() {
        let mut pool = Pool::new(SERVER);
        for ip in [
            [192, 168, 100, 9],
            [192, 168, 100, 18],
            [192, 168, 100, 1],
            [192, 168, 100, 0],
            [192, 168, 100, 255],
            [10, 0, 0, 10],
            [192, 168, 101, 10],
            [0, 0, 0, 0],
        ] {
            let (k, _) = run(&mut pool, &request(MAC, ip, None)).unwrap();
            assert_eq!(k, Reply::Nak, "{ip:?}");
        }
        let (k, _) = run(&mut pool, &packet(MAC, [0; 4], &[53, 1, 3])).unwrap();
        assert_eq!(k, Reply::Nak, "no address at all");
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn request_for_another_server_is_ignored() {
        let mut pool = Pool::new(SERVER);
        let r = request(MAC, [192, 168, 100, 10], Some([192, 168, 100, 2]));
        assert!(run(&mut pool, &r).is_none());
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn same_mac_keeps_its_address() {
        let mut pool = Pool::new(SERVER);
        let a = [2, 0, 0, 0, 0, 0xA];
        let b = [2, 0, 0, 0, 0, 0xB];
        let ip_a = run(&mut pool, &discover(a)).unwrap().1[16..20].to_vec();
        let ip_b = run(&mut pool, &discover(b)).unwrap().1[16..20].to_vec();
        assert_eq!(ip_a, [192, 168, 100, 10]);
        assert_eq!(ip_b, [192, 168, 100, 11]);
        for _ in 0..5 {
            assert_eq!(run(&mut pool, &discover(a)).unwrap().1[16..20], ip_a[..]);
            assert_eq!(run(&mut pool, &discover(b)).unwrap().1[16..20], ip_b[..]);
        }
        assert_eq!(pool.in_use(), 2);
        // After an ACK too.
        run(&mut pool, &request(a, [192, 168, 100, 10], Some(SERVER))).unwrap();
        assert_eq!(run(&mut pool, &discover(a)).unwrap().1[16..20], ip_a[..]);
        // A MAC that asks for a different free address gives up the old one.
        let (k, _) = run(&mut pool, &request(a, [192, 168, 100, 15], None)).unwrap();
        assert_eq!(k, Reply::Ack);
        assert_eq!(pool.lease_of(&a), Some([192, 168, 100, 15]));
        assert_eq!(pool.in_use(), 2);
    }

    #[test]
    fn exhaustion() {
        let mut pool = Pool::new(SERVER);
        let macs: Vec<[u8; 6]> = (0..POOL_SIZE as u8 + 1)
            .map(|i| [2, 0, 0, 0, 1, i])
            .collect();
        let mut ips = Vec::new();
        for m in &macs[..POOL_SIZE] {
            let (_, offer) = run(&mut pool, &discover(*m)).unwrap();
            let ip = [offer[16], offer[17], offer[18], offer[19]];
            assert!(!ips.contains(&ip));
            ips.push(ip);
            // Bind them all for good.
            let (k, _) = run(&mut pool, &request(*m, ip, Some(SERVER))).unwrap();
            assert_eq!(k, Reply::Ack);
        }
        assert_eq!(ips[0], [192, 168, 100, 10]);
        assert_eq!(ips[7], [192, 168, 100, 17]);
        // The ninth gets nothing, and a REQUEST for a taken address is a NAK.
        assert!(run(&mut pool, &discover(macs[8])).is_none());
        let (k, _) = run(&mut pool, &request(macs[8], ips[3], None)).unwrap();
        assert_eq!(k, Reply::Nak);
        // Known MACs are still served.
        assert_eq!(
            run(&mut pool, &discover(macs[3])).unwrap().1[16..20],
            ips[3][..]
        );
        // After clear() the newcomer fits.
        pool.clear();
        assert_eq!(pool.in_use(), 0);
        assert!(run(&mut pool, &discover(macs[8])).is_some());
    }

    #[test]
    fn tentative_offers_are_given_up_first() {
        let mut pool = Pool::new(SERVER);
        // 8 DISCOVERs that never come back with a REQUEST.
        for i in 0..POOL_SIZE as u8 {
            assert!(run(&mut pool, &discover([2, 0, 0, 0, 2, i])).is_some());
        }
        // A ninth is served by recycling an offer.
        let (k, o) = run(&mut pool, &discover([2, 0, 0, 0, 2, 99])).unwrap();
        assert_eq!(k, Reply::Offer);
        assert_eq!(&o[16..20], &[192, 168, 100, 10]);
        assert_eq!(pool.in_use(), POOL_SIZE);
        // The evicted MAC can no longer take that address.
        let (k, _) = run(
            &mut pool,
            &request([2, 0, 0, 0, 2, 0], [192, 168, 100, 10], None),
        )
        .unwrap();
        assert_eq!(k, Reply::Nak);
    }

    #[test]
    fn spoofed_chaddr_is_ignored() {
        let mut pool = Pool::new(SERVER);
        let mut out = std::boxed::Box::new([0u8; MAX_PACKET]);
        let real = [2, 0, 0, 0, 9, 9];
        let a = |_: &[u8; 6]| true;
        assert!(handle(&mut pool, &discover(MAC), real, &a, &mut out).is_none());
        let r = request(MAC, [192, 168, 100, 10], None);
        assert!(handle(&mut pool, &r, real, &a, &mut out).is_none());
        assert_eq!(pool.in_use(), 0);
        assert!(handle(&mut pool, &discover(MAC), MAC, &a, &mut out).is_some());
    }

    #[test]
    fn departed_stations_are_reclaimed() {
        let mut pool = Pool::new(SERVER);
        let mut out = std::boxed::Box::new([0u8; MAX_PACKET]);
        for i in 0..POOL_SIZE as u8 {
            let m = [2, 0, 0, 0, 3, i];
            let ip = [192, 168, 100, 10 + i];
            assert_eq!(run(&mut pool, &request(m, ip, None)).unwrap().0, Reply::Ack);
        }
        let new = [2, 0, 0, 0, 4, 0];
        let here = |m: &[u8; 6]| m[4] != 3; // every old station left
        assert!(handle(&mut pool, &discover(new), new, &|_| true, &mut out).is_none());
        let (k, n) = handle(&mut pool, &discover(new), new, &here, &mut out).unwrap();
        assert_eq!(k, Reply::Offer);
        assert!(n > 0);
        assert_eq!(&out[16..20], &[192, 168, 100, 10]);
        // A REQUEST may take a departed station's address too.
        let new2 = [2, 0, 0, 0, 4, 1];
        let r = request(new2, [192, 168, 100, 13], None);
        let (k, _) = handle(&mut pool, &r, new2, &here, &mut out).unwrap();
        assert_eq!(k, Reply::Ack);
        // But not one whose holder is still there.
        let r = request(new, [192, 168, 100, 13], None);
        let (k, _) = handle(&mut pool, &r, new, &|_| true, &mut out).unwrap();
        assert_eq!(k, Reply::Nak);
    }

    #[test]
    fn release_frees_the_lease() {
        let mut pool = Pool::new(SERVER);
        run(&mut pool, &discover(MAC)).unwrap();
        assert_eq!(pool.in_use(), 1);
        pool.release(&[1; 6]);
        assert_eq!(pool.in_use(), 1);
        pool.release(&MAC);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn forged_requests_cannot_lock_out_a_real_client() {
        let mut pool = Pool::new(SERVER);
        let mut out = std::boxed::Box::new([0u8; MAX_PACKET]);
        let attacker = [2, 0, 0, 0, 6, 6];
        for i in 0..POOL_SIZE as u8 {
            // Forged chaddrs: dropped.
            let fake = [2, 0, 0, 0, 7, i];
            let r = request(fake, [192, 168, 100, 10 + i], None);
            assert!(handle(&mut pool, &r, attacker, &|_| true, &mut out).is_none());
            // The attacker's own MAC at most holds one address.
            let r = request(attacker, [192, 168, 100, 10 + i], None);
            let (k, _) = handle(&mut pool, &r, attacker, &|_| true, &mut out).unwrap();
            assert_eq!(k, Reply::Ack);
        }
        assert_eq!(pool.in_use(), 1);
        let real = [2, 0, 0, 0, 8, 8];
        let (k, _) = handle(&mut pool, &discover(real), real, &|_| true, &mut out).unwrap();
        assert_eq!(k, Reply::Offer);
    }

    #[test]
    fn ignored_messages() {
        let mut pool = Pool::new(SERVER);
        for t in [0u8, 4, 5, 6, 7, 8, 9, 255] {
            let p = packet(MAC, [0; 4], &[53, 1, t]);
            assert!(run(&mut pool, &p).is_none(), "type {t}");
        }
        // No message type, wrong-size message type.
        assert!(run(&mut pool, &packet(MAC, [0; 4], &[])).is_none());
        assert!(run(&mut pool, &packet(MAC, [0; 4], &[53, 2, 1, 1])).is_none());
        assert!(run(&mut pool, &packet(MAC, [0; 4], &[53, 0])).is_none());
        // A server's own reply (op = 2) is not a request.
        let mut p = discover(MAC);
        p[0] = 2;
        assert!(run(&mut pool, &p).is_none());
        for (at, v) in [(1usize, 6u8), (2, 4), (236, 0), (239, 0x64)] {
            let mut p = discover(MAC);
            p[at] = v;
            assert!(run(&mut pool, &p).is_none(), "byte {at}");
        }
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn truncated_and_empty() {
        let mut pool = Pool::new(SERVER);
        let full = discover(MAC);
        // Every strict prefix: no panic, and none of them answers (the END is missing, or the
        // message type is, or an option is cut short).
        for n in 0..full.len() {
            assert!(run(&mut pool, &full[..n]).is_none(), "cut {n}");
        }
        assert_eq!(pool.in_use(), 0);
        assert!(run(&mut pool, &full).is_some());
    }

    #[test]
    fn option_overflow() {
        let mut pool = Pool::new(SERVER);
        // Length byte past the end of the packet.
        assert!(run(&mut pool, &packet(MAC, [0; 4], &[53, 1, 1, 61, 200, 1, 2])).is_none());
        assert!(run(&mut pool, &packet(MAC, [0; 4], &[53, 1, 1, 61, 255])).is_none());
        // Code with no length at all, at the very end.
        let mut p = packet(MAC, [0; 4], &[53, 1, 1]);
        p.pop();
        p.push(61);
        assert!(run(&mut pool, &p).is_none());
        // An option that swallows the END marker.
        assert!(run(&mut pool, &packet(MAC, [0; 4], &[53, 1, 1, 61, 1])).is_none());
        // Padding before and between options is fine.
        let p = packet(MAC, [0; 4], &[0, 0, 53, 1, 1, 0, 0, 0]);
        assert!(run(&mut pool, &p).is_some());
        // Oversized packet, max-length options of other codes, 255-byte option.
        let mut o = std::vec![53, 1, 1, 77, 255];
        o.extend(std::iter::repeat_n(0xAA, 255));
        let mut p = packet(MAC, [0; 4], &o);
        p.resize(2000, 0);
        let (k, _) = run(&mut pool, &p).unwrap();
        assert_eq!(k, Reply::Offer);
        // Wrong-sized requested-ip / server-id options are ignored, not misread.
        let p = packet(MAC, [0; 4], &[53, 1, 3, 50, 3, 192, 168, 100, 54, 2, 1, 2]);
        assert_eq!(run(&mut pool, &p).unwrap().0, Reply::Nak);
    }

    #[test]
    fn short_chaddr_hlen_and_odd_servers() {
        // A server at a different /24 leases in its own network.
        let mut pool = Pool::new([10, 7, 3, 1]);
        let (_, o) = run(&mut pool, &discover(MAC)).unwrap();
        assert_eq!(&o[16..20], &[10, 7, 3, 10]);
        assert_eq!(opt(&*o, 3), Some(std::vec![10, 7, 3, 1]));
        assert_eq!(pool.server(), [10, 7, 3, 1]);
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn random_input_never_panics_and_pool_stays_consistent() {
        let mut rng = Rng(0xD0C5_1234_ABCD_0042);
        let mut pool = Pool::new(SERVER);
        let mut out = std::boxed::Box::new([0u8; MAX_PACKET]);
        let mut replies = 0;
        for i in 0..200_000 {
            let mac = [2, 0, 0, 0, 0, rng.below(12) as u8];
            let mut p = match i % 4 {
                0 => discover(mac),
                1 => request(mac, [192, 168, 100, rng.below(30) as u8], Some(SERVER)),
                2 => request(mac, [192, 168, 100, 10 + rng.below(8) as u8], None),
                _ => Vec::new(),
            };
            match rng.below(4) {
                0 => {
                    let n = rng.below(700);
                    p.clear();
                    p.extend((0..n).map(|_| rng.next() as u8));
                }
                1 => {
                    for _ in 0..1 + rng.below(5) {
                        if !p.is_empty() {
                            let at = rng.below(p.len());
                            p[at] = rng.next() as u8;
                        }
                    }
                }
                2 => p.truncate(rng.below(p.len() + 1)),
                _ => {}
            }
            if let Some((_, n)) = handle(&mut pool, &p, mac_of(&p), &|_| true, &mut out) {
                replies += 1;
                assert!((MIN_REPLY..=MAX_PACKET).contains(&n));
                assert_eq!(out[0], 2);
            }
            // No MAC holds two addresses.
            let held: Vec<_> = pool.leases.iter().flatten().map(|l| l.mac).collect();
            for (a, m) in held.iter().enumerate() {
                assert!(!held[a + 1..].contains(m));
            }
        }
        assert!(
            replies > 1000,
            "the generator must reach the reply path ({replies})"
        );
    }
}
