//! Shared helpers for the P3 QA scenario tests (`tests/qa_*.rs`).
//!
//! `Net` wraps a [`Sim`] with an attentive app on every companion: whatever a companion sends
//! to its app is drained into a per-node inbox after every simulated instant, so the in-memory
//! link never backs up unless a test wants it to.

#![allow(dead_code)] // Each test crate uses a different part.

use em_host::medium::{AirFrame, NodeId};
use em_host::{LinkParams, NodeSpec, RoleKind, Sim, SimConfig};
use meshcore::companion::{
    CMD_APP_START, CMD_DEVICE_QUERY, CMD_SEND_SELF_ADVERT, CMD_SYNC_NEXT_MESSAGE,
    RESP_CODE_NO_MORE_MESSAGES, SendTxtMsg, SentFrame,
};
use meshcore::consts::{MAX_TRANS_UNIT, PH_TYPE_SHIFT};
use meshcore::packet::Packet;

/// Runs `f` on a thread with a big stack: a booted role is large (decision 50).
pub fn big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("test thread panicked");
}

/// A clean link.
pub fn good() -> LinkParams {
    LinkParams::default()
}

/// A link with Bernoulli loss.
pub fn lossy(loss: f32) -> LinkParams {
    LinkParams {
        loss,
        ..LinkParams::default()
    }
}

/// A simulation plus an app inbox per companion.
pub struct Net {
    /// The simulator.
    pub sim: Sim,
    /// Frames each node sent to its app, oldest first (indexed by node id).
    pub inbox: Vec<Vec<Vec<u8>>>,
    /// Nodes whose app link is drained.
    pub apps: Vec<NodeId>,
}

impl Net {
    /// An empty network on `cfg`.
    pub fn with_config(cfg: SimConfig) -> Self {
        Self {
            sim: Sim::new(cfg),
            inbox: Vec::new(),
            apps: Vec::new(),
        }
    }

    /// An empty network with medium seed `seed`.
    pub fn new(seed: u64) -> Self {
        Self::with_config(SimConfig {
            seed,
            ..SimConfig::default()
        })
    }

    /// Adds and boots a node.
    pub fn add(&mut self, name: &str, kind: RoleKind, seed: u64) -> NodeId {
        let id = self
            .sim
            .add_node(NodeSpec::new(name, kind).seed(seed))
            .expect("add node");
        while self.inbox.len() <= id {
            self.inbox.push(Vec::new());
        }
        id
    }

    /// Adds a node with a custom spec.
    pub fn add_spec(&mut self, spec: NodeSpec) -> NodeId {
        let id = self.sim.add_node(spec).expect("add node");
        while self.inbox.len() <= id {
            self.inbox.push(Vec::new());
        }
        id
    }

    /// Two-way link.
    pub fn link(&mut self, a: NodeId, b: NodeId, p: LinkParams) {
        self.sim.link(a, b, p).expect("link");
    }

    fn drain(sim: &mut Sim, inbox: &mut [Vec<Vec<u8>>], apps: &[NodeId]) {
        for &a in apps {
            inbox[a].extend(sim.app_recv(a));
        }
    }

    /// Runs `ms` virtual milliseconds, draining every connected app as it goes.
    pub fn run(&mut self, ms: u64) {
        let Self { sim, inbox, apps } = self;
        sim.run_until(ms, |s| {
            Self::drain(s, inbox, apps);
            false
        });
        Self::drain(sim, inbox, apps);
    }

    /// Runs until `node`'s inbox holds a frame starting with `code` (taken out and returned),
    /// or `ms` pass.
    pub fn wait_for(&mut self, node: NodeId, code: u8, ms: u64) -> Option<Vec<u8>> {
        if let Some(f) = self.take_code(node, code) {
            return Some(f);
        }
        let Self { sim, inbox, apps } = self;
        sim.run_until(ms, |s| {
            Self::drain(s, inbox, apps);
            inbox[node].iter().any(|f| f.first() == Some(&code))
        });
        Self::drain(sim, inbox, apps);
        self.take_code(node, code)
    }

    /// Removes and returns the first inbox frame of `node` starting with `code`.
    pub fn take_code(&mut self, node: NodeId, code: u8) -> Option<Vec<u8>> {
        let i = self.inbox[node]
            .iter()
            .position(|f| f.first() == Some(&code))?;
        Some(self.inbox[node].remove(i))
    }

    /// Every inbox frame of `node` starting with `code`, removed.
    pub fn take_all(&mut self, node: NodeId, code: u8) -> Vec<Vec<u8>> {
        let (hit, keep) = std::mem::take(&mut self.inbox[node])
            .into_iter()
            .partition(|f| f.first() == Some(&code));
        self.inbox[node] = keep;
        hit
    }

    /// Takes the whole inbox of `node`.
    pub fn take(&mut self, node: NodeId) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.inbox[node])
    }

    /// Sends one frame from the app and returns the frames the node answered with at once.
    pub fn send(&mut self, node: NodeId, frame: &[u8]) -> Vec<Vec<u8>> {
        if !self.apps.contains(&node) {
            self.apps.push(node);
        }
        self.sim.app_send(node, frame).expect("app_send");
        let got = self.sim.app_recv(node);
        // Keep unsolicited pushes in the inbox too, so nothing is lost.
        self.inbox[node].extend(got.iter().cloned());
        got
    }

    /// Like [`send`](Self::send), returning the first frame that is a direct reply (code below
    /// 0x80), and removing it from the inbox.
    pub fn request(&mut self, node: NodeId, frame: &[u8]) -> Option<Vec<u8>> {
        let got = self.send(node, frame);
        let reply = got
            .into_iter()
            .find(|f| f.first().is_some_and(|&c| c < 0x80))?;
        let i = self.inbox[node].iter().position(|f| *f == reply)?;
        Some(self.inbox[node].remove(i))
    }

    /// The app handshake: `CMD_DEVICE_QUERY` (v3) then `CMD_APP_START`. Returns SELF_INFO.
    pub fn connect(&mut self, node: NodeId) -> Vec<u8> {
        self.request(node, &[CMD_DEVICE_QUERY, 3])
            .expect("DEVICE_INFO");
        let mut f = vec![CMD_APP_START, 3, 0, 0, 0, 0, 0, 0];
        f.extend_from_slice(b"qa");
        self.request(node, &f).expect("SELF_INFO")
    }

    /// Disconnects the app of `node` (its inbox stays).
    pub fn disconnect(&mut self, node: NodeId) {
        self.apps.retain(|&a| a != node);
        self.sim.app_disconnect(node);
    }

    /// `CMD_SEND_SELF_ADVERT`.
    pub fn advert(&mut self, node: NodeId, flood: bool) -> Option<Vec<u8>> {
        self.request(node, &[CMD_SEND_SELF_ADVERT, u8::from(flood)])
    }

    /// The node's public key.
    pub fn key(&self, node: NodeId) -> [u8; 32] {
        self.sim.public_key(node).expect("has identity")
    }

    /// `CMD_SEND_TXT_MSG` (plain) to the contact with `to`'s key prefix; the SENT frame.
    pub fn dm(&mut self, from: NodeId, to_key: &[u8; 32], ts: u32, text: &str) -> Vec<u8> {
        self.dm_attempt(from, to_key, ts, text, 0)
    }

    /// As [`dm`](Self::dm) with an explicit attempt number.
    pub fn dm_attempt(
        &mut self,
        from: NodeId,
        to_key: &[u8; 32],
        ts: u32,
        text: &str,
        attempt: u8,
    ) -> Vec<u8> {
        let mut prefix = [0u8; 6];
        prefix.copy_from_slice(&to_key[..6]);
        let m = SendTxtMsg {
            txt_type: 0,
            attempt,
            timestamp: ts,
            pub_key_prefix: prefix,
            text: text.as_bytes(),
        };
        let mut b = [0u8; 200];
        let n = m.encode(&mut b).expect("encode");
        self.request(from, &b[..n]).expect("reply to SEND_TXT_MSG")
    }

    /// Syncs every queued message: `CMD_SYNC_NEXT_MESSAGE` until NO_MORE (at most `max`).
    pub fn sync_all(&mut self, node: NodeId, max: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for _ in 0..max {
            let r = self
                .request(node, &[CMD_SYNC_NEXT_MESSAGE])
                .expect("reply to SYNC_NEXT_MESSAGE");
            if r[0] == RESP_CODE_NO_MORE_MESSAGES {
                return out;
            }
            out.push(r);
        }
        out
    }

    /// The air log.
    pub fn air(&self) -> Vec<AirFrame> {
        self.sim.air_log()
    }
}

/// Decodes a SENT frame.
#[track_caller]
pub fn sent(f: &[u8]) -> SentFrame {
    match SentFrame::decode(f) {
        Some(s) => s,
        None => panic!("not a SENT frame: {f:02x?}"),
    }
}

/// Parses an on-air frame.
pub fn parse(bytes: &[u8]) -> Option<Packet> {
    let mut p = Packet::new();
    p.read_from(bytes).ok()?;
    Some(p)
}

/// Payload type of an on-air frame.
pub fn ptype(bytes: &[u8]) -> Option<u8> {
    parse(bytes).map(|p| p.payload_type())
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

/// Frames sent by `src` with payload type `ty`.
pub fn sent_by(air: &[AirFrame], src: NodeId, ty: u8) -> Vec<AirFrame> {
    air.iter()
        .filter(|f| f.src == src && ptype(&f.bytes) == Some(ty))
        .cloned()
        .collect()
}

/// The first byte of each frame, for messages.
pub fn codes(frames: &[Vec<u8>]) -> Vec<u8> {
    frames.iter().map(|f| f[0]).collect()
}

/// Makes every companion and repeater know every companion: each companion floods an advert
/// and the network runs until things settle.
pub fn exchange_adverts(net: &mut Net, companions: &[NodeId]) {
    for &c in companions {
        net.advert(c, true);
        net.run(8_000);
    }
    net.run(10_000);
}

/// A remote client with its own keys, speaking raw packets to a repeater through a probe.
pub struct Client(pub meshcore::identity::LocalIdentity);

impl Client {
    /// A client from a seed byte.
    pub fn new(seed: u8) -> Self {
        Self(meshcore::identity::LocalIdentity::from_seed(&[seed; 32]))
    }
    fn secret(&self, rep: &[u8; 32]) -> [u8; 32] {
        *self.0.shared_secret(rep).expect("secret").as_bytes()
    }
    /// The client's public key.
    pub fn pubk(&self) -> [u8; 32] {
        self.0.identity().pub_key
    }
    /// An ANON_REQ with `data` after the timestamp, zero-hop direct.
    pub fn anon(&self, rep: &[u8; 32], ts: u32, data: &[u8]) -> Vec<u8> {
        let mut plain = ts.to_le_bytes().to_vec();
        plain.extend_from_slice(data);
        let mut payload = vec![rep[0]];
        payload.extend_from_slice(&self.pubk());
        let mut ct = [0u8; 200];
        let n = meshcore::crypto::encrypt_then_mac(&self.secret(rep), &mut ct, &plain);
        payload.extend_from_slice(&ct[..n]);
        build(
            meshcore::consts::ROUTE_TYPE_DIRECT,
            meshcore::consts::PAYLOAD_TYPE_ANON_REQ,
            &[],
            &payload,
        )
    }
    /// A login (ANON_REQ with the password).
    pub fn login(&self, rep: &[u8; 32], ts: u32, pw: &[u8]) -> Vec<u8> {
        let mut d = pw.to_vec();
        d.push(0);
        self.anon(rep, ts, &d)
    }
    /// A CLI command (TXT_MSG, CLI_DATA), zero-hop direct.
    pub fn cli(&self, rep: &[u8; 32], ts: u32, text: &str) -> Vec<u8> {
        let mut plain = ts.to_le_bytes().to_vec();
        plain.push(meshcore::txt::TXT_TYPE_CLI_DATA << 2);
        plain.extend_from_slice(text.as_bytes());
        let mut payload = vec![rep[0], self.pubk()[0]];
        let mut ct = [0u8; 200];
        let n = meshcore::crypto::encrypt_then_mac(&self.secret(rep), &mut ct, &plain);
        payload.extend_from_slice(&ct[..n]);
        build(
            meshcore::consts::ROUTE_TYPE_DIRECT,
            meshcore::consts::PAYLOAD_TYPE_TXT_MSG,
            &[],
            &payload,
        )
    }
    /// Whether `frame` is a datagram from `rep` addressed to this client that decrypts with the
    /// shared secret (any of RESPONSE, TXT_MSG, PATH).
    pub fn is_reply(&self, rep: &[u8; 32], frame: &[u8]) -> bool {
        use meshcore::consts::{PAYLOAD_TYPE_PATH, PAYLOAD_TYPE_RESPONSE, PAYLOAD_TYPE_TXT_MSG};
        let Some(p) = parse(frame) else { return false };
        if !matches!(
            p.payload_type(),
            PAYLOAD_TYPE_RESPONSE | PAYLOAD_TYPE_TXT_MSG | PAYLOAD_TYPE_PATH
        ) || p.payload_len < 4
            || p.payload[0] != self.pubk()[0]
            || p.payload[1] != rep[0]
        {
            return false;
        }
        let mut out = [0u8; meshcore::consts::MAX_PACKET_PAYLOAD];
        meshcore::crypto::mac_then_decrypt(
            &self.secret(rep),
            &mut out,
            &p.payload[2..usize::from(p.payload_len)],
        )
        .is_some()
    }
}
