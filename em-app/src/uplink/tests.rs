//! Shared-state tests: configuration and generations, the fan-out queue, tokens and news.

use super::*;
use crate::signals::CLOCK_LOCK;
use core::pin::pin;
use core::task::{Context, Waker};
use embassy_sync::pubsub::WaitResult;
use embassy_time::MockDriver;
use embermesh::uplink::{Auth, ObserverCreds, Transport};
use std::sync::MutexGuard;

/// A single-broker configuration: the shared settings and slot 0, as the observer's main
/// broker (ZephCore's credential file, password login, TLS byte 1).
pub(crate) struct Single {
    pub(crate) common: UplinkCommon,
    pub(crate) b0: BrokerCfg,
}

pub(crate) fn config(host: &str, user: &str, password: &str) -> Single {
    let mut creds = ObserverCreds::defaults();
    creds.mqtt_host[..host.len()].copy_from_slice(host.as_bytes());
    creds.mqtt_user[..user.len()].copy_from_slice(user.as_bytes());
    creds.mqtt_password[..password.len()].copy_from_slice(password.as_bytes());
    let mut common = UplinkCommon::BLANK;
    common.wifi_ssid[..3].copy_from_slice(b"lab");
    let _ = common.packets_topic.push_str("meshcore/XXX/AB/packets");
    let _ = common.status_topic.push_str("meshcore/XXX/AB/status");
    let _ = common.client_id.push_str("Observer-AB");
    let mut ext = BrokerCfg::BLANK;
    ext.enabled = true;
    ext.auth = Auth::Password;
    Single {
        common,
        b0: embermesh::uplink::broker0_from_creds(&creds, &ext),
    }
}

/// Hands `c` to `u` as slot 0 (the other slots are left alone).
pub(crate) fn configure_single(u: &UplinkShared, c: &Single, reconnect: Reconnect) {
    u.configure(&c.common, core::slice::from_ref(&c.b0), reconnect);
}

/// Shared settings as a multi-broker role would give them.
pub(crate) fn common() -> UplinkCommon {
    let mut c = UplinkCommon::BLANK;
    c.wifi_ssid[..3].copy_from_slice(b"lab");
    c.wifi_psk[..6].copy_from_slice(b"wifipw");
    let _ = c.packets_topic.push_str("meshcore/XXX/AB/packets");
    let _ = c.status_topic.push_str("meshcore/XXX/AB/status");
    let _ = c.client_id.push_str("Repeater-AB");
    let _ = c.key_user.push_str("v1_AB");
    c
}

/// An enabled broker on `host:1883`, plain TCP, password login.
pub(crate) fn broker(host: &str) -> BrokerCfg {
    let mut b = BrokerCfg::BLANK;
    b.enabled = true;
    b.port = 1883;
    b.auth = Auth::Password;
    b.host[..host.len()].copy_from_slice(host.as_bytes());
    b
}

fn lock() -> MutexGuard<'static, ()> {
    CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn gens(u: &UplinkShared) -> [u32; MAX_BROKERS] {
    core::array::from_fn(|i| u.slot_gen(i))
}

#[test]
fn single_config_generations() {
    let u = UplinkShared::new();
    let mut common = UplinkCommon::BLANK;
    let mut b = BrokerCfg::BLANK;
    assert_eq!(u.snapshot(0, &mut common, &mut b), 0);
    assert_eq!((u.cfg_gen(), u.wifi_gen()), (0, 0));
    // The first configuration counts even without a reconnect.
    configure_single(&u, &config("h1", "", ""), Reconnect::None);
    assert_eq!(u.snapshot(0, &mut common, &mut b), 1);
    assert_eq!(b.host_str(), "h1");
    // None: stored, no new generation.
    configure_single(&u, &config("h2", "", ""), Reconnect::None);
    assert_eq!(u.snapshot(0, &mut common, &mut b), 1);
    assert_eq!(b.host_str(), "h2");
    // Mqtt reconnects slot 0 only when something changed.
    configure_single(&u, &config("h2", "", ""), Reconnect::Mqtt);
    assert_eq!((u.slot_gen(0), u.cfg_gen(), u.wifi_gen()), (1, 1, 0));
    configure_single(&u, &config("h3", "", ""), Reconnect::Mqtt);
    assert_eq!((u.slot_gen(0), u.cfg_gen(), u.wifi_gen()), (2, 2, 0));
    configure_single(&u, &config("h3", "", ""), Reconnect::Wifi);
    assert_eq!((u.slot_gen(0), u.cfg_gen(), u.wifi_gen()), (3, 3, 1));
    // The other slots stay unconfigured.
    assert_eq!(gens(&u)[1..], [0; MAX_BROKERS - 1]);
    assert_eq!(common.status_topic.as_str(), "meshcore/XXX/AB/status");
}

#[test]
fn slot_zero_of_the_single_config() {
    let u = UplinkShared::new();
    let mut common = UplinkCommon::BLANK;
    let mut b = BrokerCfg::BLANK;
    configure_single(&u, &config("h1", "usr", "pw"), Reconnect::None);
    assert_eq!(u.snapshot(0, &mut common, &mut b), 1);
    assert_eq!(b.host_str(), "h1");
    assert!(b.enabled);
    assert_eq!((b.transport, b.auth), (Transport::Tls, Auth::Password));
    assert_eq!(ObserverCreds::field_str(&b.user), "usr");
    // A session's copy holds no WiFi settings; the WiFi task's does.
    assert!(
        common
            .wifi_ssid
            .iter()
            .chain(&common.wifi_psk)
            .all(|&x| x == 0)
    );
    assert_eq!(common.client_id.as_str(), "Observer-AB");
    assert!(common.key_user.is_empty());
    // Out of range: 0 and untouched.
    assert_eq!(u.snapshot(MAX_BROKERS, &mut common, &mut b), 0);
    assert_eq!(b.host_str(), "h1");
    let mut c2 = UplinkCommon::BLANK;
    assert_eq!(u.snapshot_common(&mut c2), 1);
    assert_eq!(ObserverCreds::field_str(&c2.wifi_ssid), "lab");
}

#[test]
fn generation_skips_zero_on_wrap() {
    assert_eq!(bump(u32::MAX), 1);
    assert_eq!(bump(0), 1);
    assert_eq!(bump(7), 8);
}

#[test]
fn multi_config_reconnects_only_what_changed() {
    let u = UplinkShared::new();
    let c = common();
    let mut t = [broker("a"), broker("b"), broker("c")];
    // First configuration: the given slots get generation 1, the rest stay 0.
    u.configure(&c, &t, Reconnect::None);
    assert_eq!(gens(&u), [1, 1, 1, 0, 0, 0]);
    assert_eq!(u.cfg_gen(), 1);
    // Mqtt with nothing changed: nobody reconnects.
    u.configure(&c, &t, Reconnect::Mqtt);
    assert_eq!(gens(&u), [1, 1, 1, 0, 0, 0]);
    assert_eq!(u.cfg_gen(), 1);
    // One broker changed: only it.
    t[1].port = 8883;
    u.configure(&c, &t, Reconnect::Mqtt);
    assert_eq!(gens(&u), [1, 2, 1, 0, 0, 0]);
    assert_eq!(u.cfg_gen(), 2);
    // A change stored without a reconnect is picked up later, and does not count again.
    t[2].port = 1;
    u.configure(&c, &t, Reconnect::None);
    assert_eq!(gens(&u), [1, 2, 1, 0, 0, 0]);
    u.configure(&c, &t, Reconnect::Mqtt);
    assert_eq!(gens(&u), [1, 2, 1, 0, 0, 0]);
    // Shared settings changed: every configured slot, also one not given this time.
    let mut c2 = common();
    c2.client_id.clear();
    let _ = c2.client_id.push_str("other");
    u.configure(&c2, &t[..2], Reconnect::Mqtt);
    assert_eq!(gens(&u), [2, 3, 2, 0, 0, 0]);
    // A new CA reconnects every configured slot at the next reconnect, once.
    u.set_ca(b"PEM");
    u.configure(&c2, &t, Reconnect::None);
    assert_eq!(gens(&u), [2, 3, 2, 0, 0, 0]);
    u.configure(&c2, &t, Reconnect::Mqtt);
    assert_eq!(gens(&u), [3, 4, 3, 0, 0, 0]);
    u.set_ca(b"PEM");
    u.configure(&c2, &t, Reconnect::Mqtt);
    assert_eq!(gens(&u), [3, 4, 3, 0, 0, 0]);
    // Wifi: every configured slot and the WiFi generation.
    let w = u.wifi_gen();
    u.configure(&c2, &[], Reconnect::Wifi);
    assert_eq!(gens(&u), [4, 5, 4, 0, 0, 0]);
    assert_eq!(u.wifi_gen(), w + 1);
    // A slot given for the first time starts at 1 whatever the reconnect.
    let all: [BrokerCfg; MAX_BROKERS] = core::array::from_fn(|i| broker(&std::format!("h{i}")));
    u.configure(&c2, &all, Reconnect::None);
    assert_eq!(gens(&u), [4, 5, 4, 1, 1, 1]);
    // More than MAX_BROKERS given: the extra is ignored.
    let mut more = std::vec::Vec::from(all.clone());
    more.push(broker("extra"));
    u.configure(&c2, &more, Reconnect::Mqtt);
    let mut b = BrokerCfg::BLANK;
    let mut cc = UplinkCommon::BLANK;
    u.snapshot(MAX_BROKERS - 1, &mut cc, &mut b);
    assert_eq!(b.host_str(), std::format!("h{}", MAX_BROKERS - 1));
}

#[test]
fn changed_and_slot_changed_wake_their_waiters() {
    let u = UplinkShared::new();
    let t = [broker("a"), broker("b")];
    u.configure(&common(), &t, Reconnect::None);
    let mut cx = Context::from_waker(Waker::noop());
    let mut any = pin!(u.changed());
    let mut s0 = pin!(u.slot_changed(0, 1));
    let mut s1 = pin!(u.slot_changed(1, 1));
    let mut far = pin!(u.slot_changed(MAX_BROKERS, 0));
    assert!(any.as_mut().poll(&mut cx).is_pending());
    assert!(s0.as_mut().poll(&mut cx).is_pending());
    assert!(s1.as_mut().poll(&mut cx).is_pending());
    assert!(far.as_mut().poll(&mut cx).is_pending());
    u.configure(&common(), &t, Reconnect::None);
    assert!(any.as_mut().poll(&mut cx).is_pending());
    let mut t2 = t.clone();
    t2[1].port = 2;
    u.configure(&common(), &t2, Reconnect::Mqtt);
    assert!(any.as_mut().poll(&mut cx).is_ready());
    assert!(s0.as_mut().poll(&mut cx).is_pending());
    assert!(s1.as_mut().poll(&mut cx).is_ready());
    assert!(far.as_mut().poll(&mut cx).is_pending());
    // A generation that already differs completes at once.
    let mut stale = pin!(u.slot_changed(1, 1));
    assert!(stale.as_mut().poll(&mut cx).is_ready());
}

#[test]
fn fan_out_stores_once_and_every_slot_reads_it() {
    let u = UplinkShared::new();
    let mut a = u.subscriber(0);
    let mut b = u.subscriber(1);
    assert!(u.publish(0b01, TopicKind::Status, b"s"));
    assert!(u.publish(TARGETS_ALL, TopicKind::Packets, b"p"));
    assert_eq!(u.queued(), 2);
    let ma = a.try_next_message_pure().expect("slot 0 message");
    assert_eq!((ma.bytes(), ma.targets), (&b"s"[..], 0b01));
    assert!(ma.is_for(0) && !ma.is_for(1) && !ma.is_for(MAX_BROKERS));
    // Still held for slot 1.
    assert_eq!(u.queued(), 2);
    let mb = b.try_next_message_pure().expect("slot 1 message");
    assert_eq!(mb.bytes(), b"s");
    assert_eq!(u.queued(), 1);
    assert_eq!(a.try_next_message_pure().expect("p").bytes(), b"p");
    assert_eq!(b.try_next_message_pure().expect("p").bytes(), b"p");
    assert_eq!(u.queued(), 0);
    assert!(a.try_next_message_pure().is_none());
}

#[test]
fn a_slow_slot_loses_its_oldest_and_a_fast_one_nothing() {
    let u = UplinkShared::new();
    let mut fast = u.subscriber(0);
    let mut slow = u.subscriber(1);
    for i in 0..PUB_QUEUE_LEN + 3 {
        assert!(u.publish(TARGETS_ALL, TopicKind::Packets, &[i as u8]));
        let m = fast.try_next_message_pure().expect("fast");
        assert_eq!(m.bytes(), &[i as u8]);
    }
    match slow.try_next_message() {
        Some(WaitResult::Lagged(n)) => assert_eq!(n, 3),
        _ => panic!("slow reader did not lag"),
    }
    // Then the newest eight, in order.
    for i in 3..PUB_QUEUE_LEN + 3 {
        let m = slow.try_next_message_pure().expect("slow");
        assert_eq!(m.bytes(), &[i as u8]);
    }
    // The counter saturates and ignores slots out of range.
    u.count_overruns(1, 3);
    u.count_overruns(1, u64::MAX);
    u.count_overruns(MAX_BROKERS, 1);
    assert_eq!((u.overruns(0), u.overruns(1)), (0, u32::MAX));
    assert_eq!(u.overruns(MAX_BROKERS), 0);
}

#[test]
fn publish_limits_and_no_reader() {
    let u = UplinkShared::new();
    // With no reader the message goes nowhere, but it is not an error.
    assert!(u.publish(TARGETS_ALL, TopicKind::Packets, b"x"));
    assert_eq!(u.queued(), 0);
    let mut r = u.subscriber(0);
    assert!(u.publish(TARGETS_ALL, TopicKind::Status, &[1; PUB_PAYLOAD_MAX]));
    assert!(!u.publish(TARGETS_ALL, TopicKind::Status, &[1; PUB_PAYLOAD_MAX + 1]));
    assert!(u.publish(TARGETS_ALL, TopicKind::Status, &[]));
    assert_eq!(
        r.try_next_message_pure().expect("max").bytes().len(),
        PUB_PAYLOAD_MAX
    );
    assert_eq!(r.try_next_message_pure().expect("empty").bytes(), b"");
    // A corrupt length never reads past the buffer.
    let bad = PubMsg {
        len: u16::MAX,
        ..PubMsg::EMPTY
    };
    assert_eq!(bad.bytes().len(), PUB_PAYLOAD_MAX);
    // A reader dropped and taken again (a slot disabled and enabled) works.
    drop(r);
    let all: std::vec::Vec<Sub<'_>> = (0..MAX_BROKERS).map(|i| u.subscriber(i)).collect();
    assert_eq!(all.len(), MAX_BROKERS);
}

#[test]
fn ca_store_and_limit() {
    let u = UplinkShared::new();
    let mut seen = std::vec::Vec::new();
    u.ca(&mut |c| seen = c.to_vec());
    assert!(seen.is_empty());
    u.set_ca(b"PEM");
    u.ca(&mut |c| seen = c.to_vec());
    assert_eq!(seen, b"PEM");
    u.set_ca(&[b'x'; CA_MAX]);
    u.ca(&mut |c| seen = c.to_vec());
    assert_eq!(seen.len(), CA_MAX);
    u.set_ca(&[b'x'; CA_MAX + 1]);
    u.ca(&mut |c| seen = c.to_vec());
    assert!(seen.is_empty());
    u.set_ca(b"");
    u.ca(&mut |c| seen = c.to_vec());
    assert!(seen.is_empty());
}

#[test]
fn handshake_semaphore_lets_one_in_and_copies_the_ca() {
    let u = UplinkShared::new();
    u.set_ca(b"PEM");
    let mut cx = Context::from_waker(Waker::noop());
    let mut first = pin!(u.handshake(true));
    let Poll::Ready(g) = first.as_mut().poll(&mut cx) else {
        panic!("free semaphore not taken");
    };
    assert_eq!(g.as_slice(), b"PEM");
    let mut second = pin!(u.handshake(false));
    assert!(second.as_mut().poll(&mut cx).is_pending());
    drop(g);
    match second.as_mut().poll(&mut cx) {
        Poll::Ready(g) => assert!(g.is_empty()),
        Poll::Pending => panic!("semaphore not released"),
    }
}

#[test]
fn link_news_and_wakeups() {
    // MESH is global; the tests that look at it hold the clock lock.
    let _g = lock();
    let u = UplinkShared::new();
    assert_eq!(u.link(), LinkState::default());
    assert_eq!(u.take_news(), UplinkNews::default());
    u.set_wifi_ready(true);
    assert!(u.link().wifi_ready && !u.link().mqtt_connected);
    MESH.take();
    u.set_slot(3, SlotState::Up);
    assert!(MESH.take().contains(UPLINK_EVENT));
    assert!(u.link().mqtt_connected);
    u.set_slot(1, SlotState::Up);
    u.set_slot(3, SlotState::Backoff(5));
    assert!(u.link().mqtt_connected);
    u.set_slot(1, SlotState::Waiting);
    assert!(!u.link().mqtt_connected);
    let s1 = SntpSample {
        unix_secs: 1,
        at_ms: 2,
    };
    let s2 = SntpSample {
        unix_secs: 3,
        at_ms: 4,
    };
    u.post_sntp(s1);
    u.post_sntp(s2);
    assert!(MESH.take().contains(UPLINK_EVENT));
    assert_eq!(
        u.take_news(),
        UplinkNews {
            connected: 0b1010,
            token_wanted: 0,
            sntp: Some(s2)
        }
    );
    assert_eq!(u.take_news(), UplinkNews::default());
    u.set_wifi_ready(false);
    assert!(!u.link().wifi_ready);
    // The role asks for another reading until it says otherwise.
    assert!(!u.time_wanted());
    u.set_time_wanted(true);
    assert!(u.time_wanted() && u.time_wanted());
    u.set_time_wanted(false);
    assert!(!u.time_wanted());
}

#[test]
fn slots_record_state_and_up_raises_news() {
    let _g = lock();
    let u = UplinkShared::new();
    assert_eq!(u.slot_state(2), SlotState::Disabled);
    MESH.take();
    u.set_slot(2, SlotState::Backoff(30));
    assert_eq!(u.slot_state(2), SlotState::Backoff(30));
    assert!(!MESH.take().contains(UPLINK_EVENT));
    u.set_slot(2, SlotState::Up);
    assert!(MESH.take().contains(UPLINK_EVENT));
    assert_eq!(u.slot_state(2), SlotState::Up);
    // Out of range is ignored.
    u.set_slot(MAX_BROKERS, SlotState::Up);
    assert_eq!(u.slot_state(MAX_BROKERS), SlotState::Disabled);
    assert_eq!(u.take_news().connected, 0b100);
}

/// Polls a token request once, answers it with `answer`, and returns what it gave.
fn token_round(
    u: &UplinkShared,
    slot: usize,
    answer: impl FnOnce(&UplinkShared),
) -> (Option<usize>, [u8; TOKEN_MAX]) {
    let mut out = [0u8; TOKEN_MAX];
    let r = {
        let mut cx = Context::from_waker(Waker::noop());
        let mut f = pin!(u.token(slot, &mut out));
        assert!(f.as_mut().poll(&mut cx).is_pending());
        answer(u);
        match f.as_mut().poll(&mut cx) {
            Poll::Ready(r) => r,
            Poll::Pending => panic!("no answer"),
        }
    };
    (r, out)
}

#[test]
fn token_given_is_copied_and_the_shared_copy_wiped() {
    let _g = lock();
    let u = UplinkShared::new();
    MESH.take();
    let (r, out) = token_round(&u, 2, |u| {
        assert!(MESH.take().contains(UPLINK_EVENT));
        assert_eq!(u.take_news().token_wanted, 0b100);
        // Another slot's answer is ignored.
        u.post_token(1, Some(b"nope"));
        u.post_token(2, Some(b"eyJ.tok.sig"));
        // A second answer changes nothing.
        u.post_token(2, None);
    });
    assert_eq!(r, Some(11));
    assert_eq!(&out[..11], b"eyJ.tok.sig");
    u.with(|s| {
        assert!(s.token.buf.iter().all(|&b| b == 0));
        assert_eq!(s.token.state, TokenState::Idle);
    });
    assert_eq!(u.take_news().token_wanted, 0);
}

#[test]
fn token_refusals() {
    let _g = lock();
    let u = UplinkShared::new();
    // Refused outright, empty and oversize: all None; the wanted bit is cleared.
    let (r, _) = token_round(&u, 0, |u| u.post_token(0, None));
    assert_eq!(r, None);
    let (r, _) = token_round(&u, 0, |u| u.post_token(0, Some(b"")));
    assert_eq!(r, None);
    let (r, _) = token_round(&u, 5, |u| u.post_token(5, Some(&[b'x'; TOKEN_MAX + 1])));
    assert_eq!(r, None);
    assert_eq!(u.take_news().token_wanted, 0);
    // The largest token fits.
    let (r, out) = token_round(&u, 5, |u| u.post_token(5, Some(&[b'y'; TOKEN_MAX])));
    assert_eq!(r, Some(TOKEN_MAX));
    assert!(out.iter().all(|&b| b == b'y'));
    // No request: an answer is ignored, and a slot out of range is refused at once.
    u.post_token(0, Some(b"stray"));
    u.post_token(MAX_BROKERS, Some(b"stray"));
    let mut out = [0u8; TOKEN_MAX];
    let mut cx = Context::from_waker(Waker::noop());
    let mut f = pin!(u.token(MAX_BROKERS, &mut out));
    assert!(matches!(f.as_mut().poll(&mut cx), Poll::Ready(None)));
}

#[test]
fn token_times_out_after_5_s_and_cleans_up() {
    let _g = lock();
    let u = UplinkShared::new();
    let mut out = [0u8; TOKEN_MAX];
    let mut cx = Context::from_waker(Waker::noop());
    {
        let mut f = pin!(u.token(3, &mut out));
        assert!(f.as_mut().poll(&mut cx).is_pending());
        MockDriver::get().advance(Duration::from_millis(4_990));
        assert!(f.as_mut().poll(&mut cx).is_pending());
        MockDriver::get().advance(Duration::from_millis(20));
        assert!(matches!(f.as_mut().poll(&mut cx), Poll::Ready(None)));
    }
    // A late answer is ignored; the request and its news bit are gone.
    u.post_token(3, Some(b"late"));
    assert_eq!(u.take_news().token_wanted, 0);
    // A request dropped unanswered cleans up too, and the next one can run.
    {
        let mut f = pin!(u.token(4, &mut out));
        assert!(f.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(u.take_news().token_wanted, 0);
    let (r, _) = token_round(&u, 4, |u| u.post_token(4, Some(b"t")));
    assert_eq!(r, Some(1));
}

#[test]
fn token_requests_take_turns() {
    let _g = lock();
    let u = UplinkShared::new();
    let (mut o1, mut o2) = ([0u8; TOKEN_MAX], [0u8; TOKEN_MAX]);
    let mut cx = Context::from_waker(Waker::noop());
    let mut a = pin!(u.token(0, &mut o1));
    let mut b = pin!(u.token(1, &mut o2));
    assert!(a.as_mut().poll(&mut cx).is_pending());
    assert!(b.as_mut().poll(&mut cx).is_pending());
    // Only slot 0 is asking yet.
    assert_eq!(u.take_news().token_wanted, 0b01);
    u.post_token(1, Some(b"early"));
    u.post_token(0, Some(b"a"));
    assert!(matches!(a.as_mut().poll(&mut cx), Poll::Ready(Some(1))));
    assert!(b.as_mut().poll(&mut cx).is_pending());
    assert_eq!(u.take_news().token_wanted, 0b10);
    u.post_token(1, Some(b"bb"));
    assert!(matches!(b.as_mut().poll(&mut cx), Poll::Ready(Some(2))));
}

#[test]
fn static_uplink_serves_the_port() {
    let _g = lock();
    let mut p = StaticUplink;
    UplinkPort::set_ca(&mut p, b"ca");
    let mut seen = std::vec::Vec::new();
    UPLINK.ca(&mut |c| seen = c.to_vec());
    assert_eq!(seen, b"ca");
    let g = UPLINK.slot_gen(0);
    UplinkPort::configure(&mut p, &common(), &[broker("h")], Reconnect::Mqtt);
    assert_ne!(UPLINK.slot_gen(0), g);
    let mut r = UPLINK.subscriber(0);
    assert!(UplinkPort::publish(
        &mut p,
        TARGETS_ALL,
        TopicKind::Status,
        b"s"
    ));
    assert_eq!(
        r.try_next_message_pure().expect("queued").targets,
        TARGETS_ALL
    );
    assert!(UplinkPort::publish(&mut p, 0b10, TopicKind::Status, b"t"));
    assert_eq!(r.try_next_message_pure().expect("queued").targets, 0b10);
    drop(r);
    let _ = UplinkPort::take_news(&mut p);
    UPLINK.count_overruns(1, 3);
    assert_eq!(UplinkPort::overruns(&p, 1), UPLINK.overruns(1));
    assert_eq!(UplinkPort::overruns(&p, MAX_BROKERS), 0);
    assert_eq!(UplinkPort::link(&p), UPLINK.link());
    UplinkPort::configure(&mut p, &common(), &[broker("x")], Reconnect::Mqtt);
    assert_eq!(p.slot_state(MAX_BROKERS), SlotState::Disabled);
    UplinkPort::set_ca(&mut p, b"");
    p.post_token(0, None);
    let dbg = std::format!("{UPLINK:?}");
    assert!(dbg.contains("cfg_gen") && !dbg.contains("lab") && !dbg.contains("wifipw"));
}

#[test]
fn wire_follows_the_tls_mode_and_transport() {
    use embermesh::uplink::TlsMode;
    assert_eq!(Wire::from(TlsMode::Plain), Wire::Tcp);
    assert_eq!(Wire::from(TlsMode::NoVerify), Wire::Tls { verify: false });
    assert_eq!(Wire::from(TlsMode::VerifyCa), Wire::Tls { verify: true });
    let mut b = broker("h");
    for (t, v, want) in [
        (Transport::Tcp, true, Wire::Tcp),
        (Transport::Ws, true, Wire::Tcp),
        (Transport::Tls, false, Wire::Tls { verify: false }),
        (Transport::Wss, true, Wire::Tls { verify: true }),
    ] {
        b.transport = t;
        b.verify_ca = v;
        assert_eq!(Wire::for_broker(&b), want, "{t:?}");
    }
}

#[test]
fn heap_measurements_keep_the_lowest_internal_free() {
    let u = UplinkShared::new();
    assert_eq!(u.heap(), None);
    u.note_heap(60_000, 8_000_000);
    u.note_heap(40_000, 7_000_000);
    u.note_heap(55_000, usize::MAX);
    assert_eq!(
        u.heap(),
        Some(HeapStats {
            internal_free: 55_000,
            internal_min: 40_000,
            psram_free: u32::MAX,
        })
    );
}

#[test]
fn heap_of_u32_max_still_reads_as_measured() {
    let u = UplinkShared::new();
    u.note_heap(usize::MAX, 0);
    let h = u.heap().expect("measured");
    assert_eq!(
        (h.internal_free, h.internal_min),
        (u32::MAX - 1, u32::MAX - 1)
    );
}
