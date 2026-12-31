//! Helpers for the KISS, room and sensor scenarios (`tests/p5_*.rs`): raw clients (probe nodes with their own keys)
//! that speak to a room server or sensor, and readers of the air log.
//!
//! Keys, frames and post text are test data only; nothing here logs them.

#![allow(dead_code)] // Each test crate uses a different part.

use em_host::medium::{AirFrame, NodeId};
use em_host::{LinkParams, NodeSpec, RoleKind, Sim};
use meshcore::consts::*;
use meshcore::crypto::{encrypt_then_mac, mac_then_decrypt, sha256_into};
use meshcore::identity::LocalIdentity;
use meshcore::packet::Packet;

/// Runs `f` on a thread with a big stack: a booted role is large.
pub fn big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("test thread panicked");
}

/// A clean, strong link.
pub fn good() -> LinkParams {
    LinkParams {
        snr_db: 8.0,
        rssi_dbm: -80,
        loss: 0.0,
    }
}

/// Builds a raw on-air frame.
pub fn build(route: u8, ty: u8, path: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut p = Packet::new();
    p.header = route | (ty << PH_TYPE_SHIFT);
    p.path_len = path.len() as u8;
    p.path[..path.len()].copy_from_slice(path);
    p.payload[..payload.len()].copy_from_slice(payload);
    p.payload_len = payload.len() as u8;
    let mut buf = [0u8; MAX_TRANS_UNIT];
    let n = p.write_to(&mut buf);
    buf[..n].to_vec()
}

/// Parses an on-air frame.
pub fn parse(frame: &[u8]) -> Packet {
    let mut p = Packet::new();
    p.read_from(frame).expect("valid frame");
    p
}

/// `sha256(parts)[..4]` as the u32 an ACK carries.
pub fn ack_of(parts: &[&[u8]]) -> u32 {
    let mut h = [0u8; 4];
    sha256_into(&mut h, parts);
    u32::from_le_bytes(h)
}

/// A flood ACK frame.
pub fn ack_frame(ack: u32) -> Vec<u8> {
    build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_ACK, &[], &ack.to_le_bytes())
}

/// Frames `src` sent at or after `from_ms`: `(start_ms, bytes)`.
pub fn frames_from(sim: &Sim, src: NodeId, from_ms: u64) -> Vec<(u64, Vec<u8>)> {
    sim.air_log()
        .into_iter()
        .filter(|f: &AirFrame| f.src == src && f.start_ms >= from_ms)
        .map(|f| (f.start_ms, f.bytes))
        .collect()
}

/// Panics unless the answer that started at `at` left within 20 ms of the end of the first frame
/// `client` sent at or after `from_ms`: there is no fixed wait before an answer.
pub fn assert_at_once(sim: &Sim, client: NodeId, from_ms: u64, at: u64) {
    assert_after(sim, client, from_ms, at, 0);
}

/// As [`assert_at_once`], for an answer with a fixed wait of `wait_ms`.
pub fn assert_after(sim: &Sim, client: NodeId, from_ms: u64, at: u64, wait_ms: u64) {
    let asked = sim
        .air_log()
        .into_iter()
        .find(|f| f.src == client && f.start_ms >= from_ms)
        .expect("the client sent a frame");
    assert!(
        (asked.end_ms + wait_ms..=asked.end_ms + wait_ms + 20).contains(&at),
        "asked until {}, answered at {at}, wait {wait_ms}",
        asked.end_ms
    );
}

/// Payload type of a frame.
pub fn ptype(frame: &[u8]) -> u8 {
    parse(frame).payload_type()
}

/// ACK and MULTIPART frames `src` sent since `from_ms`: `(start_ms, type, payload)`.
pub fn acks_from(sim: &Sim, src: NodeId, from_ms: u64) -> Vec<(u64, u8, Vec<u8>)> {
    frames_from(sim, src, from_ms)
        .into_iter()
        .filter_map(|(at, b)| {
            let p = parse(&b);
            let ty = p.payload_type();
            matches!(ty, PAYLOAD_TYPE_ACK | PAYLOAD_TYPE_MULTIPART)
                .then(|| (at, ty, p.payload[..usize::from(p.payload_len)].to_vec()))
        })
        .collect()
}

/// A client with its own keys, riding a probe node.
pub struct Pc {
    id: LocalIdentity,
    /// The probe node it sends from.
    pub node: NodeId,
}

impl Pc {
    /// Adds a probe node `name` with keys from `seed`, linked both ways to every node in `links`.
    pub fn new(sim: &mut Sim, name: &str, seed: u8, links: &[NodeId]) -> Self {
        let node = sim
            .add_node(NodeSpec::new(name, RoleKind::Probe).seed(u64::from(seed)))
            .expect("add probe");
        for &l in links {
            sim.link(node, l, good()).expect("link");
        }
        // The probe listens on the modem the first node it links to booted with.
        if let Some(&first) = links.first() {
            let (modem, _) = sim.medium().borrow().modem_of(first).expect("modem");
            sim.set_modem(node, modem).expect("set modem");
        }
        Self {
            id: LocalIdentity::from_seed(&[seed; 32]),
            node,
        }
    }

    /// The client's public key.
    pub fn pubk(&self) -> [u8; 32] {
        self.id.identity().pub_key
    }

    /// The public key as lowercase hex.
    pub fn hex(&self) -> String {
        self.pubk().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn secret(&self, rep: &[u8; 32]) -> [u8; 32] {
        *self.id.shared_secret(rep).expect("curve key").as_bytes()
    }

    /// Queues `frame` on this client's radio.
    pub fn send(&self, sim: &mut Sim, frame: &[u8]) {
        sim.probe_send(self.node, frame).expect("probe_send");
    }

    /// A room login: `[ts][sync_since][password NUL]`.
    pub fn room_login(&self, rep: &[u8; 32], ts: u32, sync: u32, pw: &[u8], route: u8) -> Vec<u8> {
        let mut data = ts.to_le_bytes().to_vec();
        data.extend_from_slice(&sync.to_le_bytes());
        data.extend_from_slice(pw);
        data.push(0);
        self.anon(rep, &data, route)
    }

    /// A sensor login: `[ts][password NUL]`.
    pub fn login(&self, rep: &[u8; 32], ts: u32, pw: &[u8], route: u8) -> Vec<u8> {
        let mut data = ts.to_le_bytes().to_vec();
        data.extend_from_slice(pw);
        data.push(0);
        self.anon(rep, &data, route)
    }

    fn anon(&self, rep: &[u8; 32], data: &[u8], route: u8) -> Vec<u8> {
        let mut payload = vec![rep[0]];
        payload.extend_from_slice(&self.pubk());
        let mut ct = [0u8; 200];
        let n = encrypt_then_mac(&self.secret(rep), &mut ct, data);
        payload.extend_from_slice(&ct[..n]);
        build(route, PAYLOAD_TYPE_ANON_REQ, &[], &payload)
    }

    /// An encrypted datagram `[dest hash][src hash][MAC+ct]` of type `ty`.
    pub fn datagram(
        &self,
        rep: &[u8; 32],
        ty: u8,
        plain: &[u8],
        route: u8,
        path: &[u8],
    ) -> Vec<u8> {
        let mut payload = vec![rep[0], self.pubk()[0]];
        let mut ct = [0u8; 200];
        let n = encrypt_then_mac(&self.secret(rep), &mut ct, plain);
        payload.extend_from_slice(&ct[..n]);
        build(route, ty, path, &payload)
    }

    /// A REQ `[ts][body]`, zero-hop direct.
    pub fn req(&self, rep: &[u8; 32], ts: u32, body: &[u8]) -> Vec<u8> {
        self.req_via(rep, ts, body, ROUTE_TYPE_DIRECT, &[])
    }

    /// A REQ with an explicit route and path.
    pub fn req_via(&self, rep: &[u8; 32], ts: u32, body: &[u8], route: u8, path: &[u8]) -> Vec<u8> {
        let mut plain = ts.to_le_bytes().to_vec();
        plain.extend_from_slice(body);
        self.datagram(rep, PAYLOAD_TYPE_REQ, &plain, route, path)
    }

    /// A TXT_MSG `[ts][flags<<2][text]`, zero-hop direct.
    pub fn txt(&self, rep: &[u8; 32], ts: u32, flags: u8, text: &str) -> Vec<u8> {
        self.txt_via(rep, ts, flags, text, ROUTE_TYPE_DIRECT, &[])
    }

    /// A TXT_MSG with an explicit route and path.
    pub fn txt_via(
        &self,
        rep: &[u8; 32],
        ts: u32,
        flags: u8,
        text: &str,
        route: u8,
        path: &[u8],
    ) -> Vec<u8> {
        let mut plain = ts.to_le_bytes().to_vec();
        plain.push(flags << 2);
        plain.extend_from_slice(text.as_bytes());
        self.datagram(rep, PAYLOAD_TYPE_TXT_MSG, &plain, route, path)
    }

    /// A flood PATH datagram telling `rep` to reach this client over `back_path`, with `extra`
    /// (type, bytes) riding along.
    pub fn path_msg(
        &self,
        rep: &[u8; 32],
        back_path: &[u8],
        extra: Option<(u8, &[u8])>,
    ) -> Vec<u8> {
        let mut plain = vec![back_path.len() as u8];
        plain.extend_from_slice(back_path);
        match extra {
            Some((ty, b)) => {
                plain.push(ty);
                plain.extend_from_slice(b);
            }
            None => plain.push(0xFF),
        }
        self.datagram(rep, PAYLOAD_TYPE_PATH, &plain, ROUTE_TYPE_FLOOD, &[])
    }

    /// Decrypts a RESPONSE, TXT_MSG or the PATH return around one, if it is for this client and
    /// from `rep`.
    pub fn open(&self, rep: &[u8; 32], frame: &[u8]) -> Option<Vec<u8>> {
        let p = parse(frame);
        let ty = p.payload_type();
        if !matches!(
            ty,
            PAYLOAD_TYPE_RESPONSE | PAYLOAD_TYPE_TXT_MSG | PAYLOAD_TYPE_PATH
        ) || p.payload_len < 4
            || p.payload[0] != self.pubk()[0]
            || p.payload[1] != rep[0]
        {
            return None;
        }
        let mut out = [0u8; MAX_PACKET_PAYLOAD];
        let n = mac_then_decrypt(
            &self.secret(rep),
            &mut out,
            &p.payload[2..usize::from(p.payload_len)],
        )?;
        let d = &out[..n];
        if ty == PAYLOAD_TYPE_PATH {
            let bl = usize::from(d[0] & 63) * (usize::from(d[0] >> 6) + 1);
            Some(d[2 + bl..].to_vec())
        } else {
            Some(d.to_vec())
        }
    }

    /// What `src` (the server at `rep`) sent this client since `from_ms`, decrypted.
    pub fn replies(
        &self,
        sim: &Sim,
        src: NodeId,
        rep: &[u8; 32],
        from_ms: u64,
    ) -> Vec<(u64, Vec<u8>)> {
        frames_from(sim, src, from_ms)
            .into_iter()
            .filter_map(|(at, b)| self.open(rep, &b).map(|d| (at, d)))
            .collect()
    }

    /// The ACK a client sends for a pushed or alerted text `plain` (padding stripped).
    pub fn ack_for(&self, plain: &[u8]) -> u32 {
        let end = plain.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1);
        ack_of(&[&plain[..end], &self.pubk()])
    }
}

/// The public key of node `n`.
pub fn key(sim: &Sim, n: NodeId) -> [u8; 32] {
    sim.public_key(n).expect("running node with an identity")
}

/// A signed ADVERT frame of the repeater type from `id` named `name`.
pub fn signed_advert(id: &LocalIdentity, route: u8, name: &[u8]) -> Vec<u8> {
    signed_advert_typed(id, route, meshcore::advert::ADV_TYPE_REPEATER, name)
}

/// A signed ADVERT frame of node type `adv_type`.
pub fn signed_advert_typed(id: &LocalIdentity, route: u8, adv_type: u8, name: &[u8]) -> Vec<u8> {
    use meshcore::advert::AdvertDataBuilder;
    let mut app = [0u8; MAX_ADVERT_DATA_SIZE];
    let n = AdvertDataBuilder::new(adv_type)
        .name(name)
        .encode_to(&mut app);
    let ts = 1_767_225_600u32.to_le_bytes();
    let mut msg = id.identity().pub_key.to_vec();
    msg.extend_from_slice(&ts);
    msg.extend_from_slice(&app[..n]);
    let sig = id.sign(&msg);
    let mut payload = id.identity().pub_key.to_vec();
    payload.extend_from_slice(&ts);
    payload.extend_from_slice(&sig);
    payload.extend_from_slice(&app[..n]);
    build(route, PAYLOAD_TYPE_ADVERT, &[], &payload)
}

/// Keys from a seed byte (the same as [`Pc::new`] uses).
pub fn identity_of(seed: u8) -> LocalIdentity {
    LocalIdentity::from_seed(&[seed; 32])
}
