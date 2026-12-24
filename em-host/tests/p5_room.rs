//! Room server scenarios R1 to R8 in the simulator: raw clients (probe nodes with their own
//! keys) and a real companion pair talk to a booted `RoomServerRole` over the simulated radio.
//! Every scenario asserts on-air frames and on the room's own tables, never on logged content.

mod p5_support;
mod qa_support;

use em_host::medium::NodeId;
use em_host::{NodeSpec, RoleKind, Sim, SimConfig};
use meshcore::acl::{PERM_ACL_ADMIN, PERM_ACL_GUEST, PERM_ACL_READ_WRITE};
use meshcore::consts::*;
use meshcore::transport_key::TransportKey;
use meshcore::txt::{TXT_TYPE_CLI_DATA, TXT_TYPE_PLAIN, TXT_TYPE_SIGNED_PLAIN};
use p5_support::*;

const PW: &[u8] = b"password";

struct W {
    sim: Sim,
    room: NodeId,
    rk: [u8; 32],
}

impl W {
    fn new() -> Self {
        let mut sim = Sim::new(SimConfig::default());
        let room = sim
            .add_node(NodeSpec::new("room", RoleKind::Room).seed(1))
            .expect("room");
        let rk = key(&sim, room);
        Self { sim, room, rk }
    }

    fn client(&mut self, name: &str, seed: u8) -> Pc {
        Pc::new(&mut self.sim, name, seed, &[self.room])
    }

    fn run(&mut self, ms: u64) {
        self.sim.run_for(ms);
    }

    fn now(&self) -> u64 {
        self.sim.now_ms()
    }

    /// Sends `frame` from `c` and runs `ms`.
    fn send(&mut self, c: &Pc, frame: &[u8], ms: u64) {
        c.send(&mut self.sim, frame);
        self.run(ms);
    }

    /// Logs `c` in over a zero-hop direct route and runs 700 ms; returns the decrypted replies.
    fn login(&mut self, c: &Pc, ts: u32, sync: u32, pw: &[u8]) -> Vec<(u64, Vec<u8>)> {
        let t = self.now();
        let f = c.room_login(&self.rk, ts, sync, pw, ROUTE_TYPE_DIRECT);
        self.send(c, &f, 700);
        c.replies(&self.sim, self.room, &self.rk, t)
    }

    fn set_guest_password(&mut self, pw: &str) {
        self.sim
            .cli(self.room, &format!("set guest.password {pw}"))
            .expect("cli");
    }

    fn entry(&self, c: &Pc) -> Option<meshcore::acl::ClientInfo> {
        self.sim
            .room(self.room)?
            .handler()
            .acl()
            .get_client(&c.pubk())
            .cloned()
    }

    fn posted(&self) -> u16 {
        self.sim
            .room(self.room)
            .expect("room")
            .handler()
            .num_posted()
    }

    /// Pushed posts (SIGNED_PLAIN texts) the room sent `c` since `from_ms`, decrypted.
    fn pushes_to(&self, c: &Pc, from_ms: u64) -> Vec<(u64, Vec<u8>)> {
        c.replies(&self.sim, self.room, &self.rk, from_ms)
            .into_iter()
            .filter(|(_, d)| d.len() > 5 && d[4] >> 2 == TXT_TYPE_SIGNED_PLAIN)
            .collect()
    }

    /// Runs until a push reaches `c` (at most `max_ms`) and returns it.
    fn wait_push(&mut self, c: &Pc, from_ms: u64, max_ms: u64) -> Option<Vec<u8>> {
        let (room, rk) = (self.room, self.rk);
        self.sim.run_until(max_ms, |s| {
            c.replies(s, room, &rk, from_ms)
                .iter()
                .any(|(_, d)| d.len() > 5 && d[4] >> 2 == TXT_TYPE_SIGNED_PLAIN)
        });
        self.pushes_to(c, from_ms).into_iter().next().map(|p| p.1)
    }

    /// The post text of a push (`[ts][flags][author 4][text]`, padding removed).
    fn text_of(push: &[u8]) -> Vec<u8> {
        let end = push.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1);
        push[9..end].to_vec()
    }

    /// Sends the ACK for `push` from `c`.
    fn ack(&mut self, c: &Pc, push: &[u8]) {
        let f = ack_frame(c.ack_for(push));
        self.send(c, &f, 500);
    }
}

/// An admin (seed 10) and a read-write member (seed 20, guest password "club"), both logged in.
fn room_with_two() -> (W, Pc, Pc) {
    let mut w = W::new();
    let a = w.client("a", 10);
    let b = w.client("b", 20);
    w.run(2_000);
    assert_eq!(w.login(&a, 100, 0, PW).len(), 1);
    w.set_guest_password("club");
    assert_eq!(w.login(&b, 100, 0, b"club").len(), 1);
    (w, a, b)
}

#[test]
fn r1_logins_wrong_password_blank_password_and_replay() {
    big_stack(|| {
        let mut w = W::new();
        let a = w.client("a", 10);
        let b = w.client("b", 20);
        let g = w.client("g", 30);
        let bad = w.client("bad", 40);
        let u = w.client("u", 50);
        w.run(2_000);
        w.set_guest_password("club");

        // Admin: the 13-byte reply, after the 300 ms response delay.
        let t = w.now();
        let r = w.login(&a, 100, 0, PW);
        assert_eq!(r.len(), 1);
        assert!(r[0].0 >= t + 300, "response delay, got {}", r[0].0 - t);
        let d = &r[0].1;
        assert!(d.len() >= 13);
        assert_eq!(
            (d[4], d[5], d[6], d[7], d[12]),
            (0, 0, 1, PERM_ACL_ADMIN, 2)
        );

        // Guest password: read-write, not admin.
        let r = w.login(&b, 100, 0, b"club");
        assert_eq!((r[0].1[6], r[0].1[7]), (0, PERM_ACL_READ_WRITE));

        // Wrong password, and a prefix of the right one: no reply, no entry.
        for pw in [&b"clubx"[..], b"clu", b"nope"] {
            assert!(w.login(&bad, 100, 0, pw).is_empty());
            assert!(w.entry(&bad).is_none());
        }

        // Read-only guests: opt in, then any password makes a GUEST (never saved).
        w.sim.cli(w.room, "set allow.read.only on").expect("cli");
        let r = w.login(&g, 5, 0, b"anything");
        assert_eq!((r[0].1[6], r[0].1[7]), (2, PERM_ACL_GUEST));
        w.sim.cli(w.room, "set allow.read.only off").expect("cli");

        // Blank password: a known client reuses its entry (keeps admin), a stranger gets nothing.
        // At or below the client's mark it is a replay and gets no reply.
        assert!(w.login(&a, 100, 0, b"").is_empty());
        let r = w.login(&a, 101, 0, b"");
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].1[6], r[0].1[7]), (1, PERM_ACL_ADMIN));
        assert!(w.login(&u, 1, 0, b"").is_empty());
        assert!(w.entry(&u).is_none());

        // The stranger's blank login was the fourth wrong password: the limit holds every
        // password for 180 s. Let the window pass.
        assert!(w.login(&b, 102, 0, b"club").is_empty(), "limit spent");
        w.run(181_000);
        // Replay: the timestamp must be newer than the last login's.
        for ts in [100, 99] {
            assert!(w.login(&b, ts, 0, b"club").is_empty(), "ts {ts}");
        }
        assert_eq!(w.login(&b, 101, 0, b"club").len(), 1);
        assert_eq!(w.entry(&b).expect("entry").last_timestamp, 101);
    });
}

#[test]
fn r2_post_is_acked_pushed_to_the_other_client_and_sync_since_advances() {
    big_stack(|| {
        let (mut w, a, b) = room_with_two();
        let t = w.now();
        w.send(&b, &b.txt(&w.rk, 200, TXT_TYPE_PLAIN, "hello"), 700);
        // The ACK is the text hash, flooded (no path is known) 200 ms after the post.
        let acks = acks_from(&w.sim, w.room, t);
        assert_eq!(acks.len(), 1);
        assert!(acks[0].0 >= t + 200);
        let mut plain = 200u32.to_le_bytes().to_vec();
        plain.push(TXT_TYPE_PLAIN << 2);
        plain.extend_from_slice(b"hello");
        assert_eq!(acks[0].2, ack_of(&[&plain, &b.pubk()]).to_le_bytes());
        assert_eq!(w.posted(), 1);

        // A guest-level member cannot post: no ACK, nothing stored.
        let t = w.now();
        let g = w.client("g", 30);
        w.sim.cli(w.room, "set allow.read.only on").expect("cli");
        assert_eq!(w.login(&g, 5, 0, b"x").len(), 1);
        w.send(&g, &g.txt(&w.rk, 6, TXT_TYPE_PLAIN, "nope"), 700);
        assert!(acks_from(&w.sim, w.room, t).is_empty());
        assert_eq!(w.posted(), 1);

        // The other client gets the post once the RTC is two seconds past it; the author does not.
        let push = w.wait_push(&a, t, 8_000).expect("pushed to the admin");
        assert_eq!(&push[5..9], &b.pubk()[..4], "author prefix");
        assert_eq!(W::text_of(&push), b"hello");
        let post_ts = u32::from_le_bytes(push[..4].try_into().expect("ts"));
        assert_eq!(w.entry(&a).expect("a").extra.room.sync_since, 0);
        assert_ne!(w.entry(&a).expect("a").extra.room.pending_ack, 0);
        w.ack(&a, &push);
        let e = w.entry(&a).expect("a").extra.room;
        assert_eq!(
            (e.pending_ack, e.push_failures, e.sync_since),
            (0, 0, post_ts)
        );
        assert!(w.pushes_to(&b, t).is_empty(), "never back to the author");
        // Delivered: nothing more arrives.
        let t = w.now();
        w.run(15_000);
        assert!(w.pushes_to(&a, t).is_empty());
    });
}

#[test]
fn r2c_two_companions_log_in_post_and_receive_the_push() {
    use meshcore::companion::{CMD_SEND_LOGIN, PUSH_CODE_LOGIN_SUCCESS, PUSH_CODE_MSG_WAITING};
    use qa_support::{Net, exchange_adverts, good};
    big_stack(|| {
        let mut net = Net::new(7);
        let room = net.add("room", RoleKind::Room, 1);
        let c1 = net.add("c1", RoleKind::Companion, 2);
        let c2 = net.add("c2", RoleKind::Companion, 3);
        for (x, y) in [(room, c1), (room, c2), (c1, c2)] {
            net.link(x, y, good());
        }
        net.connect(c1);
        net.connect(c2);
        // The room's own advert (10.5 s after boot) and the companions' make everyone known.
        net.run(15_000);
        exchange_adverts(&mut net, &[c1, c2]);
        let rk = net.key(room);
        for c in [c1, c2] {
            let mut f = vec![CMD_SEND_LOGIN];
            f.extend_from_slice(&rk);
            f.extend_from_slice(PW);
            net.request(c, &f).expect("login accepted");
            assert!(
                net.wait_for(c, PUSH_CODE_LOGIN_SUCCESS, 10_000).is_some(),
                "login success push"
            );
        }
        // c1 posts; c2 is told a message is waiting and the text reaches its queue.
        // The text must be newer than the login's timestamp (the RTC), or the room ignores it.
        let ts = net.sim.wall_secs(c1).expect("wall");
        net.dm(c1, &rk, ts, "hi room");
        assert!(net.wait_for(c2, PUSH_CODE_MSG_WAITING, 20_000).is_some());
        let msgs = net.sync_all(c2, 8);
        assert_eq!(msgs.len(), 1);
        assert!(
            msgs[0].windows(7).any(|w| w == b"hi room"),
            "the post text is in the synced message"
        );
        // c1, the author, is not sent its own post.
        net.run(20_000);
        assert!(net.sync_all(c1, 8).is_empty());
    });
}

#[test]
fn r3_reconnect_with_sync_since_gets_the_backlog_in_order_and_the_ring_loses_the_oldest() {
    big_stack(|| {
        let mut w = W::new();
        let a = w.client("a", 10);
        w.run(2_000);
        assert_eq!(w.login(&a, 100, 0, PW).len(), 1);
        for i in 0..2 {
            w.sim.cli(w.room, &format!("room.post b{i}")).expect("cli");
        }
        // The admin is online for the first two and acknowledges them.
        for i in 0..2 {
            let t = w.now();
            let p = w.wait_push(&a, t, 10_000).expect("push");
            assert_eq!(W::text_of(&p), format!("b{i}").into_bytes());
            w.ack(&a, &p);
        }
        let seen = w.entry(&a).expect("a").extra.room.sync_since;
        assert_ne!(seen, 0);

        // Offline: its link is gone, two more posts pile up.
        w.sim.unlink(a.node, w.room);
        for i in 2..4 {
            w.sim.cli(w.room, &format!("room.post b{i}")).expect("cli");
        }
        w.run(10_000);
        // Reconnect says what it has: the backlog arrives in order, nothing older.
        w.sim.link(a.node, w.room, good()).expect("link");
        assert_eq!(w.login(&a, 200, seen, PW).len(), 1);
        let mut got = Vec::new();
        for _ in 0..2 {
            let t = w.now();
            let p = w.wait_push(&a, t, 10_000).expect("backlog push");
            got.push(W::text_of(&p));
            w.ack(&a, &p);
        }
        assert_eq!(got, [b"b2".to_vec(), b"b3".to_vec()]);

        // Overflow: 35 posts into a 32-slot ring; a new client gets the newest 32 in order.
        for i in 0..35 {
            w.sim.cli(w.room, &format!("room.post p{i}")).expect("cli");
        }
        assert_eq!(w.posted(), 39);
        let c = w.client("c", 11);
        w.sim.cli(w.room, "set guest.password club").expect("cli");
        assert_eq!(w.login(&c, 5, 0, b"club").len(), 1);
        let mut texts = Vec::new();
        loop {
            let t = w.now();
            let Some(p) = w.wait_push(&c, t, 8_000) else {
                break;
            };
            texts.push(String::from_utf8(W::text_of(&p)).expect("utf8"));
            w.ack(&c, &p);
        }
        let want: Vec<_> = (3..35).map(|i| format!("p{i}")).collect();
        assert_eq!(texts, want, "posts 0..3 were overwritten");
    });
}

#[test]
fn r4_keep_alive_with_and_without_force_since_appends_the_unsynced_count() {
    big_stack(|| {
        let (mut w, a, b) = room_with_two();
        w.send(&b, &b.txt(&w.rk, 200, TXT_TYPE_PLAIN, "news"), 700);
        // A keep-alive is answered only direct, so the room first learns a path to the admin.
        let t = w.now();
        w.send(&a, &a.req(&w.rk, 300, &[0x02]), 1_500);
        assert!(acks_from(&w.sim, w.room, t).is_empty(), "no path: no reply");
        w.send(&a, &a.path_msg(&w.rk, &[0x55], None), 500);
        assert_eq!(w.entry(&a).expect("a").out_path_len, 1);

        let force = 1_234u32;
        let mut body = vec![0x02];
        body.extend_from_slice(&force.to_le_bytes());
        let t = w.now();
        w.send(&a, &a.req(&w.rk, 301, &body), 1_500);
        // The sync point moved back: the post is pushed again from there.
        assert_eq!(w.entry(&a).expect("a").extra.room.sync_since, force);
        assert!(
            !w.pushes_to(&a, t).is_empty(),
            "resynced from the forced point"
        );
        let acks = acks_from(&w.sim, w.room, t);
        assert_eq!(acks.len(), 1);
        assert!(acks[0].0 >= t + 300);
        let mut plain = 301u32.to_le_bytes().to_vec();
        plain.extend_from_slice(&body);
        assert_eq!(acks[0].2.len(), 5);
        assert_eq!(&acks[0].2[..4], &ack_of(&[&plain, &a.pubk()]).to_le_bytes());
        assert_eq!(acks[0].2[4], 1, "one unsynced post");

        // Without forceSince the sync point stays and the hash covers four zero bytes.
        let t = w.now();
        w.send(&a, &a.req(&w.rk, 302, &[0x02]), 1_500);
        assert_eq!(w.entry(&a).expect("a").extra.room.sync_since, force);
        let acks = acks_from(&w.sim, w.room, t);
        let mut plain = 302u32.to_le_bytes().to_vec();
        plain.extend_from_slice(&[0x02, 0, 0, 0, 0]);
        assert_eq!(&acks[0].2[..4], &ack_of(&[&plain, &a.pubk()]).to_le_bytes());

        // Over a flood it gets nothing.
        let t = w.now();
        let f = a.req_via(&w.rk, 303, &[0x02], ROUTE_TYPE_FLOOD, &[]);
        w.send(&a, &f, 1_500);
        assert!(acks_from(&w.sim, w.room, t).is_empty());
    });
}

#[test]
fn r5_three_push_timeouts_stop_pushes_and_activity_resumes_them() {
    big_stack(|| {
        let (mut w, a, b) = room_with_two();
        w.send(&b, &b.txt(&w.rk, 200, TXT_TYPE_PLAIN, "lost"), 700);
        let from = w.now();
        // The admin never acknowledges: the flood push is tried three times, then dropped.
        let (room, ak) = (w.room, a.pubk());
        let mut first_timeout = None;
        w.sim.run_until(20_000, |s| {
            let e = s
                .room(room)
                .and_then(|r| r.handler().acl().get_client(&ak).cloned());
            if let Some(e) = e
                && e.extra.room.pending_ack != 0
            {
                let now = s.clock().wrapped();
                first_timeout = Some(e.extra.room.ack_timeout.wrapping_sub(now));
                return true;
            }
            false
        });
        assert_eq!(first_timeout, Some(12_000), "flood push timeout");
        w.run(90_000);
        assert_eq!(w.pushes_to(&a, from).len(), 3, "three tries, then skipped");
        let e = w.entry(&a).expect("a").extra.room;
        assert_eq!((e.push_failures, e.pending_ack), (3, 0));
        w.run(30_000);
        assert_eq!(w.pushes_to(&a, from).len(), 3, "and no more");

        // A request from the admin counts as activity.
        let t = w.now();
        w.send(&a, &a.req(&w.rk, 500, &[0x07]), 300);
        assert_eq!(w.entry(&a).expect("a").extra.room.push_failures, 0);
        w.run(5_000);
        assert_eq!(w.pushes_to(&a, t).len(), 1, "pushing resumed");
    });
}

#[test]
fn r6_direct_push_through_a_repeater_scales_its_timeout_and_replies_stay_in_scope() {
    big_stack(|| {
        let mut sim = Sim::new(SimConfig::default());
        let room = sim
            .add_node(NodeSpec::new("room", RoleKind::Room).seed(1))
            .expect("room");
        let rep = sim
            .add_node(NodeSpec::new("rep", RoleKind::Repeater).seed(2))
            .expect("rep");
        sim.link(room, rep, good()).expect("link");
        let (rk, repk) = (key(&sim, room), key(&sim, rep));
        let a = Pc::new(&mut sim, "a", 10, &[rep]);
        let m = Pc::new(&mut sim, "m", 20, &[rep]);
        let mut w = W { sim, room, rk };
        w.run(2_000);

        // The login is a flood across the repeater; the reply is a path return back over it.
        let t = w.now();
        let f = a.room_login(&rk, 100, 0, PW, ROUTE_TYPE_FLOOD);
        w.send(&a, &f, 3_000);
        let r = a.replies(&w.sim, room, &rk, t);
        assert!(
            !r.is_empty(),
            "a reply reached the client through the repeater"
        );
        assert_eq!(w.entry(&a).expect("a").out_path_len, OUT_PATH_UNKNOWN_LEN);
        w.set_guest_password("club");
        let f = m.room_login(&rk, 100, 0, b"club", ROUTE_TYPE_FLOOD);
        w.send(&m, &f, 3_000);

        // The admin tells the room the way back (one hop: the repeater's hash).
        let back = [repk[0]];
        w.send(&a, &a.path_msg(&rk, &back, None), 3_000);
        let e = w.entry(&a).expect("a");
        assert_eq!(e.out_path_len, 1);
        assert_eq!(e.out_path[0], repk[0]);

        // A member's post (also a flood across the repeater) is pushed direct to the admin.
        let f = m.txt_via(&rk, 200, TXT_TYPE_PLAIN, "via", ROUTE_TYPE_FLOOD, &[]);
        // Watched from the start: the push may leave within the first 3 s, and the timeout must be
        // read at the instant it is set.
        w.send(&m, &f, 0);
        let ak = a.pubk();
        let mut timeout = None;
        w.sim.run_until(18_000, |s| {
            let e = s
                .room(room)
                .and_then(|r| r.handler().acl().get_client(&ak).cloned());
            if let Some(e) = e
                && e.extra.room.pending_ack != 0
            {
                timeout = Some(e.extra.room.ack_timeout.wrapping_sub(s.clock().wrapped()));
                return true;
            }
            false
        });
        // 4000 + 2000 * (1 hop + 1)
        assert_eq!(timeout, Some(8_000));
        w.run(3_000);
        let pushed: Vec<_> = frames_from(&w.sim, room, 0)
            .into_iter()
            .filter(|(_, b)| ptype(b) == PAYLOAD_TYPE_TXT_MSG)
            .filter(|(_, b)| {
                a.open(&rk, b)
                    .is_some_and(|d| d[4] >> 2 == TXT_TYPE_SIGNED_PLAIN)
            })
            .collect();
        assert_eq!(pushed.len(), 1);
        let p = parse(&pushed[0].1);
        assert!(p.is_route_direct());
        assert_eq!(&p.path[..usize::from(p.path_len)], &back);
        // The repeater relayed it: the admin heard it from there.
        assert!(
            frames_from(&w.sim, rep, 0)
                .iter()
                .any(|(_, b)| ptype(b) == PAYLOAD_TYPE_TXT_MSG && b.len() == pushed[0].1.len() - 1),
            "relayed (one hash consumed)"
        );

        // With a default region: a flooded (unscoped) login is answered unscoped, but a direct
        // login from a stranger has no path to answer on, so the reply floods in the default scope.
        w.sim.cli(room, "region default #team").expect("cli");
        w.sim.cli(room, "set guest.password x").expect("cli");
        let team = TransportKey::from_name(b"#team");
        let c = Pc::new(&mut w.sim, "c", 30, &[room]);
        let first_reply = |w: &W, t: u64| {
            frames_from(&w.sim, room, t)
                .into_iter()
                .find(|(_, b)| c.open(&rk, b).is_some())
                .map(|(_, b)| parse(&b))
        };
        let t = w.now();
        let f = c.room_login(&rk, 100, 0, b"x", ROUTE_TYPE_FLOOD);
        w.send(&c, &f, 3_000);
        let p = first_reply(&w, t).expect("a reply to the flood login");
        assert_eq!(
            p.route_type(),
            ROUTE_TYPE_FLOOD,
            "an unscoped request gets an unscoped reply"
        );
        let t = w.now();
        let f = c.room_login(&rk, 101, 0, b"x", ROUTE_TYPE_DIRECT);
        w.send(&c, &f, 3_000);
        let p = first_reply(&w, t).expect("a reply to the direct login");
        assert_eq!(p.route_type(), ROUTE_TYPE_TRANSPORT_FLOOD);
        assert_eq!(p.transport_codes[0], team.calc_packet_code(&p));
    });
}

/// `out_path_len` of an entry without a known path.
const OUT_PATH_UNKNOWN_LEN: u8 = meshcore::acl::OUT_PATH_UNKNOWN;

#[test]
fn r7_reboot_keeps_admins_and_drops_guests_and_posts() {
    big_stack(|| {
        let (mut w, a, b) = room_with_two();
        w.send(&b, &b.txt(&w.rk, 200, TXT_TYPE_PLAIN, "ephemeral"), 700);
        assert_eq!(w.posted(), 1);
        // The lazy ACL write lands 5 s after the logins.
        w.run(8_000);
        let acl = w.sim.read_file(w.room, "/repeater/acl").expect("acl file");
        assert_eq!(acl.len() % 136, 0);
        assert_eq!(acl.len() / 136, 1, "admins only on disk");

        w.sim.reboot(w.room).expect("reboot");
        assert_eq!(key(&w.sim, w.room), w.rk, "same identity");
        assert!(w.entry(&a).expect("admin survives").is_admin());
        assert!(w.entry(&b).is_none(), "member dropped");
        assert_eq!(w.posted(), 0, "posts are RAM only");
        // The returning admin logs in again and is pushed nothing old.
        let t = w.now();
        assert_eq!(w.login(&a, 900, 0, PW).len(), 1);
        w.run(20_000);
        assert!(w.pushes_to(&a, t).is_empty());
    });
}

#[test]
fn r8_remote_cli_room_post_and_setperm_and_a_time_sync_step_shifts_last_activity() {
    big_stack(|| {
        let (mut w, a, b) = room_with_two();
        // Remote CLI: admin only, replied as CLI_DATA text without an ACK.
        let t = w.now();
        w.send(
            &a,
            &a.txt(&w.rk, 101, TXT_TYPE_CLI_DATA, "room.post from the admin"),
            1_000,
        );
        let rep = a.replies(&w.sim, w.room, &w.rk, t);
        assert_eq!(rep.len(), 1);
        assert_eq!(rep[0].1[4] >> 2, TXT_TYPE_CLI_DATA);
        assert!(acks_from(&w.sim, w.room, t).is_empty(), "no ACK for CLI");
        assert_eq!(w.posted(), 1);
        let p = w
            .wait_push(&b, t, 10_000)
            .expect("the member gets the post");
        assert_eq!(W::text_of(&p), b"from the admin");
        w.ack(&b, &p);
        // A member's CLI is ignored.
        let t = w.now();
        w.send(
            &b,
            &b.txt(&w.rk, 150, TXT_TYPE_CLI_DATA, "room.post hax"),
            1_000,
        );
        assert!(
            b.replies(&w.sim, w.room, &w.rk, t)
                .iter()
                .all(|(_, d)| d[4] >> 2 != TXT_TYPE_CLI_DATA)
        );
        assert_eq!(w.posted(), 1);

        // setperm makes a new admin; the ACL is written lazily.
        let n = w.client("n", 55);
        let t = w.now();
        let line = format!("setperm 03 {}", n.hex());
        w.send(&a, &a.txt(&w.rk, 102, TXT_TYPE_CLI_DATA, &line), 1_000);
        let rep = a.replies(&w.sim, w.room, &w.rk, t);
        assert_eq!(rep.len(), 1);
        let d = &rep[0].1;
        let end = d.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1);
        assert_eq!(&d[5..end], b"OK");
        assert!(w.entry(&n).expect("n").is_admin());
        w.run(7_000);
        let acl = w.sim.read_file(w.room, "/repeater/acl").expect("acl file");
        assert_eq!(acl.len() / 136, 2, "both admins saved");
    });
}

#[test]
fn r8b_a_forward_time_sync_step_shifts_last_activity() {
    use em_host::sim::DEFAULT_EPOCH;
    big_stack(|| {
        // Six repeaters advertise now and an hour later; the room's clock is 1000 s behind.
        let mut sim = Sim::new(SimConfig::default());
        let senders: Vec<NodeId> = (0..6)
            .map(|i| {
                sim.add_node(NodeSpec::new(&format!("s{i}"), RoleKind::Repeater).seed(10 + i))
                    .expect("sender")
            })
            .collect();
        let room = sim
            .add_node(NodeSpec::new("room", RoleKind::Room).seed(1))
            .expect("room");
        for &s in &senders {
            sim.link(room, s, good()).expect("link");
        }
        sim.set_wall_secs(room, DEFAULT_EPOCH - 1000).expect("wall");
        sim.cli(room, "set meshtimesync on").expect("cli");
        let rk = key(&sim, room);
        let a = Pc::new(&mut sim, "a", 10, &[room]);
        let mut w = W { sim, room, rk };
        w.run(2_000);
        assert_eq!(w.login(&a, 100, 0, PW).len(), 1);
        let before = w.entry(&a).expect("a").last_activity;
        assert_ne!(before, 0);

        let round = |sim: &mut Sim| {
            for &s in &senders {
                sim.cli(s, "advert.zerohop").expect("advert");
                sim.run_for(10_000);
            }
        };
        sim_run_to(&mut w.sim, 30_000);
        round(&mut w.sim);
        sim_run_to(&mut w.sim, 3_600_000 + 30_000);
        round(&mut w.sim);
        sim_run_to(&mut w.sim, 4_700_000);

        let step = i64::from(w.sim.wall_secs(room).expect("wall"))
            - i64::from(DEFAULT_EPOCH + (w.now() / 1000) as u32);
        assert!(step.abs() <= 5, "the clock converged ({step} s off)");
        let after = w.entry(&a).expect("a").last_activity;
        let shift = i64::from(after) - i64::from(before);
        // The bookkeeping followed the clock step of about +1000 s (plus the time that passed).
        assert!(
            (995..=1005).contains(&shift),
            "last_activity moved with the clock: {shift}"
        );
    });
}

fn sim_run_to(sim: &mut Sim, until_ms: u64) {
    let left = until_ms.saturating_sub(sim.now_ms());
    sim.run_for(left);
}
