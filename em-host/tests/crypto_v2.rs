//! The companion's experimental crypto v2 policy on the simulated medium (feature `crypto-v2`):
//! two companions on v2 talk over AES-SIV, `v2only` refuses a legacy peer's v1, a node without a
//! policy (a repeater, which accepts only v1) drops v2, and a companion never seals v2 to a
//! server.
//!
//! Run with `cargo test -p em-host --features crypto-v2 --test crypto_v2`.

#![cfg(feature = "crypto-v2")]

pub mod qa_support;

use em_host::RoleKind;
use em_host::medium::NodeId;
use meshcore::companion::{
    CMD_SEND_LOGIN, ContactMsg, PUSH_CODE_LOGIN_SUCCESS, PUSH_CODE_SEND_CONFIRMED,
};
use meshcore::consts::{PAYLOAD_TYPE_ANON_REQ, PAYLOAD_TYPE_TXT_MSG, ROUTE_TYPE_DIRECT};
use meshcore::envelope::{Envelope, classify};
use meshcore::txt::TXT_TYPE_CLI_DATA;
use qa_support::{Client, Net, big_stack, build, exchange_adverts, good, parse, sent_by};

/// Runs a console command and returns the reply line (without the echo and the arrow).
fn cli(net: &mut Net, n: NodeId, line: &str) -> String {
    net.sim.console_output(n);
    net.sim.cli(n, line).expect("cli");
    net.run(5);
    let out = net.sim.console_output(n);
    let reply = out.split("-> ").nth(1).unwrap_or(&out);
    reply.trim_end().to_string()
}

/// The first 8 key bytes in hex, as the CLI takes them.
fn hex8(key: &[u8; 32]) -> String {
    key[..8].iter().map(|b| format!("{b:02X}")).collect()
}

/// Sets `on`'s policy for the node with key `who`.
fn set(net: &mut Net, on: NodeId, who: &[u8; 32], p: &str) {
    assert_eq!(cli(net, on, &format!("set crypto {} {p}", hex8(who))), "OK");
}

/// The envelope of every TXT_MSG `src` put on the air from `from_ms` on.
fn txt_envs(net: &Net, src: NodeId, from_ms: u64) -> Vec<Option<Envelope>> {
    sent_by(&net.air(), src, PAYLOAD_TYPE_TXT_MSG)
        .iter()
        .filter(|f| f.start_ms >= from_ms)
        .map(|f| {
            let p = parse(&f.bytes).expect("parses");
            classify(usize::from(p.payload_len) - 2)
        })
        .collect()
}

/// Two connected companions that know each other.
fn two() -> (Net, NodeId, NodeId) {
    let mut net = Net::new(41);
    let a = net.add("a", RoleKind::Companion, 81);
    let b = net.add("b", RoleKind::Companion, 82);
    net.link(a, b, good());
    net.connect(a);
    net.connect(b);
    exchange_adverts(&mut net, &[a, b]);
    net.sync_all(a, 20);
    net.sync_all(b, 20);
    net.take(a);
    net.take(b);
    (net, a, b)
}

/// The texts waiting for `n`'s app.
fn texts(net: &mut Net, n: NodeId) -> Vec<Vec<u8>> {
    net.sync_all(n, 20)
        .iter()
        .filter_map(|m| ContactMsg::decode(m))
        .map(|m| m.data.to_vec())
        .collect()
}

#[test]
fn v2_to_v2_is_delivered_and_acked() {
    big_stack(|| {
        let (mut net, a, b) = two();
        let (ka, kb) = (net.key(a), net.key(b));
        set(&mut net, a, &kb, "v2");
        set(&mut net, b, &ka, "v2");
        let t = net.sim.now_ms();
        let ts = net.sim.wall_secs(a).expect("wall");
        net.dm(a, &kb, ts, "over siv");
        assert!(
            net.wait_for(a, PUSH_CODE_SEND_CONFIRMED, 15_000).is_some(),
            "the ACK came back"
        );
        assert_eq!(texts(&mut net, b), [b"over siv".to_vec()]);
        let envs = txt_envs(&net, a, t);
        assert!(!envs.is_empty());
        assert!(envs.iter().all(|&e| e == Some(Envelope::V2Siv)), "{envs:?}");
        // The answer goes back under v2 too.
        let t = net.sim.now_ms();
        let ts = net.sim.wall_secs(b).expect("wall");
        net.dm(b, &ka, ts, "and back");
        assert!(net.wait_for(b, PUSH_CODE_SEND_CONFIRMED, 15_000).is_some());
        assert_eq!(texts(&mut net, a), [b"and back".to_vec()]);
        assert!(
            txt_envs(&net, b, t)
                .iter()
                .all(|&e| e == Some(Envelope::V2Siv))
        );
    });
}

#[test]
fn v2only_refuses_a_legacy_peers_v1() {
    big_stack(|| {
        let (mut net, a, b) = two();
        let (ka, kb) = (net.key(a), net.key(b));
        set(&mut net, b, &ka, "v2only");
        let t = net.sim.now_ms();
        let ts = net.sim.wall_secs(a).expect("wall");
        net.dm(a, &kb, ts, "plain v1");
        assert!(
            net.wait_for(a, PUSH_CODE_SEND_CONFIRMED, 15_000).is_none(),
            "never ACKed"
        );
        assert!(texts(&mut net, b).is_empty(), "refused");
        let envs = txt_envs(&net, a, t);
        assert!(!envs.is_empty());
        assert!(envs.iter().all(|&e| e == Some(Envelope::V1)), "{envs:?}");
        // The same peer on v2 gets through.
        set(&mut net, a, &kb, "v2");
        let ts = net.sim.wall_secs(a).expect("wall");
        net.dm(a, &kb, ts, "now siv");
        assert!(net.wait_for(a, PUSH_CODE_SEND_CONFIRMED, 15_000).is_some());
        assert_eq!(texts(&mut net, b), [b"now siv".to_vec()]);
    });
}

/// `plain` sealed as a v2 envelope to `rep` from `cl`, as a zero-hop direct packet of type `ty`
/// (`ANON_REQ`: dest ‖ pub key ‖ envelope; `TXT_MSG`: dest ‖ src ‖ envelope).
fn v2_frame(cl: &Client, rep: &[u8; 32], ty: u8, plain: &[u8]) -> Vec<u8> {
    use meshcore::envelope::{KeyCtx, KeyRole, seal};
    let secret = *cl.0.shared_secret(rep).expect("secret").as_bytes();
    let pk = cl.pubk();
    let head: Vec<u8> = if ty == PAYLOAD_TYPE_ANON_REQ {
        [&[rep[0]][..], &pk[..]].concat()
    } else {
        vec![rep[0], pk[0]]
    };
    let role = if ty == PAYLOAD_TYPE_ANON_REQ {
        KeyRole::Anon
    } else {
        KeyRole::Peer
    };
    let mut key = KeyCtx::new(&secret, role);
    let mut out = [0u8; 200];
    let n = seal(Envelope::V2Siv, &mut key, &[&[ty], &head], &mut out, plain).expect("seal");
    assert_eq!(classify(n), Some(Envelope::V2Siv));
    let mut payload = head;
    payload.extend_from_slice(&out[..n]);
    build(ROUTE_TYPE_DIRECT, ty, &[], &payload)
}

/// Sends `frame` from the probe, runs 4 s, and counts replies from `rep` to `cl`.
fn exchange(net: &mut Net, p: NodeId, cl: &Client, rep: &[u8; 32], frame: &[u8]) -> usize {
    net.sim.probe(p).expect("probe").take_heard();
    net.sim.probe_send(p, frame).expect("send");
    net.run(4000);
    net.sim
        .probe(p)
        .expect("probe")
        .take_heard()
        .iter()
        .filter(|h| cl.is_reply(rep, &h.bytes))
        .count()
}

#[test]
fn a_v1_only_node_drops_v2() {
    big_stack(|| {
        // A repeater has no crypto policy: it accepts only v1. A raw client on a probe sends it
        // the same login and CLI command sealed both ways.
        let mut net = Net::new(43);
        let r = net.add("r", RoleKind::Repeater, 1);
        let p = net.add("p", RoleKind::Probe, 2);
        let (modem, _) = net.sim.medium().borrow().modem_of(r).expect("modem");
        net.sim.set_modem(p, modem).expect("modem");
        net.link(r, p, good());
        net.run(12_000);
        let k = net.key(r);
        let cl = Client::new(5);
        let t = net.sim.wall_secs(r).expect("wall");

        let mut login = t.to_le_bytes().to_vec();
        login.extend_from_slice(b"password\0");
        let v2_login = v2_frame(&cl, &k, PAYLOAD_TYPE_ANON_REQ, &login);
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &v2_login),
            0,
            "v2 login dropped"
        );
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &cl.login(&k, t + 1, b"password")),
            1,
            "v1 login answered"
        );
        let mut cmd = (t + 10).to_le_bytes().to_vec();
        cmd.push(TXT_TYPE_CLI_DATA << 2);
        cmd.extend_from_slice(b"ver");
        let v2_cli = v2_frame(&cl, &k, PAYLOAD_TYPE_TXT_MSG, &cmd);
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &v2_cli),
            0,
            "v2 command dropped"
        );
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &cl.cli(&k, t + 20, "ver")),
            1,
            "v1 command answered"
        );
    });
}

#[test]
fn a_companion_never_seals_v2_to_a_server() {
    big_stack(|| {
        let mut net = Net::new(44);
        let room = net.add("room", RoleKind::Room, 1);
        let c = net.add("c", RoleKind::Companion, 2);
        net.link(room, c, good());
        net.connect(c);
        net.run(15_000);
        exchange_adverts(&mut net, &[c]);
        let rk = net.key(room);
        assert_eq!(
            cli(&mut net, c, &format!("set crypto {} v2only", hex8(&rk))),
            "Error: not a chat contact"
        );
        assert_eq!(
            cli(&mut net, c, &format!("set crypto {} legacy", hex8(&rk))),
            "OK"
        );
        assert_eq!(cli(&mut net, c, "get crypto"), "> none");

        let t = net.sim.now_ms();
        let mut f = vec![CMD_SEND_LOGIN];
        f.extend_from_slice(&rk);
        f.extend_from_slice(b"password");
        net.request(c, &f).expect("login accepted");
        assert!(net.wait_for(c, PUSH_CODE_LOGIN_SUCCESS, 10_000).is_some());
        let ts = net.sim.wall_secs(c).expect("wall") + 1;
        net.dm(c, &rk, ts, "v1 post");
        assert!(
            net.wait_for(c, PUSH_CODE_SEND_CONFIRMED, 15_000).is_some(),
            "the post is acknowledged"
        );
        let envs = txt_envs(&net, c, t);
        assert!(!envs.is_empty());
        assert!(envs.iter().all(|&e| e == Some(Envelope::V1)), "{envs:?}");
    });
}
