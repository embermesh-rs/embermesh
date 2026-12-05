//! Flood resend (`flood.retry`) and the repeater spam filter (`flood.advert.gap`,
//! `flood.rate`) end to end, on the simulated medium.

pub mod qa_support;

use em_host::RoleKind;
use em_host::medium::{AirFrame, NodeId};
use em_host::sim::DEFAULT_EPOCH;
use meshcore::advert::{ADV_TYPE_CHAT, AdvertDataBuilder};
use meshcore::companion::{CMD_SEND_CHANNEL_TXT_MSG, ChannelMsg, RESP_CODE_OK};
use meshcore::consts::{
    MAX_ADVERT_DATA_SIZE, PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_GRP_TXT, ROUTE_TYPE_FLOOD,
};
use meshcore::identity::LocalIdentity;
use qa_support::{Net, big_stack, build, good, parse, sent_by};

/// Sends `text` on channel 0 (the public channel) from companion `c`.
fn channel_send(net: &mut Net, c: NodeId, text: &str) {
    let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
    f.extend_from_slice(&(DEFAULT_EPOCH + 5).to_le_bytes());
    f.extend_from_slice(text.as_bytes());
    let ok = net.request(c, &f).expect("reply");
    assert_eq!(ok[0], RESP_CODE_OK);
}

/// Copies of `text` that companion `c` received on a channel.
fn channel_copies(net: &mut Net, c: NodeId, text: &str) -> usize {
    net.sync_all(c, 10)
        .iter()
        .filter_map(|m| ChannelMsg::decode(m))
        .filter(|m| m.text.ends_with(text.as_bytes()))
        .count()
}

/// Runs a console command and returns the reply line (without the echo and the arrow).
fn cli(net: &mut Net, n: NodeId, line: &str) -> String {
    net.sim.console_output(n);
    net.sim.cli(n, line).expect("cli");
    net.run(5);
    let out = net.sim.console_output(n);
    let reply = out.split("-> ").nth(1).unwrap_or(&out);
    reply.trim_end().to_string()
}

/// A signed advert from `id` carrying timestamp `ts`.
fn advert_at(id: &LocalIdentity, ts: u32) -> Vec<u8> {
    let mut app = [0u8; MAX_ADVERT_DATA_SIZE];
    let n = AdvertDataBuilder::new(ADV_TYPE_CHAT)
        .name(b"spam")
        .encode_to(&mut app);
    let ts = ts.to_le_bytes();
    let mut msg = id.identity().pub_key.to_vec();
    msg.extend_from_slice(&ts);
    msg.extend_from_slice(&app[..n]);
    let sig = id.sign(&msg);
    let mut payload = id.identity().pub_key.to_vec();
    payload.extend_from_slice(&ts);
    payload.extend_from_slice(&sig);
    payload.extend_from_slice(&app[..n]);
    build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_ADVERT, &[], &payload)
}

/// A probe on `like`'s modem (probes boot on the host's default modem), linked to it.
fn probe(net: &mut Net, like: NodeId, seed: u64) -> NodeId {
    let p = net.add("p", RoleKind::Probe, seed);
    let (modem, _) = net.sim.medium().borrow().modem_of(like).expect("modem");
    net.sim.set_modem(p, modem).expect("set modem");
    net.link(p, like, good());
    p
}

/// GRP_TXT frames sent by `src` after air log index `from`.
fn grp_from(air: &[AirFrame], from: usize, src: NodeId) -> Vec<AirFrame> {
    sent_by(&air[from..], src, PAYLOAD_TYPE_GRP_TXT)
}

/// c1 — r — c2: the repeater's copy is the echo, so nothing is resent.
#[test]
fn echo_heard_means_no_resend() {
    big_stack(|| {
        let mut net = Net::new(13);
        let c1 = net.add("c1", RoleKind::Companion, 31);
        let r = net.add("r", RoleKind::Repeater, 32);
        let c2 = net.add("c2", RoleKind::Companion, 33);
        net.link(c1, r, good());
        net.link(r, c2, good());
        net.connect(c1);
        net.connect(c2);
        assert_eq!(cli(&mut net, c1, "get flood.retry"), "> 1");
        let start = net.air().len();
        channel_send(&mut net, c1, "echoed");
        net.run(30_000);
        let air = net.air();
        assert_eq!(grp_from(&air, start, c1).len(), 1, "no resend");
        assert_eq!(grp_from(&air, start, r).len(), 1);
        assert_eq!(channel_copies(&mut net, c2, "echoed"), 1);
        assert_eq!(
            cli(&mut net, c1, "get flood.retry.stats"),
            "> tracked=1 echoed=1 resent=0 rescued=0 skipped=0"
        );
    });
}

/// c1 — c2 with no repeater: nobody repeats, so c1 resends once; c2 shows the message once.
/// Also checks the resend timing: the tracker is armed right after the TX completes, so the
/// resend starts the configured wait (plus the 20 ms + airtime send jitter) after the original
/// ends.
#[test]
fn no_repeater_means_exactly_one_resend_delivered_once() {
    big_stack(|| {
        let mut net = Net::new(14);
        let c1 = net.add("c1", RoleKind::Companion, 41);
        let c2 = net.add("c2", RoleKind::Companion, 42);
        net.link(c1, c2, good());
        net.connect(c1);
        net.connect(c2);
        assert_eq!(cli(&mut net, c1, "set flood.retry.wait 2000"), "OK");
        let start = net.air().len();
        channel_send(&mut net, c1, "alone");
        net.run(30_000);
        let air = net.air();
        let sent = grp_from(&air, start, c1);
        assert_eq!(sent.len(), 2, "one original and one resend");
        assert_eq!(sent[0].bytes, sent[1].bytes, "the resend is identical");
        let airtime = sent[0].end_ms - sent[0].start_ms;
        let gap = sent[1].start_ms - sent[0].end_ms;
        assert!(
            (2_020..=2_020 + airtime + 50).contains(&gap),
            "resend {gap} ms after the original (airtime {airtime} ms)"
        );
        assert!(
            grp_from(&air, start, c2).is_empty(),
            "companions do not repeat"
        );
        assert_eq!(channel_copies(&mut net, c2, "alone"), 1);
        assert_eq!(
            cli(&mut net, c1, "get flood.retry.stats"),
            "> tracked=1 echoed=0 resent=1 rescued=0 skipped=0"
        );
    });
}

/// `flood.retry 3` with no one in range: three resends, then nothing more.
#[test]
fn retry_three_with_no_peers_resends_three_times() {
    big_stack(|| {
        let mut net = Net::new(15);
        let c = net.add("c", RoleKind::Companion, 51);
        net.connect(c);
        assert_eq!(cli(&mut net, c, "set flood.retry 3"), "OK");
        let start = net.air().len();
        channel_send(&mut net, c, "anyone?");
        net.run(120_000);
        let air = net.air();
        let sent = grp_from(&air, start, c);
        assert_eq!(sent.len(), 4, "the original and three resends");
        assert!(sent.windows(2).all(|w| w[0].bytes == w[1].bytes));
        assert_eq!(
            cli(&mut net, c, "get flood.retry.stats"),
            "> tracked=1 echoed=0 resent=3 rescued=0 skipped=0"
        );
    });
}

/// A node adverts every 30 s; a repeater with `flood.advert.gap 10` forwards one of them in
/// five minutes.
#[test]
fn advert_gap_forwards_one_advert_in_ten_minutes() {
    big_stack(|| {
        let mut net = Net::new(16);
        let r = net.add("r", RoleKind::Repeater, 62);
        let p = probe(&mut net, r, 61);
        net.run(30_000); // the repeater's own boot adverts
        assert_eq!(cli(&mut net, r, "set flood.advert.gap 10"), "OK");
        let ext = LocalIdentity::from_seed(&[63; 32]);
        let start = net.air().len();
        for i in 0..10 {
            net.sim
                .probe_send(p, &advert_at(&ext, DEFAULT_EPOCH + 60 + i * 30))
                .expect("probe");
            net.run(30_000);
        }
        let air = net.air();
        let fwd = sent_by(&air[start..], r, PAYLOAD_TYPE_ADVERT)
            .into_iter()
            .filter(|f| parse(&f.bytes).is_some_and(|q| q.payload[..32] == ext.identity().pub_key))
            .count();
        assert_eq!(fwd, 1);
        assert_eq!(
            cli(&mut net, r, "get flood.drop.stats"),
            "> hops=0 loop=0 advert=9 rate=0"
        );
    });
}

/// `flood.rate 3`: of six channel messages on one channel within a minute, three are forwarded.
#[test]
fn flood_rate_forwards_three_of_six() {
    big_stack(|| {
        let mut net = Net::new(17);
        let r = net.add("r", RoleKind::Repeater, 72);
        let p = probe(&mut net, r, 71);
        net.run(5_000);
        assert_eq!(cli(&mut net, r, "set flood.rate 3"), "OK");
        let start = net.air().len();
        for i in 0..6u8 {
            let body = [0x5A, i, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
            let f = build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_GRP_TXT, &[], &body);
            net.sim.probe_send(p, &f).expect("probe");
            net.run(5_000);
        }
        let air = net.air();
        assert_eq!(grp_from(&air, start, r).len(), 3);
        assert_eq!(
            cli(&mut net, r, "get flood.drop.stats"),
            "> hops=0 loop=0 advert=0 rate=3"
        );
        // `clear stats` resets the drop counters.
        cli(&mut net, r, "clear stats");
        assert_eq!(
            cli(&mut net, r, "get flood.drop.stats"),
            "> hops=0 loop=0 advert=0 rate=0"
        );
    });
}
