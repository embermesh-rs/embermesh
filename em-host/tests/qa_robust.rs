//! QA: robustness — clock wrap, reboots mid-conversation, factory reset, duty-cycle
//! exhaustion, LBT refusals under a jammer, collisions, heavy loss, hostile companion frames and
//! hostile over-the-air frames, determinism.

pub mod qa_support;

use em_host::medium::NodeId;
use em_host::{RoleKind, SimConfig};
use meshcore::companion::{
    CMD_DEVICE_QUERY, CMD_FACTORY_RESET, CMD_GET_CHANNEL, CMD_SEND_CHANNEL_TXT_MSG, CMD_SIGN_DATA,
    CMD_SIGN_FINISH, CMD_SIGN_START, ContactMsg, ERR_CODE_TABLE_FULL, PUSH_CODE_SEND_CONFIRMED,
    RESP_CODE_DEVICE_INFO, RESP_CODE_ERR, RESP_CODE_OK, RESP_CODE_SIGNATURE,
};
use meshcore::consts::{
    PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_GRP_TXT, ROUTE_TYPE_DIRECT, ROUTE_TYPE_FLOOD,
};
use qa_support::{Net, big_stack, build, exchange_adverts, good, lossy, ptype, sent, sent_by};

/// A tiny deterministic generator for fuzz input.
struct Xs(u64);

impl Xs {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn byte(&mut self) -> u8 {
        (self.next() >> 24) as u8
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.byte()).collect()
    }
}

/// c1 — r — c2 with contacts exchanged and apps connected.
fn line(cfg: SimConfig) -> (Net, NodeId, NodeId, NodeId) {
    let mut net = Net::with_config(cfg);
    let c1 = net.add("c1", RoleKind::Companion, 11);
    let r = net.add("r", RoleKind::Repeater, 12);
    let c2 = net.add("c2", RoleKind::Companion, 13);
    net.link(c1, r, good());
    net.link(r, c2, good());
    net.connect(c1);
    net.connect(c2);
    exchange_adverts(&mut net, &[c1, c2]);
    net.take(c1);
    net.take(c2);
    (net, c1, r, c2)
}

/// Sends a DM and waits for its confirmation (one attempt).
fn dm_ok(net: &mut Net, from: NodeId, to: NodeId, ts: u32, text: &str) -> bool {
    let k = net.key(to);
    let s = sent(&net.dm(from, &k, ts, text));
    net.wait_for(
        from,
        PUSH_CODE_SEND_CONFIRMED,
        u64::from(s.est_timeout_ms) + 3000,
    )
    .is_some()
}

fn synced_texts(net: &mut Net, c: NodeId) -> Vec<String> {
    net.sync_all(c, 50)
        .iter()
        .filter_map(|m| ContactMsg::decode(m).map(|m| String::from_utf8_lossy(m.data).into_owned()))
        .collect()
}

/// A probe on the role modem (probes boot on the host's default SF8 modem).
fn probe(net: &mut Net, name: &str, like: NodeId) -> NodeId {
    let p = net.add(name, RoleKind::Probe, 99);
    let (modem, _) = net.sim.medium().borrow().modem_of(like).expect("modem");
    net.sim.set_modem(p, modem).expect("set modem");
    p
}

// ---- clock wrap -------------------------------------------------------------------------------

/// The node clock starts 40 s before u32::MAX: adverts, a flooded DM, its ACK and path return,
/// and a direct DM all straddle the wrap.
#[test]
fn clock_wrap_dm_ack_path_learning_across_u32_max() {
    big_stack(|| {
        let (mut net, c1, _r, c2) = line(SimConfig {
            seed: 61,
            start_offset: u32::MAX - 40_000,
            ..SimConfig::default()
        });
        // exchange_adverts ran ~26 s; the wrap is ~14 s away.
        assert!(dm_ok(&mut net, c1, c2, 1_800_000_000, "before wrap"));
        net.run(20_000); // past the wrap
        assert!(net.sim.clock().wrapped() < 1_000_000, "clock did not wrap");
        assert!(dm_ok(&mut net, c1, c2, 1_800_000_100, "after wrap 1"));
        assert!(dm_ok(&mut net, c1, c2, 1_800_000_200, "after wrap 2"));
        let t = synced_texts(&mut net, c2);
        assert_eq!(t, ["before wrap", "after wrap 1", "after wrap 2"]);
    });
}

/// A repeater whose clock wraps keeps its periodic flood advert schedule: it must still advert
/// within a few intervals after the wrap (no timer stuck ~49 days in the future).
#[test]
fn clock_wrap_repeater_keeps_advertising_and_answering() {
    big_stack(|| {
        let mut net = Net::with_config(SimConfig {
            seed: 62,
            start_offset: u32::MAX - 5_000,
            ..SimConfig::default()
        });
        let r = net.add("r", RoleKind::Repeater, 1);
        let p = probe(&mut net, "p", r);
        net.link(r, p, good());
        net.run(60_000);
        // Initial zero-hop advert 10 s after boot — after the wrap.
        let adverts = sent_by(&net.air(), r, PAYLOAD_TYPE_ADVERT);
        assert!(!adverts.is_empty(), "no advert after the clock wrapped");
        // The CLI still works and the clock reads sane.
        net.sim.cli(r, "clock").expect("cli");
        net.run(10);
        let out = net.sim.console_output(r);
        assert!(out.contains("  -> "), "{out:?}");
    });
}

// ---- reboots and factory reset ---------------------------------------------------------------

#[test]
fn receiver_reboot_mid_conversation_keeps_contact_and_learned_path() {
    big_stack(|| {
        let (mut net, c1, _r, c2) = line(SimConfig {
            seed: 63,
            ..SimConfig::default()
        });
        assert!(dm_ok(&mut net, c1, c2, 1_767_300_000, "one"));
        net.run(10_000); // lazy contact writes
        net.sim.reboot(c2).expect("reboot");
        net.connect(c2);
        // c1 still uses its learned direct path; c2 still knows c1 and ACKs.
        assert!(dm_ok(&mut net, c1, c2, 1_767_300_010, "two"));
        let t = synced_texts(&mut net, c2);
        assert_eq!(
            t,
            ["two"],
            "the RAM offline queue starts empty after reboot"
        );
        // And c2 can answer (its contact for c1 survived with a usable secret).
        assert!(dm_ok(&mut net, c2, c1, 1_767_300_020, "back"));
    });
}

#[test]
fn repeater_reboot_while_message_in_flight_then_retry_succeeds() {
    big_stack(|| {
        let (mut net, c1, r, c2) = line(SimConfig {
            seed: 64,
            ..SimConfig::default()
        });
        let k2 = net.key(c2);
        let s = sent(&net.dm(c1, &k2, 1_767_300_000, "lost"));
        net.run(150);
        net.sim.reboot(r).expect("reboot");
        net.run(u64::from(s.est_timeout_ms) + 2000);
        net.take(c1);
        net.run(15_000);
        assert!(dm_ok(&mut net, c1, c2, 1_767_300_001, "after reboot"));
    });
}

#[test]
fn companion_factory_reset_new_identity_empty_tables_default_channel() {
    big_stack(|| {
        let (mut net, c1, _r, c2) = line(SimConfig {
            seed: 65,
            ..SimConfig::default()
        });
        let old = net.key(c1);
        let boots = net.sim.boot_count(c1);
        let mut f = vec![CMD_FACTORY_RESET];
        f.extend_from_slice(b"reset");
        assert_eq!(net.request(c1, &f).expect("reply"), [RESP_CODE_OK]);
        net.run(5000);
        assert_eq!(net.sim.boot_count(c1), boots + 1, "no reboot after reset");
        let rep = net.sim.boot_report(c1).expect("report");
        assert_eq!(rep.identity, embermesh::role::IdentitySource::Generated);
        assert_ne!(net.key(c1), old, "identity survived a factory reset");
        net.connect(c1);
        // No contacts (the dump holds only the v-contact, on by default); channel 0 is Public
        // again.
        let r = net
            .request(c1, &[meshcore::companion::CMD_GET_CONTACTS])
            .expect("reply");
        assert_eq!(&r[1..5], &1u32.to_le_bytes());
        net.run(100);
        net.connect(c1);
        let ch = net.request(c1, &[CMD_GET_CHANNEL, 0]).expect("reply");
        assert_eq!(&ch[2..8], b"Public");
        // c2 still has the old key; a DM to the old identity cannot be confirmed.
        let _ = c2;
    });
}

#[test]
fn repeater_erase_resets_identity_acl_and_prefs() {
    big_stack(|| {
        let mut net = Net::new(66);
        let r = net.add("r", RoleKind::Repeater, 1);
        let old = net.key(r);
        net.sim.cli(r, "set name Before").expect("cli");
        net.run(3000);
        net.sim.cli(r, "erase").expect("cli");
        net.run(5000);
        let out = net.sim.console_output(r);
        assert!(out.contains("File system erase: OK - rebooting"), "{out:?}");
        assert_ne!(net.key(r), old, "identity kept after erase");
        net.sim.console_output(r);
        net.sim.cli(r, "get name").expect("cli");
        net.run(10);
        let out = net.sim.console_output(r);
        assert!(!out.contains("Before"), "prefs kept after erase: {out:?}");
    });
}

// ---- duty cycle, LBT, collisions, loss -------------------------------------------------------

/// A probe floods 3 h of distinct group packets at one per second through a repeater with the
/// default 10 % duty cycle. The repeater's airtime may not exceed its budget: the 360 s starting
/// bucket plus 10 % of the elapsed time.
#[test]
fn repeater_duty_cycle_caps_airtime_under_flood_load() {
    big_stack(|| {
        let mut net = Net::new(67);
        let r = net.add("r", RoleKind::Repeater, 1);
        let p = probe(&mut net, "p", r);
        net.link(p, r, good());
        let mut rng = Xs(0x9E37_79B9_7F4A_7C15);
        let total_ms: u64 = 3 * 3_600_000;
        let mut t = 0;
        while t < total_ms {
            let mut payload = vec![0x11];
            payload.extend(rng.bytes(60));
            net.sim
                .probe_send(
                    p,
                    &build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_GRP_TXT, &[], &payload),
                )
                .expect("probe");
            net.run(1000);
            t += 1000;
        }
        let air: u64 = net
            .air()
            .iter()
            .filter(|f| f.src == r)
            .map(|f| f.end_ms - f.start_ms)
            .sum();
        let cap = 360_000 + total_ms / 10;
        // After the starting bucket is spent, each hour stays within 10 % (+2 % slack).
        let mut hour = [0u64; 3];
        for f in net.air().iter().filter(|f| f.src == r) {
            hour[(f.start_ms / 3_600_000).min(2) as usize] += f.end_ms - f.start_ms;
        }
        for (i, h) in hour.iter().enumerate().skip(1) {
            assert!(*h <= 367_200, "hour {i}: {h} ms of airtime (> 10 %)");
        }
        assert!(
            air <= cap + cap / 50,
            "repeater airtime {air} ms over {total_ms} ms exceeds {cap} ms"
        );
        // And it did forward a substantial amount (the gate is not simply closed).
        assert!(air >= cap / 2, "repeater only used {air} ms of {cap} ms");
    });
}

/// Transmissions that started while another frame audible to the sender was on air (an LBT
/// violation), as (sender, start ms). `skip` lists nodes that send blind on purpose.
fn lbt_violations(net: &Net, skip: &[NodeId]) -> Vec<(NodeId, u64)> {
    let air = net.air();
    let m = net.sim.medium().borrow();
    let mut out = Vec::new();
    for f in &air {
        if skip.contains(&f.src) {
            continue;
        }
        let busy = air.iter().any(|g| {
            g.src != f.src
                && g.start_ms < f.start_ms
                && f.start_ms < g.end_ms
                && m.link(g.src, f.src).is_some()
                && g.cfg.sf == f.cfg.sf
        });
        if busy {
            out.push((f.src, f.start_ms));
        }
    }
    out
}

/// A jammer heard only by c1 keeps the channel busy for ~18 s while c1 wants to send. c1 never
/// starts a transmission over it (LBT), and once the jam is over an app retry is confirmed.
#[test]
fn lbt_jammer_never_talked_over_and_dm_confirmed_after_jam() {
    big_stack(|| {
        let (mut net, c1, r, c2) = line(SimConfig {
            seed: 68,
            ..SimConfig::default()
        });
        let j = probe(&mut net, "jam", r);
        net.link(j, c1, good());
        net.sim.probe(j).expect("probe").listen_first = false;
        for _ in 0..45 {
            let junk = build(ROUTE_TYPE_DIRECT, 0x0E, &[0xEE], &[0xAA; 100]);
            net.sim.probe_send(j, &junk).expect("probe");
        }
        net.run(100);
        let k2 = net.key(c2);
        let ts = 1_767_300_000;
        net.dm(c1, &k2, ts, "through the jam");
        net.run(30_000);
        let v = lbt_violations(&net, &[j]);
        assert!(v.is_empty(), "talked over the jammer: {v:?}");
        let mut ok = net.take_code(c1, PUSH_CODE_SEND_CONFIRMED).is_some();
        for attempt in 1..4u8 {
            if ok {
                break;
            }
            let s = sent(&net.dm_attempt(c1, &k2, ts, "through the jam", attempt));
            ok = net
                .wait_for(
                    c1,
                    PUSH_CODE_SEND_CONFIRMED,
                    u64::from(s.est_timeout_ms) + 3000,
                )
                .is_some();
        }
        assert!(ok, "never confirmed after the jam ended");
        assert!(synced_texts(&mut net, c2).contains(&"through the jam".to_string()));
    });
}

/// Hidden terminals: a and b hear only the repeater and both DM c at the same instant, so the
/// first attempts collide at the repeater. Their apps then retry on their own timers (b 3 s
/// after a); both get through.
#[test]
fn hidden_terminals_collide_and_recover_with_retries() {
    big_stack(|| {
        let mut net = Net::new(69);
        let a = net.add("a", RoleKind::Companion, 1);
        let b = net.add("b", RoleKind::Companion, 2);
        let r = net.add("r", RoleKind::Repeater, 3);
        let c = net.add("c", RoleKind::Companion, 4);
        for x in [a, b, c] {
            net.link(x, r, good());
            net.connect(x);
        }
        exchange_adverts(&mut net, &[a, b, c]);
        net.take(a);
        net.take(b);
        let kc = net.key(c);
        let mut done = [false; 2];
        for attempt in 0..4u8 {
            for (i, &x) in [a, b].iter().enumerate() {
                if !done[i] {
                    net.dm_attempt(x, &kc, 1_767_300_000 + i as u32, "hi", attempt);
                }
                if attempt > 0 {
                    net.run(3000);
                }
            }
            net.run(12_000);
            for (i, &x) in [a, b].iter().enumerate() {
                if !net.take_all(x, PUSH_CODE_SEND_CONFIRMED).is_empty() {
                    done[i] = true;
                }
            }
            if done.iter().all(|&d| d) {
                break;
            }
        }
        assert_eq!(done, [true, true]);
        let collided = net.air().iter().any(|f| {
            f.heard
                .iter()
                .any(|(_, fate)| *fate == em_host::medium::Fate::Collided)
        });
        assert!(collided, "the scenario did not produce a collision");
        let v = lbt_violations(&net, &[]);
        assert!(v.is_empty(), "LBT violations: {v:?}");
    });
}

/// Every link loses half its frames in a partial mesh of three repeaters. Over many floods no
/// repeater ever transmits the same packet twice (dedup holds under loss).
#[test]
fn fifty_percent_loss_partial_mesh_no_repeater_retransmits_a_packet_twice() {
    big_stack(|| {
        let mut net = Net::new(70);
        let a = net.add("a", RoleKind::Companion, 1);
        let rs: Vec<NodeId> = (0..3)
            .map(|i| net.add(&format!("r{i}"), RoleKind::Repeater, 10 + i))
            .collect();
        let b = net.add("b", RoleKind::Companion, 2);
        net.link(a, rs[0], lossy(0.5));
        net.link(a, rs[1], lossy(0.5));
        net.link(rs[0], rs[1], lossy(0.5));
        net.link(rs[1], rs[2], lossy(0.5));
        net.link(rs[0], rs[2], lossy(0.5));
        net.link(rs[2], b, lossy(0.5));
        net.connect(a);
        net.connect(b);
        for i in 0..30u32 {
            let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
            f.extend_from_slice(&(1_767_300_000 + i).to_le_bytes());
            f.extend_from_slice(format!("m{i}").as_bytes());
            assert_eq!(net.request(a, &f).expect("reply"), [RESP_CODE_OK]);
            net.run(8000);
        }
        let air = net.air();
        for &r in &rs {
            let mut seen = std::collections::BTreeSet::new();
            for f in air.iter().filter(|f| f.src == r) {
                if ptype(&f.bytes) != Some(PAYLOAD_TYPE_GRP_TXT) {
                    continue;
                }
                let p = qa_support::parse(&f.bytes).expect("parse");
                assert!(
                    seen.insert(p.payload[..usize::from(p.payload_len)].to_vec()),
                    "repeater {r} sent a packet twice"
                );
            }
        }
        let got = net.sync_all(b, 50).len();
        assert!(got > 0, "nothing at all got through");
    });
}

// ---- hostile input ---------------------------------------------------------------------------

/// Random companion frames of every opcode and length: the node never panics, every frame gets
/// a reply, and it still answers the handshake afterwards.
#[test]
fn hostile_companion_frames_every_opcode_get_a_reply_and_no_panic() {
    big_stack(|| {
        let mut net = Net::new(71);
        let c = net.add("c", RoleKind::Companion, 1);
        let other = net.add("other", RoleKind::Companion, 2);
        net.link(c, other, good());
        net.connect(c);
        let mut rng = Xs(0xDEAD_BEEF_CAFE_F00D);
        let mut silent: Vec<(u8, usize)> = Vec::new();
        for op in 0..=255u8 {
            // These would stop the node or swap its identity; covered elsewhere.
            if matches!(op, 19 | 24 | 51) {
                continue;
            }
            for len in [
                1usize, 2, 3, 5, 9, 13, 14, 33, 34, 50, 66, 100, 147, 175, 176,
            ] {
                let mut f = rng.bytes(len);
                f[0] = op;
                let got = net.send(c, &f);
                net.run(30);
                if !got.iter().any(|g| g[0] < 0x80) {
                    silent.push((op, len));
                }
                net.take(c);
            }
        }
        net.run(30_000);
        net.connect(c);
        let r = net.request(c, &[CMD_DEVICE_QUERY, 3]).expect("reply");
        assert_eq!(r[0], RESP_CODE_DEVICE_INFO);
        assert!(
            silent.is_empty(),
            "frames with no reply (opcode, len): {silent:?}"
        );
    });
}

#[test]
fn sign_data_overflow_is_refused_and_signing_still_works() {
    big_stack(|| {
        let mut net = Net::new(72);
        let c = net.add("c", RoleKind::Companion, 1);
        net.connect(c);
        let r = net.request(c, &[CMD_SIGN_START]).expect("reply");
        assert_eq!(r[0], meshcore::companion::RESP_CODE_SIGN_START);
        let mut refused = false;
        for _ in 0..60 {
            let mut f = vec![CMD_SIGN_DATA];
            f.extend_from_slice(&[0x55; 170]);
            let r = net.request(c, &f).expect("reply");
            if r == [RESP_CODE_ERR, ERR_CODE_TABLE_FULL] {
                refused = true;
            }
        }
        assert!(refused, "8 KiB sign buffer never refused");
        let r = net.request(c, &[CMD_SIGN_FINISH]).expect("reply");
        assert_eq!(r[0], RESP_CODE_SIGNATURE);
    });
}

/// A probe sends thousands of malformed and random frames at a repeater and a companion. They
/// survive, never relay a frame that does not parse, and a normal DM works afterwards.
#[test]
fn hostile_over_the_air_frames_do_not_break_repeater_or_companion() {
    big_stack(|| {
        let (mut net, c1, r, c2) = line(SimConfig {
            seed: 73,
            ..SimConfig::default()
        });
        let p = probe(&mut net, "evil", r);
        net.link(p, r, good());
        net.link(p, c1, good());
        let mut rng = Xs(0x1234_5678_9ABC_DEF1);
        let start = net.air().len();
        for i in 0..3000u32 {
            let f = match i % 4 {
                // Fully random bytes.
                0 => {
                    let n = 1 + rng.below(255);
                    rng.bytes(n)
                }
                // Valid header, random type, random path length byte, random payload.
                1 => {
                    let route = rng.byte() & 3;
                    let ty = rng.byte() & 0x0F;
                    let mut f = vec![route | (ty << 2)];
                    if route == 0 || route == 3 {
                        f.extend(rng.bytes(4));
                    }
                    f.push(rng.byte());
                    let n = rng.below(200);
                    f.extend(rng.bytes(n));
                    f
                }
                // Plausible packets of every type with short payloads.
                2 => {
                    let ty = rng.byte() & 0x0F;
                    let pl = rng.below(12);
                    let hops = rng.below(4);
                    let path = rng.bytes(hops);
                    let route = if rng.byte() & 1 == 0 {
                        ROUTE_TYPE_FLOOD
                    } else {
                        ROUTE_TYPE_DIRECT
                    };
                    build(route, ty, &path, &rng.bytes(pl))
                }
                // Traces and paths aimed at the repeater's hash with odd flags.
                _ => {
                    let k = net.key(r);
                    let mut payload = rng.bytes(9);
                    payload[8] = rng.byte();
                    payload.extend(std::iter::repeat_n(k[0], rng.below(70)));
                    build(ROUTE_TYPE_DIRECT, 0x09, &[], &payload)
                }
            };
            net.sim.probe_send(p, &f).expect("probe");
            net.run(400);
        }
        net.run(30_000);
        assert!(net.sim.is_on(r) && net.sim.is_on(c1));
        for f in &net.air()[start..] {
            if f.src == r || f.src == c1 {
                assert!(
                    qa_support::parse(&f.bytes).is_some(),
                    "node {} transmitted an unparseable frame",
                    f.src
                );
            }
        }
        net.take(c1);
        net.sync_all(c1, 300);
        assert!(dm_ok(&mut net, c1, c2, 1_767_400_000, "still alive"));
    });
}

// ---- determinism -----------------------------------------------------------------------------

/// One transmission as compared between runs: sender, start, end, bytes, listener fates.
type AirRecord = (usize, u64, u64, Vec<u8>, String);

fn scenario(seed: u64) -> (Vec<AirRecord>, Vec<Vec<Vec<u8>>>) {
    let (mut net, c1, _r, c2) = line(SimConfig {
        seed,
        ..SimConfig::default()
    });
    net.link(c1, 1, lossy(0.2));
    for i in 0..5u32 {
        let _ = dm_ok(&mut net, c1, c2, 1_767_300_000 + i, &format!("d{i}"));
    }
    let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
    f.extend_from_slice(&1_767_300_100u32.to_le_bytes());
    f.extend_from_slice(b"chan");
    net.request(c2, &f);
    net.run(20_000);
    let air = net
        .air()
        .iter()
        .map(|f| {
            (
                f.src,
                f.start_ms,
                f.end_ms,
                f.bytes.clone(),
                format!("{:?}", f.heard),
            )
        })
        .collect();
    (air, net.inbox.clone())
}

#[test]
fn same_seed_same_air_log_and_app_frames() {
    big_stack(|| {
        let (a1, i1) = scenario(80);
        let (a2, i2) = scenario(80);
        assert!(a1.len() > 10);
        assert_eq!(a1, a2, "air logs differ for the same seed");
        assert_eq!(i1, i2, "app frames differ for the same seed");
        let (a3, _) = scenario(81);
        assert_ne!(
            a1, a3,
            "a different seed changed nothing (loss RNG unused?)"
        );
    });
}

/// Periodic adverts keep their rhythm across the clock wrap: a 60-minute local advert interval,
/// clock starting 30 minutes before u32::MAX, 5 hours of run time.
#[test]
fn clock_wrap_periodic_adverts_keep_their_interval() {
    big_stack(|| {
        let mut net = Net::with_config(SimConfig {
            seed: 74,
            start_offset: u32::MAX - 30 * 60_000,
            ..SimConfig::default()
        });
        let r = net.add("r", RoleKind::Repeater, 1);
        let p = probe(&mut net, "p", r);
        net.link(r, p, good());
        net.sim.cli(r, "set advert.interval 60").expect("cli");
        net.run(10);
        let out = net.sim.console_output(r);
        assert!(out.contains("OK"), "{out:?}");
        net.run(5 * 3_600_000);
        let starts: Vec<u64> = sent_by(&net.air(), r, PAYLOAD_TYPE_ADVERT)
            .iter()
            .map(|f| f.start_ms)
            .collect();
        assert!(
            starts.len() >= 5,
            "only {} adverts in 5 h: {starts:?}",
            starts.len()
        );
        let gaps: Vec<u64> = starts.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(
            gaps.iter().all(|&g| g <= 2 * 3_600_000),
            "advert gap over 2 h (timer stuck across the wrap?): {starts:?}"
        );
    });
}

/// A DM sent 50 ms before the node clock wraps: the ACK arrives after the wrap and the reported
/// round-trip time is the real one (not ~49 days).
#[test]
fn clock_wrap_send_confirmed_trip_time_is_sane() {
    big_stack(|| {
        let (mut net, c1, _r, c2) = line(SimConfig {
            seed: 75,
            start_offset: u32::MAX - 60_000,
            ..SimConfig::default()
        });
        let to_wrap = u64::from(u32::MAX - net.sim.clock().wrapped());
        assert!(to_wrap > 100, "setup ran past the wrap");
        net.run(to_wrap - 50);
        let k2 = net.key(c2);
        let s = sent(&net.dm(c1, &k2, 1_767_300_000, "wrap"));
        let conf = net
            .wait_for(
                c1,
                PUSH_CODE_SEND_CONFIRMED,
                u64::from(s.est_timeout_ms) + 3000,
            )
            .expect("confirmed across the wrap");
        assert!(net.sim.clock().wrapped() < 1_000_000);
        let c = meshcore::companion::SendConfirmed::decode(&conf).expect("decode");
        assert!(c.trip_time_ms < 10_000, "trip time {} ms", c.trip_time_ms);
    });
}

/// A flood frame with an explicit path-length byte (hash size in the top two bits).
fn flood_with_path(ty: u8, path_len_byte: u8, path: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut f = vec![ROUTE_TYPE_FLOOD | (ty << 2), path_len_byte];
    f.extend_from_slice(path);
    f.extend_from_slice(payload);
    f
}

/// Loop detection (default moderate): a flood whose path already holds the repeater's hash
/// twice (1-byte hashes) or once (2-byte hashes) is not forwarded; one 1-byte occurrence is.
#[test]
fn repeater_loop_detection_drops_floods_that_already_passed_it() {
    big_stack(|| {
        let mut net = Net::new(76);
        let r = net.add("r", RoleKind::Repeater, 1);
        let p = probe(&mut net, "p", r);
        net.link(p, r, good());
        net.run(12_000);
        let k = net.key(r);
        let mut rng = Xs(77);
        let forwarded = |net: &mut Net, f: Vec<u8>| {
            let before = sent_by(&net.air(), r, PAYLOAD_TYPE_GRP_TXT).len();
            net.sim.probe_send(p, &f).expect("probe");
            net.run(5000);
            sent_by(&net.air(), r, PAYLOAD_TYPE_GRP_TXT).len() - before
        };
        let mut pl = || {
            let mut v = vec![0x11];
            v.extend(rng.bytes(40));
            v
        };
        let once = flood_with_path(PAYLOAD_TYPE_GRP_TXT, 2, &[0x01, k[0]], &pl());
        assert_eq!(forwarded(&mut net, once), 1, "one own 1-byte hash: forward");
        let twice = flood_with_path(PAYLOAD_TYPE_GRP_TXT, 3, &[k[0], 0x02, k[0]], &pl());
        assert_eq!(forwarded(&mut net, twice), 0, "own hash twice: loop");
        let two_byte = flood_with_path(PAYLOAD_TYPE_GRP_TXT, 0x40 | 2, &[1, 2, k[0], k[1]], &pl());
        assert_eq!(forwarded(&mut net, two_byte), 0, "own 2-byte hash: loop");
        let other = flood_with_path(PAYLOAD_TYPE_GRP_TXT, 0x40 | 1, &[k[0], k[1] ^ 0xFF], &pl());
        assert_eq!(
            forwarded(&mut net, other),
            1,
            "2-byte hash that is not ours"
        );
    });
}

/// Garbage on the USB console (binary, an over-long line, lone CRs, backspaces) does not wedge
/// the CLI: `ver` still answers.
#[test]
fn console_garbage_does_not_wedge_the_cli() {
    big_stack(|| {
        let mut net = Net::new(78);
        let r = net.add("r", RoleKind::Repeater, 1);
        let c = net.add("c", RoleKind::Companion, 2);
        let mut rng = Xs(79);
        for node in [r, c] {
            let junk: String = (0..2000)
                .map(|_| char::from(rng.byte() & 0x7F))
                .filter(|&ch| ch != '\r' && ch != '\n')
                .collect();
            net.sim.cli(node, &junk).expect("cli");
            net.sim
                .cli(node, "\u{8}\u{8}\u{8}\u{7f}\u{1b}[A")
                .expect("cli");
            net.sim.cli(node, "").expect("cli");
            net.sim.cli(node, "set").expect("cli");
            net.sim.cli(node, "get").expect("cli");
            net.run(100);
            net.sim.console_output(node);
            net.sim.cli(node, "ver").expect("cli");
            net.run(100);
            let out = net.sim.console_output(node);
            assert!(out.contains("1.18.2-zephcore"), "node {node}: {out:?}");
        }
    });
}
