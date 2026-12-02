//! Several slots side by side, each over its own scripted broker, sharing one
//! [`UplinkShared`]: fan-out, targeting, per-slot loss, tokens, WebSocket and the handshake
//! semaphore.

use super::*;
use crate::uplink::tests::{broker, common};
use embermesh::uplink::{Auth, Transport, UplinkCommon};

type Task<'a> = Pin<Box<dyn Future<Output = Infallible> + 'a>>;

/// N scripted brokers, one per slot.
struct Multi {
    nets: Vec<Rc<RefCell<Net>>>,
    shared: &'static UplinkShared,
    _g: MutexGuard<'static, ()>,
}

impl Multi {
    fn new(common: &UplinkCommon, brokers: &[BrokerCfg]) -> Self {
        let g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let shared: &'static UplinkShared = Box::leak(Box::new(UplinkShared::new()));
        shared.configure(common, brokers, Reconnect::Wifi);
        let nets = (0..MAX_BROKERS)
            .map(|_| Rc::new(RefCell::new(Net::new())))
            .collect();
        Self {
            nets,
            shared,
            _g: g,
        }
    }

    /// The sessions of the first `bufs.len()` slots.
    fn start<'a>(&self, bufs: &'a mut [MqttBufs]) -> Vec<Task<'a>> {
        bufs.iter_mut()
            .enumerate()
            .map(|(slot, b)| {
                let conn = TestConn {
                    net: self.nets[slot].clone(),
                    shared: self.shared,
                };
                Box::pin(task(slot, conn, self.shared, b)) as Task<'a>
            })
            .collect()
    }

    fn net(&self, slot: usize) -> std::cell::RefMut<'_, Net> {
        self.nets[slot].borrow_mut()
    }

    fn events(&self, slot: usize) -> Vec<Ev> {
        self.nets[slot]
            .borrow()
            .events
            .iter()
            .map(|(_, e)| e.clone())
            .collect()
    }

    fn times(&self, slot: usize, pred: impl Fn(&Ev) -> bool) -> Vec<u64> {
        self.nets[slot]
            .borrow()
            .events
            .iter()
            .filter(|(_, e)| pred(e))
            .map(|(t, _)| *t)
            .collect()
    }

    /// The payloads published to the packets topic of `slot`'s broker.
    fn packets(&self, slot: usize) -> Vec<Vec<u8>> {
        self.events(slot)
            .into_iter()
            .filter_map(|e| match e {
                Ev::Publish { topic, payload, .. } if topic.ends_with("/packets") => Some(payload),
                _ => None,
            })
            .collect()
    }

    fn now(&self) -> u64 {
        self.nets[0].borrow().now()
    }
}

/// One slot's session over its own connector.
async fn task(
    slot: usize,
    mut conn: TestConn,
    shared: &UplinkShared,
    b: &mut MqttBufs,
) -> Infallible {
    run(slot, &mut conn, &mut TestRng(slot as u8), shared, b).await
}

/// Polls every task while moving the mock clock `ms` forward; `each` runs after every step.
fn step(tasks: &mut [Task<'_>], ms: u64, mut each: impl FnMut()) {
    let mut cx = Context::from_waker(Waker::noop());
    let mut poll = |tasks: &mut [Task<'_>]| {
        for t in tasks.iter_mut() {
            let _ = t.as_mut().poll(&mut cx);
        }
    };
    poll(tasks);
    each();
    for _ in 0..ms / STEP_MS {
        MockDriver::get().advance(Duration::from_millis(STEP_MS));
        poll(tasks);
        each();
    }
}

fn bufs(n: usize) -> Vec<MqttBufs> {
    (0..n).map(|_| MqttBufs::new()).collect()
}

fn connect_of(evs: &[Ev]) -> ConnectPkt {
    evs.iter()
        .find_map(|e| match e {
            Ev::Connect(c) => Some(c.clone()),
            _ => None,
        })
        .expect("a CONNECT")
}

#[test]
fn every_slot_gets_every_message_and_targets_are_honoured() {
    let mut t = [broker("a"), broker("b"), broker("c")];
    t[0].auth = Auth::None;
    let m = Multi::new(&common(), &t);
    let mut b = bufs(3);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 500, || {});
        assert_eq!(m.shared.take_news().connected, 0b111);
        for s in 0..3 {
            assert_eq!(m.shared.slot_state(s), SlotState::Up, "slot {s}");
        }
        assert!(m.shared.publish(TARGETS_ALL, TopicKind::Packets, b"all"));
        step(&mut tasks, 200, || {});
        // The connect-time status and advert go to the new slot only.
        assert!(m.shared.publish(0b010, TopicKind::Packets, b"only-b"));
        assert!(m.shared.publish(0b101, TopicKind::Packets, b"a-and-c"));
        step(&mut tasks, 200, || {});
    }
    assert_eq!(m.packets(0), [b"all".to_vec(), b"a-and-c".to_vec()]);
    assert_eq!(m.packets(1), [b"all".to_vec(), b"only-b".to_vec()]);
    assert_eq!(m.packets(2), [b"all".to_vec(), b"a-and-c".to_vec()]);
    // Each broker got its own dial, the shared client id and the slot's login.
    for (s, host) in ["a", "b", "c"].iter().enumerate() {
        let ev = m.events(s);
        assert!(
            matches!(&ev[0], Ev::Dial { host: h, port: 1883, wire: Wire::Tcp, .. } if h == host)
        );
        assert_eq!(connect_of(&ev).client_id, "Repeater-AB");
    }
    let c0 = connect_of(&m.events(0));
    assert_eq!((c0.user, c0.password, c0.flags), (None, None, 0x26));
    assert_eq!(m.shared.queued(), 0);
    assert_eq!((m.shared.overruns(0), m.shared.overruns(1)), (0, 0));
}

#[test]
fn a_slot_that_is_down_loses_only_its_oldest() {
    let m = Multi::new(&common(), &[broker("a"), broker("b")]);
    // Slot 1's broker is unreachable for the first try.
    m.net(1).dial_errors = [NetError::Connect].into();
    let mut b = bufs(2);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 200, || {});
        assert_eq!(m.shared.slot_state(0), SlotState::Up);
        assert_eq!(m.shared.slot_state(1), SlotState::Backoff(5));
        // Slot 0 keeps up; slot 1 falls behind by three.
        for i in 0..PUB_QUEUE_LEN as u8 + 3 {
            assert!(m.shared.publish(TARGETS_ALL, TopicKind::Packets, &[i]));
            step(&mut tasks, 200, || {});
        }
        step(&mut tasks, 6_000, || {});
        assert_eq!(m.shared.slot_state(1), SlotState::Up);
    }
    let all: Vec<Vec<u8>> = (0..PUB_QUEUE_LEN as u8 + 3).map(|i| std::vec![i]).collect();
    assert_eq!(m.packets(0), all);
    assert_eq!(m.packets(1), all[3..]);
    assert_eq!((m.shared.overruns(0), m.shared.overruns(1)), (0, 3));
}

#[test]
fn one_failing_slot_does_not_touch_the_others() {
    let m = Multi::new(&common(), &[broker("good"), broker("bad")]);
    m.net(1).connacks = std::iter::repeat_n(Some(5), 10).collect();
    let mut b = bufs(2);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 40_000, || {});
    }
    // Slot 1 backs off on its own: 5, 10, 20 s.
    let dials = m.times(1, is_dial);
    assert_eq!(dials.len(), 4, "{dials:?}");
    let g = gaps(&dials);
    assert!(
        near(g[0], 5_000) && near(g[1], 10_000) && near(g[2], 20_000),
        "{g:?}"
    );
    assert_eq!(m.shared.slot_state(1), SlotState::Refused(5));
    // Slot 0: one dial, still up, nothing dropped.
    assert_eq!(m.times(0, is_dial).len(), 1);
    assert!(!m.events(0).contains(&Ev::Disconnect), "{:?}", m.events(0));
    assert_eq!(m.shared.slot_state(0), SlotState::Up);
    assert!(m.shared.link().mqtt_connected);
}

#[test]
fn a_changed_broker_reconnects_alone() {
    let c = common();
    let mut t = [broker("a"), broker("b")];
    let m = Multi::new(&c, &t);
    let mut b = bufs(2);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 1_000, || {});
        // Mid-backoff a change also cuts the wait short; here both are up.
        t[1].host[..2].copy_from_slice(b"b2");
        m.shared.configure(&c, &t, Reconnect::Mqtt);
        let at = m.now();
        step(&mut tasks, 1_000, || {});
        let ev = m.events(1);
        let i = ev
            .iter()
            .position(|e| *e == Ev::Disconnect)
            .expect("goodbye");
        assert_eq!(ev[i - 1], status(br#"{"status":"offline"}"#, true));
        assert!(matches!(&ev[i + 2], Ev::Dial { host, .. } if host == "b2"));
        let dials = m.times(1, is_dial);
        assert!(near(dials[1], at), "{dials:?} from {at}");
    }
    assert_eq!(m.times(0, is_dial).len(), 1);
    assert!(!m.events(0).contains(&Ev::Disconnect));
}

#[test]
fn a_disabled_slot_stays_quiet_until_enabled() {
    let c = common();
    let mut t = [broker("a"), broker("b")];
    t[1].enabled = false;
    let m = Multi::new(&c, &t);
    let mut b = bufs(3);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 20_000, || {});
        assert!(m.events(1).is_empty());
        assert!(m.events(2).is_empty());
        assert_eq!(m.shared.slot_state(1), SlotState::Disabled);
        assert_eq!(m.shared.slot_state(2), SlotState::Disabled);
        // A disabled slot holds no reader, so nothing waits for it.
        assert!(m.shared.publish(TARGETS_ALL, TopicKind::Packets, b"x"));
        step(&mut tasks, 200, || {});
        assert_eq!(m.shared.queued(), 0);
        t[1].enabled = true;
        m.shared.configure(&c, &t, Reconnect::None);
        step(&mut tasks, 200, || {});
        assert_eq!(m.shared.slot_state(1), SlotState::Up);
        // Disabling ends the session.
        t[1].enabled = false;
        m.shared.configure(&c, &t, Reconnect::Mqtt);
        step(&mut tasks, 500, || {});
        assert_eq!(m.shared.slot_state(1), SlotState::Disabled);
    }
    assert_eq!(m.times(1, is_dial).len(), 1);
    assert!(m.events(1).contains(&Ev::Disconnect));
    assert_eq!(m.times(0, is_dial).len(), 1);
}

/// A token-login broker on slot 0 and a password one on slot 1.
fn token_pair() -> [BrokerCfg; 2] {
    let mut t = [broker("tok"), broker("pw")];
    t[0].auth = Auth::Token;
    t
}

#[test]
fn token_refusal_gives_no_clock_and_a_30_s_retry() {
    let m = Multi::new(&common(), &token_pair());
    let mut b = bufs(2);
    let mut asked = Vec::new();
    {
        let mut tasks = m.start(&mut b);
        // The role refuses every request (no trusted clock).
        step(&mut tasks, 40_000, || {
            let news = m.shared.take_news();
            if news.token_wanted & 1 != 0 {
                asked.push(m.now());
                m.shared.post_token(0, None);
            }
        });
        assert_eq!(m.shared.slot_state(0), SlotState::NoClock);
    }
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(near(asked[1], asked[0] + 30_000), "{asked:?}");
    // No handshake is spent without a token, and the other slot is unaffected.
    assert!(m.events(0).is_empty());
    assert_eq!(m.times(1, is_dial).len(), 1);
    assert_eq!(m.shared.slot_state(1), SlotState::Up);
}

#[test]
fn an_unanswered_token_request_gives_up_after_5_s() {
    let m = Multi::new(&common(), &token_pair());
    let mut b = bufs(1);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 4_900, || {});
        assert_eq!(m.shared.slot_state(0), SlotState::Waiting);
        step(&mut tasks, 200, || {});
        assert_eq!(m.shared.slot_state(0), SlotState::NoClock);
    }
    assert!(m.events(0).is_empty());
}

#[test]
fn token_login_uses_the_key_user_and_wipes_the_token() {
    const TOKEN: &[u8] = b"eyJhbGciOiJFZDI1NTE5In0.eyJhdWQiOiJ4In0.c1gnature";
    let m = Multi::new(&common(), &token_pair());
    let mut b = bufs(1);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 500, || {
            if m.shared.take_news().token_wanted & 1 != 0 {
                m.shared.post_token(0, Some(TOKEN));
            }
        });
        assert_eq!(m.shared.slot_state(0), SlotState::Up);
    }
    let c = connect_of(&m.events(0));
    assert_eq!(c.user.as_deref(), Some("v1_AB"));
    assert_eq!(c.password.as_deref(), Some(TOKEN));
    // Neither the session buffers nor the mailbox keep it.
    assert!(b[0].token.iter().all(|&x| x == 0));
    assert!(!b[0].tx.windows(TOKEN.len()).any(|w| w == TOKEN));
    m.shared
        .with(|s| assert!(s.token.buf.iter().all(|&x| x == 0)));
}

#[test]
fn token_login_without_a_key_user_backs_off() {
    let mut c = common();
    c.key_user.clear();
    let m = Multi::new(&c, &token_pair());
    let mut b = bufs(1);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 500, || {
            if m.shared.take_news().token_wanted & 1 != 0 {
                m.shared.post_token(0, Some(b"tok"));
            }
        });
    }
    assert!(!m.events(0).iter().any(|e| matches!(e, Ev::Connect(_))));
    assert_eq!(m.shared.slot_state(0), SlotState::Backoff(5));
    assert!(b[0].token.iter().all(|&x| x == 0));
}

#[test]
fn websocket_slots_upgrade_then_speak_mqtt_in_frames() {
    let mut t = [broker("ws"), broker("wss")];
    t[0].transport = Transport::Ws;
    t[1].transport = Transport::Wss;
    t[1].verify_ca = true;
    t[1].port = 443;
    t[1].ws_path[..5].copy_from_slice(b"/mesh");
    let m = Multi::new(&common(), &t);
    m.shared.set_ca(b"CA");
    m.net(0).ws_on = true;
    m.net(1).ws_on = true;
    let mut b = bufs(2);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 500, || {});
        assert_eq!(m.shared.slot_state(0), SlotState::Up);
        assert_eq!(m.shared.slot_state(1), SlotState::Up);
        assert!(m.shared.publish(TARGETS_ALL, TopicKind::Packets, b"framed"));
        // Long enough for a ping and its answer, both framed.
        step(&mut tasks, 50_000, || {});
    }
    let ev0 = m.events(0);
    assert_eq!(
        ev0[..2],
        [
            Ev::Dial {
                host: "ws".into(),
                port: 1883,
                wire: Wire::Tcp,
                ca: Vec::new()
            },
            Ev::Upgrade {
                path: "/mqtt".into()
            },
        ]
    );
    assert!(matches!(ev0[2], Ev::Connect(_)));
    let ev1 = m.events(1);
    assert_eq!(
        ev1[..2],
        [
            Ev::Dial {
                host: "wss".into(),
                port: 443,
                wire: Wire::Tls { verify: true },
                ca: b"CA".to_vec()
            },
            Ev::Upgrade {
                path: "/mesh".into()
            },
        ]
    );
    for s in 0..2 {
        assert_eq!(m.packets(s), [b"framed".to_vec()]);
        assert!(m.events(s).contains(&Ev::PingReq));
        assert_eq!(m.times(s, is_dial).len(), 1, "slot {s} reconnected");
    }
}

#[test]
fn a_broker_ping_on_an_idle_websocket_is_answered_at_once() {
    let mut t = [broker("ws")];
    t[0].transport = Transport::Ws;
    let m = Multi::new(&common(), &t);
    m.net(0).ws_on = true;
    let mut b = bufs(1);
    let sent;
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 1_000, || {});
        assert_eq!(m.shared.slot_state(0), SlotState::Up);
        // Nothing queued; the broker pings.
        sent = m.now();
        m.net(0).to_client.extend([0x89, 2, b'h', b'i']);
        step(&mut tasks, 500, || {});
    }
    let pongs = m.times(0, |e| *e == Ev::Pong(b"hi".to_vec()));
    assert_eq!(pongs.len(), 1, "{:?}", m.events(0));
    // Within the writer's 100 ms tick, not with the next ping 45 s later.
    assert!(pongs[0] <= sent + 150, "{pongs:?} sent {sent}");
    assert!(m.times(0, |e| *e == Ev::PingReq).is_empty());
}

#[test]
fn a_slot_changed_during_its_token_wait_does_not_dial_the_old_host() {
    const TOKEN: &[u8] = b"eyJ.eyJ.sig";
    let m = Multi::new(&common(), &token_pair());
    let mut b = bufs(1);
    {
        let mut tasks = m.start(&mut b);
        let mut moved = false;
        step(&mut tasks, 1_000, || {
            if m.shared.take_news().token_wanted & 1 != 0 {
                if !moved {
                    // The console moves the slot while the role signs for the old host.
                    let mut t = token_pair();
                    t[0].host = [0; 128];
                    t[0].host[..3].copy_from_slice(b"new");
                    m.shared.configure(&common(), &t, Reconnect::Mqtt);
                    moved = true;
                }
                m.shared.post_token(0, Some(TOKEN));
            }
        });
        assert_eq!(m.shared.slot_state(0), SlotState::Up);
    }
    let hosts: Vec<_> = m
        .events(0)
        .into_iter()
        .filter_map(|e| match e {
            Ev::Dial { host, .. } => Some(host),
            _ => None,
        })
        .collect();
    assert_eq!(hosts, ["new"]);
}

#[test]
fn a_slot_changed_while_it_waits_for_a_handshake_does_not_dial_the_old_host() {
    let mut t = [broker("first"), broker("old")];
    t[0].transport = Transport::Tls;
    t[1].transport = Transport::Tls;
    let m = Multi::new(&common(), &t);
    m.net(0).dial_delay_ms = 3_000;
    let mut b = bufs(2);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 1_000, || {});
        // Slot 1 waits behind slot 0's handshake; it is moved meanwhile.
        t[1].host = [0; 128];
        t[1].host[..3].copy_from_slice(b"new");
        m.shared.configure(&common(), &t, Reconnect::Mqtt);
        step(&mut tasks, 4_000, || {});
        assert_eq!(m.shared.slot_state(1), SlotState::Up);
    }
    let hosts: Vec<_> = m
        .events(1)
        .into_iter()
        .filter_map(|e| match e {
            Ev::Dial { host, .. } => Some(host),
            _ => None,
        })
        .collect();
    assert_eq!(hosts, ["new"]);
}

#[test]
fn a_slot_turned_off_while_the_network_is_down_stops_at_once() {
    let mut t = [broker("a")];
    let m = Multi::new(&common(), &t);
    m.net(0).ready = false;
    let mut b = bufs(1);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 1_000, || {});
        assert_eq!(m.shared.slot_state(0), SlotState::Waiting);
        t[0].enabled = false;
        m.shared.configure(&common(), &t, Reconnect::Mqtt);
        step(&mut tasks, 50, || {});
        assert_eq!(m.shared.slot_state(0), SlotState::Disabled);
    }
    assert!(m.events(0).is_empty());
}

#[test]
fn a_session_holds_no_copy_of_the_wifi_password() {
    let mut t = [broker("a")];
    t[0].user[..1].copy_from_slice(b"u");
    t[0].password[..6].copy_from_slice(b"pw-123");
    let m = Multi::new(&common(), &t);
    let mut b = bufs(1);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 500, || {});
        assert_eq!(m.shared.slot_state(0), SlotState::Up);
    }
    let c = &b[0].common;
    assert!(c.wifi_ssid.iter().chain(&c.wifi_psk).all(|&x| x == 0));
    assert_eq!(c.status_topic.as_str(), "meshcore/XXX/AB/status");
    // The broker password was sent, and the session's copy of it wiped after.
    assert!(b[0].cfg.password.iter().all(|&x| x == 0));
}

#[test]
fn presence_messages_carry_the_origin_id() {
    const KEY: &str = "0B513AD9B4924015CA0902ED079044D3AC5DBEC2306F06948C10DA8EB6E39F2D";
    let mut c = common();
    c.key_user.clear();
    let _ = c.key_user.push_str("v1_");
    let _ = c.key_user.push_str(KEY);
    let m = Multi::new(&c, &[broker("a")]);
    let mut b = bufs(1);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 500, || {});
        assert_eq!(m.shared.slot_state(0), SlotState::Up);
        // A clean end: the goodbye carries it too.
        let mut t = [broker("a")];
        t[0].enabled = false;
        m.shared.configure(&c, &t, Reconnect::Mqtt);
        step(&mut tasks, 500, || {});
    }
    let online = std::format!(r#"{{"status":"online","origin_id":"{KEY}"}}"#);
    let offline = std::format!(r#"{{"status":"offline","origin_id":"{KEY}"}}"#);
    let ev = m.events(0);
    let conn = connect_of(&ev);
    assert_eq!(conn.will_payload.as_deref(), Some(offline.as_bytes()));
    let status: Vec<Vec<u8>> = ev
        .iter()
        .filter_map(|e| match e {
            Ev::Publish { topic, payload, .. } if topic.ends_with("/status") => {
                Some(payload.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(status, [online.into_bytes(), offline.into_bytes()]);
}

#[test]
fn presence_without_a_key_user_is_zephcores() {
    let mut out = [0u8; PRESENCE_MAX];
    let mut c = common();
    // Not a 64-digit key: ZephCore's bare message.
    let n = presence(&mut out, true, &c);
    assert_eq!(&out[..n], ONLINE);
    c.key_user.clear();
    let n = presence(&mut out, false, &c);
    assert_eq!(&out[..n], OFFLINE);
    let _ = c.key_user.push_str("v1_");
    for _ in 0..64 {
        let _ = c.key_user.push('f');
    }
    let n = presence(&mut out, false, &c);
    assert_eq!(n, 99);
    assert!(out[..n].ends_with(b"ffff\"}"));
}

#[test]
fn a_refused_upgrade_backs_off() {
    let mut t = [broker("ws")];
    t[0].transport = Transport::Ws;
    let m = Multi::new(&common(), &t);
    m.net(0).ws_on = true;
    m.net(0).ws_refuse = true;
    let mut b = bufs(1);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 6_000, || {});
    }
    let ev = m.events(0);
    assert!(!ev.iter().any(|e| matches!(e, Ev::Connect(_))), "{ev:?}");
    let dials = m.times(0, is_dial);
    assert_eq!(dials.len(), 2, "{ev:?}");
    assert!(near(dials[1], 5_000), "{dials:?}");
    assert_eq!(m.times(0, |e| *e == Ev::Dropped).len(), 2);
}

#[test]
fn tls_handshakes_run_one_at_a_time() {
    let mut t = [broker("t1"), broker("t2"), broker("plain")];
    t[0].transport = Transport::Tls;
    t[1].transport = Transport::Wss;
    let m = Multi::new(&common(), &t);
    for s in 0..3 {
        m.net(s).dial_delay_ms = 3_000;
    }
    m.net(1).ws_on = true;
    let mut b = bufs(3);
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 8_000, || {});
    }
    let d0 = m.times(0, is_dial)[0];
    let d1 = m.times(1, is_dial)[0];
    let d2 = m.times(2, is_dial)[0];
    // The second TLS connect starts when the first ends; plain TCP does not wait.
    assert_eq!(d0, 0);
    assert!(near(d1, 3_000), "{d1}");
    assert_eq!(d2, 0);
    for s in 0..3 {
        assert_eq!(m.shared.slot_state(s), SlotState::Up, "slot {s}");
    }
}

#[test]
fn the_backoff_is_per_slot_and_caps_at_300_s() {
    let m = Multi::new(&common(), &[broker("a"), broker("b")]);
    m.net(0).dial_errors = std::iter::repeat_n(NetError::Dns, 20).collect();
    m.net(1).dial_errors = [NetError::Dns].into();
    let mut b = bufs(2);
    let mut states = Vec::new();
    {
        let mut tasks = m.start(&mut b);
        step(&mut tasks, 1_000_000, || {
            let s = m.shared.slot_state(0);
            if states.last() != Some(&s) {
                states.push(s);
            }
        });
    }
    let g = gaps(&m.times(0, is_dial));
    for (got, want) in g.iter().zip([5, 10, 20, 40, 80, 160, 300, 300]) {
        assert!(near(*got, want * 1000), "{g:?}");
    }
    assert!(states.contains(&SlotState::Backoff(300)), "{states:?}");
    // Slot 1 failed once and has been up since.
    assert_eq!(m.times(1, is_dial).len(), 2);
    assert_eq!(m.shared.slot_state(1), SlotState::Up);
}

#[test]
fn a_slot_out_of_range_parks() {
    let _g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let shared: &'static UplinkShared = Box::leak(Box::new(UplinkShared::new()));
    let bufs: &'static mut MqttBufs = Box::leak(Box::new(MqttBufs::new()));
    let net = Rc::new(RefCell::new(Net::new()));
    let mut conn = TestConn {
        net: net.clone(),
        shared,
    };
    let mut f = pin!(uplink_run(MAX_BROKERS, &mut conn, TestRng(0), shared, bufs));
    advance(f.as_mut(), 1_000);
    assert!(net.borrow().events.is_empty());
}
