//! Damaged-packet recovery end to end: links that corrupt frames, a companion that recovers
//! text from them, and the guarantees around it (nothing forwarded, nothing acked, copies
//! merged, intact copies hide damaged ones).

pub mod qa_support;

use em_host::RoleKind;
use em_host::medium::{AirFrame, Fate, Medium, NodeId};
use em_host::sim::DEFAULT_EPOCH;
use em_host::{SimClock, SimRadio};
use embermesh::radio_ctl::RadioCtl;
use embermesh::tx_guard::TxGate;
use meshcore::companion::{CMD_SEND_CHANNEL_TXT_MSG, CMD_SET_CHANNEL, ChannelMsg, RESP_CODE_OK};
use meshcore::consts::{MAX_TRANS_UNIT, PAYLOAD_TYPE_GRP_TXT};
use meshcore::radio::Radio;
use qa_support::{Net, big_stack, good, sent_by};

/// A text long enough for five ciphertext blocks once the sender's name is in front.
const TEXT: &str = "damaged packets can still be read block by block, mostly";

fn fates(air: &[AirFrame], i: usize) -> Vec<(NodeId, Fate)> {
    air[i].heard.clone()
}

/// The medium alone: a corrupting link flips 4 to 8 distinct bits in a 5-byte run, counts a
/// receive error, keeps the frame out of the receive queue, and fills the damaged slot only
/// while capture is on and the slot is free.
#[test]
fn a_corrupting_link_feeds_only_the_damaged_slot() {
    let clock = SimClock::new(0);
    let m = Medium::new_ref(clock.clone(), 7);
    let mut a = SimRadio::attach(&m);
    let mut b = SimRadio::attach(&m);
    a.ctl().set_tx_gate(TxGate::Open);
    m.borrow_mut()
        .set_link(a.id(), b.id(), em_host::LinkParams::default());
    m.borrow_mut().set_corrupt_tail(a.id(), b.id(), 1.0, 8);
    assert!(b.ctl().set_damaged_capture(true));
    let frame: Vec<u8> = (0..40u8).collect();
    let mut t = 0;
    let mut send = |a: &mut SimRadio| {
        a.start_send_raw(&frame).expect("send");
        t += 2_000;
        clock.advance_to(t);
        m.borrow_mut().finish_due();
        let _ = a.take_send_outcome();
    };

    send(&mut a);
    let mut buf = [0u8; MAX_TRANS_UNIT];
    assert_eq!(b.recv_raw(&mut buf), None, "never in the receive queue");
    assert_eq!(b.stats().recv_errors, 1);
    let meta = b.ctl().take_damaged(&mut buf).expect("captured");
    let got = &buf[..usize::from(meta.len)];
    assert_eq!(got.len(), frame.len());
    let flipped: u32 = got
        .iter()
        .zip(&frame)
        .map(|(x, y)| (x ^ y).count_ones())
        .sum();
    assert!((4..=8).contains(&flipped), "{flipped} bits");
    let changed: Vec<usize> = (0..frame.len()).filter(|&i| got[i] != frame[i]).collect();
    assert!(
        changed.iter().all(|&i| (32..37).contains(&i)),
        "{changed:?}"
    );
    assert_eq!(
        fates(m.borrow().air_log(), 0),
        vec![(b.id(), Fate::Damaged)]
    );

    // A full slot drops the next one.
    send(&mut a);
    send(&mut a);
    assert_eq!(m.borrow().damaged_stats(b.id()), (2, 1));
    assert!(b.ctl().take_damaged(&mut buf).is_some());
    assert!(b.ctl().take_damaged(&mut buf).is_none());

    // Capture off: counted as an error, kept nowhere.
    assert!(b.ctl().set_damaged_capture(false));
    send(&mut a);
    assert_eq!(b.stats().recv_errors, 4);
    assert!(b.ctl().take_damaged(&mut buf).is_none());
    assert_eq!(b.recv_raw(&mut buf), None);

    // Probability 0 removes the corruption: the frame is delivered intact.
    m.borrow_mut().set_corrupt(a.id(), b.id(), 0.0);
    send(&mut a);
    let meta = b.recv_raw(&mut buf).expect("intact");
    assert_eq!(&buf[..usize::from(meta.len)], &frame[..]);
}

/// Sends `text` on the public channel from companion `c`.
fn channel_send(net: &mut Net, c: NodeId, text: &str) {
    let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
    f.extend_from_slice(&(DEFAULT_EPOCH + 5).to_le_bytes());
    f.extend_from_slice(text.as_bytes());
    let ok = net.request(c, &f).expect("reply");
    assert_eq!(ok[0], RESP_CODE_OK);
}

/// Runs a console command and returns the reply line.
fn cli(net: &mut Net, n: NodeId, line: &str) -> String {
    net.sim.console_output(n);
    net.sim.cli(n, line).expect("cli");
    net.run(5);
    let out = net.sim.console_output(n);
    let reply = out.split("-> ").nth(1).unwrap_or(&out);
    reply.trim_end().to_string()
}

/// Sender `s`, repeaters `r1` and `r2` (each in range of `s`, not of each other) and companion
/// `c`, which hears `s` only through the repeaters. `c` runs recovery and has a `Damaged`
/// channel at index 1. Collisions are off, so the two repeated copies both arrive.
struct World {
    net: Net,
    s: NodeId,
    r1: NodeId,
    r2: NodeId,
    c: NodeId,
}

fn world(seed: u64, dmg: bool) -> World {
    let mut net = Net::new(seed);
    let s = net.add("s", RoleKind::Companion, seed * 10 + 1);
    let r1 = net.add("r1", RoleKind::Repeater, seed * 10 + 2);
    let r2 = net.add("r2", RoleKind::Repeater, seed * 10 + 3);
    let c = net.add("c", RoleKind::Companion, seed * 10 + 4);
    net.sim.medium().borrow_mut().collisions = false;
    for r in [r1, r2] {
        net.link(s, r, good());
        net.link(r, c, good());
    }
    net.connect(s);
    net.connect(c);
    if dmg {
        assert_eq!(cli(&mut net, c, "dmg on"), "OK");
    }
    let mut f = vec![CMD_SET_CHANNEL, 1];
    let mut name = [0u8; 32];
    name[..7].copy_from_slice(b"Damaged");
    f.extend_from_slice(&name);
    f.extend_from_slice(&[0x5A; 16]);
    assert_eq!(net.request(c, &f).expect("set channel")[0], RESP_CODE_OK);
    World { net, s, r1, r2, c }
}

/// Channel messages `c` holds, as `(channel index, text)`.
fn messages(net: &mut Net, c: NodeId) -> Vec<(u8, String)> {
    net.sync_all(c, 10)
        .iter()
        .filter_map(|m| ChannelMsg::decode(m))
        .map(|m| (m.channel_idx, String::from_utf8_lossy(m.text).into_owned()))
        .collect()
}

/// Frames `n` sent from air log index `from` on.
fn sent_from(air: &[AirFrame], from: usize, n: NodeId) -> usize {
    air[from..].iter().filter(|f| f.src == n).count()
}

/// Both repeated copies are damaged in different blocks: merged, every block good, the MAC
/// checks out, and the whole text is shown as `dmg+` in the Damaged channel. The companion
/// forwards nothing and sends nothing.
#[test]
fn two_damaged_copies_merge_into_a_verified_message() {
    big_stack(|| {
        let World {
            mut net,
            s,
            r1,
            r2,
            c,
        } = world(51, true);
        // r1's copy loses the last block, r2's an earlier one.
        net.sim
            .medium()
            .borrow_mut()
            .set_corrupt_tail(r1, c, 1.0, 10);
        net.sim
            .medium()
            .borrow_mut()
            .set_corrupt_tail(r2, c, 1.0, 42);
        let start = net.air().len();
        channel_send(&mut net, s, TEXT);
        net.run(30_000);
        let air = net.air();
        assert_eq!(sent_by(&air[start..], r1, PAYLOAD_TYPE_GRP_TXT).len(), 1);
        assert_eq!(sent_by(&air[start..], r2, PAYLOAD_TYPE_GRP_TXT).len(), 1);
        let damaged = sent_by(&air[start..], r1, PAYLOAD_TYPE_GRP_TXT)
            .iter()
            .chain(&sent_by(&air[start..], r2, PAYLOAD_TYPE_GRP_TXT))
            .flat_map(|f| f.heard.iter())
            .filter(|h| **h == (c, Fate::Damaged))
            .count();
        assert_eq!(damaged, 2, "both copies reached c damaged");
        assert_eq!(sent_from(&air, start, c), 0, "c forwards and sends nothing");

        let msgs = messages(&mut net, c);
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        let (idx, text) = &msgs[0];
        assert_eq!(*idx, 1);
        assert!(text.starts_with("dmg+ #Public: "), "{text}");
        assert!(text.ends_with(TEXT), "{text}");
        let st = cli(&mut net, c, "get dmg");
        // `crc` also counts the repeaters' adverts, damaged on the same links.
        assert!(st.starts_with("> on all=off chan=1 crc="), "{st}");
        assert!(st.contains(" read=2 shown=1 "), "{st}");
        assert!(st.contains(" merged=1 "), "{st}");
        assert!(cli(&mut net, c, "get dmg.log").contains("#Public 5/5 dmg+"));
    });
}

/// One copy intact, one damaged: the intact one is delivered and the damaged one hidden.
#[test]
fn an_intact_copy_hides_the_damaged_one() {
    big_stack(|| {
        let World {
            mut net, s, r1, c, ..
        } = world(52, true);
        net.sim
            .medium()
            .borrow_mut()
            .set_corrupt_tail(r1, c, 1.0, 10);
        let start = net.air().len();
        channel_send(&mut net, s, TEXT);
        net.run(30_000);
        let air = net.air();
        assert_eq!(sent_from(&air, start, c), 0, "c forwards and sends nothing");
        let msgs = messages(&mut net, c);
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        assert_eq!(
            msgs[0].0, 0,
            "only the intact message, on the public channel"
        );
        assert!(msgs[0].1.ends_with(TEXT));
        let st = cli(&mut net, c, "get dmg");
        assert!(st.contains(" read=1 shown=0 "), "{st}");
        assert!(st.contains(" hidden=1 "), "{st}");
    });
}

/// With recovery off the damaged copies are receive errors and nothing else: no message,
/// no capture, and still nothing forwarded by the companion.
#[test]
fn with_recovery_off_damaged_copies_are_only_errors() {
    big_stack(|| {
        let World {
            mut net,
            s,
            r1,
            r2,
            c,
        } = world(53, false);
        for r in [r1, r2] {
            net.sim
                .medium()
                .borrow_mut()
                .set_corrupt_tail(r, c, 1.0, 10);
        }
        let start = net.air().len();
        channel_send(&mut net, s, TEXT);
        net.run(30_000);
        let air = net.air();
        assert_eq!(sent_from(&air, start, c), 0);
        assert!(messages(&mut net, c).is_empty());
        assert_eq!(net.sim.medium().borrow().damaged_stats(c), (0, 0));
        assert_eq!(cli(&mut net, c, "get dmg"), "> off");
    });
}

/// The node name `n` puts in front of its channel text.
fn sender_name(net: &mut Net, n: NodeId) -> String {
    let r = cli(net, n, "get name");
    r.strip_prefix("> ").unwrap_or(&r).to_string()
}

/// Light damage (one bit, in the last block) on both repeated copies: the bit-flip search
/// repairs the block, the MAC then matches, and the whole text is shown as `dmg+`.
#[test]
fn a_one_bit_error_is_repaired() {
    big_stack(|| {
        let World {
            mut net,
            s,
            r1,
            r2,
            c,
        } = world(54, true);
        for r in [r1, r2] {
            net.sim
                .medium()
                .borrow_mut()
                .set_corrupt_bits(r, c, 1.0, 10, 1);
        }
        let start = net.air().len();
        channel_send(&mut net, s, TEXT);
        net.run(30_000);
        let air = net.air();
        assert_eq!(sent_from(&air, start, c), 0, "c forwards and sends nothing");
        let name = sender_name(&mut net, s);
        let msgs = messages(&mut net, c);
        assert_eq!(msgs, vec![(1, format!("dmg+ #Public: {name}: {TEXT}"))]);
        let st = cli(&mut net, c, "get dmg");
        assert!(st.contains(" shown=1 fixed=1 "), "{st}");
        assert!(st.contains(" unfinished=0"), "{st}");
    });
}

/// Heavy damage placed anywhere in the frame (header, path, MAC or any block), over several
/// seeds: whatever is shown is in the Damaged channel, labelled, and made only of pieces of
/// the real text; nothing reaches the public channel and the companion sends nothing.
#[test]
fn damage_anywhere_never_shows_wrong_text() {
    big_stack(|| {
        let mut shown = 0;
        for seed in 60..66 {
            let World {
                mut net,
                s,
                r1,
                r2,
                c,
            } = world(seed, true);
            let plain = format!("{}: {TEXT}", sender_name(&mut net, s));
            for r in [r1, r2] {
                net.sim.medium().borrow_mut().set_corrupt(r, c, 1.0);
            }
            let start = net.air().len();
            channel_send(&mut net, s, TEXT);
            net.run(30_000);
            let air = net.air();
            assert_eq!(sent_from(&air, start, c), 0, "seed {seed}: c sends nothing");
            for (idx, text) in messages(&mut net, c) {
                assert_eq!(idx, 1, "seed {seed}: only the Damaged channel: {text}");
                let body = text
                    .strip_prefix("dmg+ #Public: ")
                    .or_else(|| text.strip_prefix("dmg #Public: "))
                    .unwrap_or_else(|| panic!("seed {seed}: labelled: {text}"));
                if text.starts_with("dmg+") {
                    assert_eq!(body, plain, "seed {seed}: verified means whole");
                }
                for piece in body.split('\u{2592}').filter(|p| !p.is_empty()) {
                    assert!(plain.contains(piece), "seed {seed}: {piece:?} from {text}");
                }
                shown += 1;
            }
        }
        assert!(shown > 0, "some damaged copies were recovered");
    });
}
