//! QA (P3): direct messages, ACKs, path learning, channels, flood dedup and trace across
//! repeaters, in multi-node topologies.

pub mod qa_support;

use em_host::RoleKind;
use em_host::medium::NodeId;
use em_host::sim::DEFAULT_EPOCH;
use meshcore::companion::{
    CMD_SEND_CHANNEL_TXT_MSG, CMD_SEND_TRACE_PATH, ChannelMsg, ContactMsg, PUSH_CODE_ADVERT,
    PUSH_CODE_MSG_WAITING, PUSH_CODE_NEW_ADVERT, PUSH_CODE_PATH_UPDATED, PUSH_CODE_SEND_CONFIRMED,
    PUSH_CODE_TRACE_DATA, RESP_CODE_OK, RESP_CODE_SENT, SendConfirmed, TraceData,
};
use meshcore::consts::{
    PAYLOAD_TYPE_ACK, PAYLOAD_TYPE_GRP_TXT, PAYLOAD_TYPE_PATH, PAYLOAD_TYPE_TRACE,
    PAYLOAD_TYPE_TXT_MSG,
};
use qa_support::{Net, big_stack, exchange_adverts, good, lossy, parse, ptype, sent, sent_by};

/// c1 — r — c2: the companions only hear the repeater.
fn line() -> (Net, NodeId, NodeId, NodeId) {
    let mut net = Net::new(7);
    let c1 = net.add("c1", RoleKind::Companion, 11);
    let r = net.add("r", RoleKind::Repeater, 12);
    let c2 = net.add("c2", RoleKind::Companion, 13);
    net.link(c1, r, good());
    net.link(r, c2, good());
    net.connect(c1);
    net.connect(c2);
    (net, c1, r, c2)
}

/// Text of a synced contact message.
fn text_of(f: &[u8]) -> Vec<u8> {
    ContactMsg::decode(f)
        .map(|m| m.data.to_vec())
        .unwrap_or_default()
}

#[test]
fn line_adverts_reach_the_far_companion_through_the_repeater() {
    big_stack(|| {
        let (mut net, c1, _r, c2) = line();
        exchange_adverts(&mut net, &[c1, c2]);
        let k1 = net.key(c1);
        let k2 = net.key(c2);
        // Auto-added contacts are announced with PUSH_CODE_ADVERT (upstream: is_new stays false
        // on auto-add); manual-add mode would use NEW_ADVERT.
        let knows = |net: &mut Net, at: NodeId, key: &[u8; 32]| {
            let mut f = net.take_all(at, PUSH_CODE_ADVERT);
            f.extend(net.take_all(at, PUSH_CODE_NEW_ADVERT));
            f.iter().any(|f| f.len() >= 33 && f[1..33] == key[..])
        };
        assert!(
            knows(&mut net, c2, &k1),
            "c2 never heard c1 through the repeater"
        );
        assert!(
            knows(&mut net, c1, &k2),
            "c1 never heard c2 through the repeater"
        );
    });
}

#[test]
fn line_dm_is_acked_then_path_is_learned_and_second_dm_goes_direct() {
    big_stack(|| {
        let (mut net, c1, r, c2) = line();
        exchange_adverts(&mut net, &[c1, c2]);
        let (k1, k2) = (net.key(c1), net.key(c2));
        net.take(c1);
        net.take(c2);

        // First DM: no path known, so it floods.
        let s = sent(&net.dm(c1, &k2, DEFAULT_EPOCH + 100, "hello one"));
        assert_eq!(s.is_flood, 1, "first DM should flood");
        assert_ne!(s.tag, 0);
        let conf = net
            .wait_for(
                c1,
                PUSH_CODE_SEND_CONFIRMED,
                u64::from(s.est_timeout_ms) + 2000,
            )
            .expect("SEND_CONFIRMED for the first DM");
        assert_eq!(SendConfirmed::decode(&conf).unwrap().ack, s.tag);

        // c2's app is told and the message syncs.
        assert!(net.wait_for(c2, PUSH_CODE_MSG_WAITING, 1000).is_some());
        let msgs = net.sync_all(c2, 10);
        assert_eq!(msgs.len(), 1, "exactly one message: {msgs:02x?}");
        let m = ContactMsg::decode(&msgs[0]).unwrap();
        assert_eq!(m.sender_prefix, k1[..6]);
        assert_eq!(m.timestamp, DEFAULT_EPOCH + 100);
        assert_eq!(text_of(&msgs[0]), b"hello one");

        // c1 learned the path back to c2 from the PATH return.
        net.run(3000);
        assert!(
            net.take_all(c1, PUSH_CODE_PATH_UPDATED)
                .iter()
                .any(|f| f[1..33] == k2),
            "no PATH_UPDATED for c2 at c1"
        );
        let air = net.air();
        assert!(
            !sent_by(&air, c2, PAYLOAD_TYPE_PATH).is_empty(),
            "c2 never sent a PATH return"
        );

        // Second DM is direct and confirmed; the repeater forwards it once.
        let before = net.air().len();
        let s2 = sent(&net.dm(c1, &k2, DEFAULT_EPOCH + 200, "hello two"));
        assert_eq!(s2.is_flood, 0, "second DM should use the learned path");
        let conf = net
            .wait_for(
                c1,
                PUSH_CODE_SEND_CONFIRMED,
                u64::from(s2.est_timeout_ms) + 2000,
            )
            .expect("SEND_CONFIRMED for the direct DM");
        assert_eq!(SendConfirmed::decode(&conf).unwrap().ack, s2.tag);
        net.run(5000);
        let air = net.air();
        let new = &air[before..];
        let fwd = new
            .iter()
            .filter(|f| f.src == r && ptype(&f.bytes) == Some(PAYLOAD_TYPE_TXT_MSG))
            .count();
        assert_eq!(fwd, 1, "repeater forwarded the direct DM {fwd} times");
        let msgs = net.sync_all(c2, 10);
        assert_eq!(msgs.len(), 1);
        assert_eq!(text_of(&msgs[0]), b"hello two");
    });
}

#[test]
fn lost_ack_then_app_retry_is_confirmed() {
    big_stack(|| {
        let (mut net, c1, r, c2) = line();
        exchange_adverts(&mut net, &[c1, c2]);
        let k2 = net.key(c2);
        net.take(c1);
        net.take(c2);

        // Cut the repeater's link back to c1 so no ACK reaches it.
        net.sim.unlink(c1, r);
        net.sim
            .link_oneway(c1, r, good())
            .expect("one-way link c1 -> r");
        let s = sent(&net.dm(c1, &k2, DEFAULT_EPOCH + 100, "retry me"));
        let got = net.wait_for(
            c1,
            PUSH_CODE_SEND_CONFIRMED,
            u64::from(s.est_timeout_ms) + 1000,
        );
        assert!(got.is_none(), "confirmed although no ACK could arrive");

        // Restore, and the app retries with the same timestamp and attempt 1.
        net.link(c1, r, good());
        let s2 = sent(&net.dm_attempt(c1, &k2, DEFAULT_EPOCH + 100, "retry me", 1));
        let conf = net
            .wait_for(
                c1,
                PUSH_CODE_SEND_CONFIRMED,
                u64::from(s2.est_timeout_ms) + 3000,
            )
            .expect("SEND_CONFIRMED for the retry");
        assert_eq!(SendConfirmed::decode(&conf).unwrap().ack, s2.tag);

        // The receiver got it; a second copy from the retry is reference behaviour (upstream
        // and ZephCore do not dedupe app retries; the app does), so one or two copies.
        let msgs = net.sync_all(c2, 10);
        let n = msgs.iter().filter(|m| text_of(m) == b"retry me").count();
        assert!((1..=2).contains(&n), "{n} copies: {msgs:02x?}");
    });
}

/// A star: four companions around one repeater. Every channel message reaches every other
/// companion exactly once, and the repeater repeats each flood once.
#[test]
fn star_channel_message_reaches_all_and_is_repeated_once() {
    big_stack(|| {
        let mut net = Net::new(3);
        let r = net.add("hub", RoleKind::Repeater, 1);
        let cs: Vec<NodeId> = (0..4)
            .map(|i| net.add(&format!("c{i}"), RoleKind::Companion, 20 + i))
            .collect();
        for &c in &cs {
            net.link(c, r, good());
            net.connect(c);
        }
        let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
        f.extend_from_slice(&(DEFAULT_EPOCH + 5).to_le_bytes());
        f.extend_from_slice(b"to everyone");
        let ok = net.request(cs[0], &f).expect("reply");
        assert_eq!(ok[0], RESP_CODE_OK);
        net.run(20_000);

        for &c in &cs[1..] {
            let msgs = net.sync_all(c, 10);
            let got: Vec<_> = msgs
                .iter()
                .filter_map(|m| ChannelMsg::decode(m))
                .filter(|m| m.text.ends_with(b"to everyone"))
                .collect();
            assert_eq!(got.len(), 1, "node {c} got {} copies", got.len());
            assert_eq!(got[0].channel_idx, 0);
        }
        // The sender does not receive its own message back.
        let own = net.sync_all(cs[0], 10);
        assert!(own.is_empty(), "sender got its own channel msg: {own:02x?}");

        let air = net.air();
        assert_eq!(sent_by(&air, cs[0], PAYLOAD_TYPE_GRP_TXT).len(), 1);
        assert_eq!(
            sent_by(&air, r, PAYLOAD_TYPE_GRP_TXT).len(),
            1,
            "repeater should repeat the flood once"
        );
        for &c in &cs[1..] {
            assert!(
                sent_by(&air, c, PAYLOAD_TYPE_GRP_TXT).is_empty(),
                "companion {c} re-sent a flood"
            );
        }
    });
}

/// A partial mesh of four repeaters (a ring with one chord) between two companions: the flood
/// is repeated at most once per repeater, so there is no storm.
#[test]
fn ring_of_repeaters_flood_is_deduplicated() {
    big_stack(|| {
        let mut net = Net::new(5);
        let a = net.add("a", RoleKind::Companion, 1);
        let rs: Vec<NodeId> = (0..4)
            .map(|i| net.add(&format!("r{i}"), RoleKind::Repeater, 40 + i))
            .collect();
        let b = net.add("b", RoleKind::Companion, 2);
        net.link(a, rs[0], good());
        net.link(rs[0], rs[1], good());
        net.link(rs[1], rs[2], good());
        net.link(rs[2], rs[3], good());
        net.link(rs[3], rs[0], good());
        net.link(rs[0], rs[2], good());
        net.link(rs[2], b, good());
        net.connect(a);
        net.connect(b);
        let start = net.air().len();
        let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
        f.extend_from_slice(&(DEFAULT_EPOCH + 5).to_le_bytes());
        f.extend_from_slice(b"ring");
        net.request(a, &f).expect("reply");
        net.run(60_000);
        let air = net.air();
        let grp: Vec<_> = air[start..]
            .iter()
            .filter(|f| ptype(&f.bytes) == Some(PAYLOAD_TYPE_GRP_TXT))
            .collect();
        for &r in &rs {
            let n = grp.iter().filter(|f| f.src == r).count();
            assert!(n <= 1, "repeater {r} sent the flood {n} times");
        }
        assert!(grp.len() <= 1 + rs.len(), "storm: {} copies", grp.len());
        let msgs = net.sync_all(b, 10);
        let n = msgs
            .iter()
            .filter_map(|m| ChannelMsg::decode(m))
            .filter(|m| m.text.ends_with(b"ring"))
            .count();
        assert_eq!(n, 1, "b got {n} copies");
    });
}

/// Trace across two repeaters: c — r1 — r2, the companion traces r1,r2 and gets TRACE_DATA
/// with one SNR per hop.
#[test]
fn trace_across_two_repeaters_returns_trace_data() {
    big_stack(|| {
        let mut net = Net::new(9);
        let c = net.add("c", RoleKind::Companion, 1);
        let r1 = net.add("r1", RoleKind::Repeater, 2);
        let r2 = net.add("r2", RoleKind::Repeater, 3);
        net.link(c, r1, good());
        net.link(r1, r2, good());
        net.connect(c);
        let (k1, k2) = (net.key(r1), net.key(r2));
        // Path out and back: r1, r2, r1 (1-byte hashes).
        let path = [k1[0], k2[0], k1[0]];
        let mut f = vec![CMD_SEND_TRACE_PATH];
        f.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.push(0);
        f.extend_from_slice(&path);
        let r = net.request(c, &f).expect("reply");
        assert_eq!(r[0], RESP_CODE_SENT, "{r:02x?}");
        let s = sent(&r);
        assert_eq!(s.tag, 0x1234_5678);
        let td = net
            .wait_for(c, PUSH_CODE_TRACE_DATA, u64::from(s.est_timeout_ms) + 5000)
            .expect("TRACE_DATA");
        let t = TraceData::decode(&td).expect("decodes");
        assert_eq!(t.tag, 0x1234_5678);
        assert_eq!(t.path_hashes, &path[..]);
        assert_eq!(t.path_snrs.len(), 3);
        // Every hop is the default 8 dB link: SNR x4 = 32.
        assert!(t.path_snrs.iter().all(|&s| s == 32), "{:?}", t.path_snrs);
        assert_eq!(t.final_snr_x4, 32);
        let air = net.air();
        assert_eq!(sent_by(&air, r1, PAYLOAD_TYPE_TRACE).len(), 2);
        assert_eq!(sent_by(&air, r2, PAYLOAD_TYPE_TRACE).len(), 1);
    });
}

/// A lossy line (30% each way): the app retries up to three times like the MeshCore app; most
/// messages are confirmed and every confirmed one was delivered.
#[test]
fn lossy_line_messages_get_through_with_app_retries() {
    big_stack(|| {
        let mut net = Net::new(21);
        let c1 = net.add("c1", RoleKind::Companion, 11);
        let r = net.add("r", RoleKind::Repeater, 12);
        let c2 = net.add("c2", RoleKind::Companion, 13);
        net.link(c1, r, good());
        net.link(r, c2, good());
        net.connect(c1);
        net.connect(c2);
        exchange_adverts(&mut net, &[c1, c2]);
        net.link(c1, r, lossy(0.3));
        net.link(r, c2, lossy(0.3));
        let k2 = net.key(c2);
        let mut confirmed = 0;
        for i in 0..10u32 {
            let text = format!("msg {i}");
            let ts = DEFAULT_EPOCH + 1000 + i;
            for attempt in 0..4u8 {
                let s = sent(&net.dm_attempt(c1, &k2, ts, &text, attempt));
                if net
                    .wait_for(
                        c1,
                        PUSH_CODE_SEND_CONFIRMED,
                        u64::from(s.est_timeout_ms) + 500,
                    )
                    .is_some()
                {
                    confirmed += 1;
                    break;
                }
            }
        }
        net.run(10_000);
        let msgs = net.sync_all(c2, 100);
        // App retries may show twice (reference behaviour); count distinct texts.
        let mut texts: Vec<Vec<u8>> = msgs.iter().map(|m| text_of(m)).collect();
        texts.sort();
        texts.dedup();
        // Four lossy hops per round trip: ~24% per attempt, ~67% within four attempts.
        assert!(confirmed >= 4, "only {confirmed}/10 confirmed at 30% loss");
        assert!(texts.len() >= confirmed, "confirmed but not delivered");
        // ACKs on air parse.
        let air = net.air();
        assert!(
            air.iter()
                .filter(|f| ptype(&f.bytes) == Some(PAYLOAD_TYPE_ACK))
                .all(|f| parse(&f.bytes).is_some())
        );
    });
}

/// Six nodes in a line: c1 — r1 — r2 — r3 — r4 — c2. A flooded DM crosses four repeaters, the
/// path is learned, the next DM goes direct over four hops, and a trace over all four works.
#[test]
fn six_node_line_four_hops_dm_path_and_trace() {
    big_stack(|| {
        let mut net = Net::new(17);
        let c1 = net.add("c1", RoleKind::Companion, 1);
        let rs: Vec<NodeId> = (0..4)
            .map(|i| net.add(&format!("r{i}"), RoleKind::Repeater, 50 + i))
            .collect();
        let c2 = net.add("c2", RoleKind::Companion, 2);
        net.link(c1, rs[0], good());
        for w in rs.windows(2) {
            net.link(w[0], w[1], good());
        }
        net.link(rs[3], c2, good());
        net.connect(c1);
        net.connect(c2);
        exchange_adverts(&mut net, &[c1, c2]);
        let k2 = net.key(c2);
        net.take(c1);
        let s = sent(&net.dm(c1, &k2, DEFAULT_EPOCH + 1, "far one"));
        assert_eq!(s.is_flood, 1);
        assert!(
            net.wait_for(
                c1,
                PUSH_CODE_SEND_CONFIRMED,
                u64::from(s.est_timeout_ms) + 5000
            )
            .is_some(),
            "4-hop flood DM not confirmed"
        );
        net.run(5000);
        let s = sent(&net.dm(c1, &k2, DEFAULT_EPOCH + 2, "far two"));
        assert_eq!(s.is_flood, 0, "path over 4 hops not learned");
        assert!(
            net.wait_for(
                c1,
                PUSH_CODE_SEND_CONFIRMED,
                u64::from(s.est_timeout_ms) + 5000
            )
            .is_some(),
            "4-hop direct DM not confirmed within its own timeout + 5 s"
        );
        let texts: Vec<Vec<u8>> = net.sync_all(c2, 10).iter().map(|m| text_of(m)).collect();
        assert_eq!(texts, [b"far one".to_vec(), b"far two".to_vec()]);

        // Trace r0..r3 and back (1-byte hashes): 7 hops.
        let ks: Vec<[u8; 32]> = rs.iter().map(|&r| net.key(r)).collect();
        let path: Vec<u8> = [0, 1, 2, 3, 2, 1, 0].iter().map(|&i| ks[i][0]).collect();
        let mut f = vec![CMD_SEND_TRACE_PATH];
        f.extend_from_slice(&7u32.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.push(0);
        f.extend_from_slice(&path);
        let s = sent(&net.request(c1, &f).expect("reply"));
        let td = net
            .wait_for(c1, PUSH_CODE_TRACE_DATA, u64::from(s.est_timeout_ms) + 5000)
            .expect("TRACE_DATA over 7 hops");
        let t = TraceData::decode(&td).expect("decode");
        assert_eq!(t.path_hashes, &path[..]);
        assert_eq!(t.path_snrs.len(), 7);
    });
}

/// Two repeaters between c1 and c2. The learned path goes through one of them; that repeater
/// then disappears. The direct DM fails; the app resets the path (as the MeshCore app does after
/// failed direct attempts) and floods; the new path through the other repeater is learned and
/// used.
#[test]
fn path_failover_after_repeater_loss_via_reset_path() {
    big_stack(|| {
        let mut net = Net::new(19);
        let c1 = net.add("c1", RoleKind::Companion, 1);
        let ra = net.add("ra", RoleKind::Repeater, 2);
        let rb = net.add("rb", RoleKind::Repeater, 3);
        let c2 = net.add("c2", RoleKind::Companion, 4);
        for r in [ra, rb] {
            net.link(c1, r, good());
            net.link(r, c2, good());
        }
        // The repeaters hear each other, so LBT keeps their copies apart.
        net.link(ra, rb, good());
        net.connect(c1);
        net.connect(c2);
        exchange_adverts(&mut net, &[c1, c2]);
        let k2 = net.key(c2);
        net.take(c1);
        let s = sent(&net.dm(c1, &k2, DEFAULT_EPOCH + 1, "first"));
        assert!(
            net.wait_for(
                c1,
                PUSH_CODE_SEND_CONFIRMED,
                u64::from(s.est_timeout_ms) + 3000
            )
            .is_some()
        );
        net.run(5000);
        // Which repeater carried the direct DM?
        let before = net.air().len();
        let s = sent(&net.dm(c1, &k2, DEFAULT_EPOCH + 2, "second"));
        assert_eq!(s.is_flood, 0);
        assert!(
            net.wait_for(
                c1,
                PUSH_CODE_SEND_CONFIRMED,
                u64::from(s.est_timeout_ms) + 3000
            )
            .is_some()
        );
        let air = net.air();
        let via = air[before..]
            .iter()
            .find(|f| (f.src == ra || f.src == rb) && ptype(&f.bytes) == Some(PAYLOAD_TYPE_TXT_MSG))
            .map(|f| f.src)
            .expect("a repeater forwarded the direct DM");
        let other = if via == ra { rb } else { ra };
        net.sim.unlink(c1, via);
        net.sim.unlink(via, c2);
        net.sim.unlink(ra, rb);

        let s = sent(&net.dm(c1, &k2, DEFAULT_EPOCH + 3, "third"));
        assert_eq!(s.is_flood, 0);
        assert!(
            net.wait_for(
                c1,
                PUSH_CODE_SEND_CONFIRMED,
                u64::from(s.est_timeout_ms) + 3000
            )
            .is_none(),
            "confirmed over a dead path"
        );
        let mut f = vec![meshcore::companion::CMD_RESET_PATH];
        f.extend_from_slice(&k2);
        assert_eq!(net.request(c1, &f).expect("reply"), [RESP_CODE_OK]);
        let s = sent(&net.dm_attempt(c1, &k2, DEFAULT_EPOCH + 3, "third", 1));
        assert_eq!(s.is_flood, 1, "RESET_PATH did not make the next DM flood");
        assert!(
            net.wait_for(
                c1,
                PUSH_CODE_SEND_CONFIRMED,
                u64::from(s.est_timeout_ms) + 3000
            )
            .is_some()
        );
        net.run(5000);
        let before = net.air().len();
        let s = sent(&net.dm(c1, &k2, DEFAULT_EPOCH + 4, "fourth"));
        assert_eq!(s.is_flood, 0, "no new path learned");
        assert!(
            net.wait_for(
                c1,
                PUSH_CODE_SEND_CONFIRMED,
                u64::from(s.est_timeout_ms) + 3000
            )
            .is_some()
        );
        let air = net.air();
        assert!(
            air[before..]
                .iter()
                .any(|f| f.src == other && ptype(&f.bytes) == Some(PAYLOAD_TYPE_TXT_MSG))
        );
    });
}

/// Path discovery (CMD_SEND_PATH_DISCOVERY_REQ) across the repeater returns both paths. It
/// rides on a telemetry request, which a companion only answers when its base telemetry mode
/// allows it (default: deny, as upstream), so c2 allows it first.
#[test]
fn path_discovery_returns_out_and_in_paths() {
    big_stack(|| {
        let (mut net, c1, r, c2) = line();
        exchange_adverts(&mut net, &[c1, c2]);
        let ok = net
            .request(c2, &[meshcore::companion::CMD_SET_OTHER_PARAMS, 0, 2])
            .expect("reply");
        assert_eq!(ok, [RESP_CODE_OK]);
        let k2 = net.key(c2);
        let mut f = vec![meshcore::companion::CMD_SEND_PATH_DISCOVERY_REQ, 0];
        f.extend_from_slice(&k2);
        let s = sent(&net.request(c1, &f).expect("reply"));
        assert_eq!(s.is_flood, 1);
        let d = net
            .wait_for(
                c1,
                meshcore::companion::PUSH_CODE_PATH_DISCOVERY_RESPONSE,
                u64::from(s.est_timeout_ms) + 5000,
            )
            .expect("PATH_DISCOVERY_RESPONSE");
        let dr = meshcore::companion::PathDiscoveryResponse::decode(&d).expect("decode");
        assert_eq!(dr.pub_key_prefix, k2[..6]);
        let kr = net.key(r);
        // One hop each way through r (hash size from the companion's path-hash mode).
        assert_eq!(dr.out_path_len & 63, 1, "{dr:?}");
        assert_eq!(dr.in_path_len & 63, 1, "{dr:?}");
        assert_eq!(dr.out_path[0], kr[0]);
        assert_eq!(dr.in_path[0], kr[0]);
    });
}
