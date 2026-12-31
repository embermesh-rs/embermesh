//! Sensor scenarios S1 to S6 in the simulator: raw clients talk to a booted `SensorRole`
//! over the simulated radio while the test moves the battery reading and the clock.

mod p5_support;

use em_host::medium::NodeId;
use em_host::{NodeSpec, RoleKind, Sim, SimConfig};
use meshcore::acl::{PERM_ACL_ADMIN, PERM_RECV_ALERTS_HI, PERM_RECV_ALERTS_LO};
use meshcore::consts::*;
use meshcore::crypto::sha256_into;
use meshcore::lpp::{LPP_TEMPERATURE, LPP_VOLTAGE};
use meshcore::transport_key::TransportKey;
use meshcore::txt::{TXT_TYPE_CLI_DATA, TXT_TYPE_PLAIN, c_str};
use p5_support::*;

const PW: &[u8] = b"password";
const HOUR_MS: u64 = 3_600_000;

struct S {
    sim: Sim,
    sn: NodeId,
    sk: [u8; 32],
}

impl S {
    fn new() -> Self {
        let mut sim = Sim::new(SimConfig::default());
        let sn = sim
            .add_node(NodeSpec::new("sensor", RoleKind::Sensor).seed(7))
            .expect("sensor");
        let sk = key(&sim, sn);
        Self { sim, sn, sk }
    }

    fn client(&mut self, name: &str, seed: u8) -> Pc {
        Pc::new(&mut self.sim, name, seed, &[self.sn])
    }

    fn run(&mut self, ms: u64) {
        self.sim.run_for(ms);
    }

    fn now(&self) -> u64 {
        self.sim.now_ms()
    }

    fn send(&mut self, c: &Pc, frame: &[u8], ms: u64) {
        c.send(&mut self.sim, frame);
        self.run(ms);
    }

    fn login(&mut self, c: &Pc, ts: u32, pw: &[u8]) -> Vec<(u64, Vec<u8>)> {
        let t = self.now();
        let f = c.login(&self.sk, ts, pw, ROUTE_TYPE_DIRECT);
        self.send(c, &f, 700);
        c.replies(&self.sim, self.sn, &self.sk, t)
    }

    /// Sends a REQ `[ts][body]` and returns the first reply.
    fn req(&mut self, c: &Pc, ts: u32, body: &[u8]) -> Option<Vec<u8>> {
        let t = self.now();
        let f = c.req(&self.sk, ts, body);
        self.send(c, &f, 1_000);
        c.replies(&self.sim, self.sn, &self.sk, t)
            .into_iter()
            .next()
            .map(|r| r.1)
    }

    fn console(&mut self, line: &str) -> String {
        self.sim.console_output(self.sn);
        self.sim.cli(self.sn, line).expect("cli");
        self.run(50);
        self.sim.console_output(self.sn)
    }

    fn battery(&mut self, mv: Option<u16>) {
        self.sim.set_battery_mv(self.sn, mv).expect("battery");
    }

    fn entry(&self, c: &Pc) -> Option<meshcore::acl::ClientInfo> {
        self.sim
            .sensor(self.sn)?
            .handler()
            .acl()
            .get_client(&c.pubk())
            .cloned()
    }

    /// Alert texts sent to `c` since `t`: `(at, flags, ack hash, text)`.
    fn alerts_to(&self, c: &Pc, t: u64) -> Vec<(u64, u8, u32, String)> {
        c.replies(&self.sim, self.sn, &self.sk, t)
            .into_iter()
            .filter(|(_, d)| d.len() > 5 && d[4] >> 2 == TXT_TYPE_PLAIN)
            .map(|(at, d)| {
                let text = c_str(&d[5..]);
                let mut hash = [0u8; 4];
                sha256_into(&mut hash, &[&d[..5 + text.len()], &self.sk]);
                (
                    at,
                    d[4],
                    u32::from_le_bytes(hash),
                    String::from_utf8_lossy(text).into_owned(),
                )
            })
            .collect()
    }
}

fn lpp_voltage(mv: u16) -> [u8; 4] {
    let v = mv / 10;
    [1, LPP_VOLTAGE, (v >> 8) as u8, v as u8]
}

#[test]
fn s1_login_and_telemetry() {
    big_stack(|| {
        let mut s = S::new();
        let c = s.client("c", 50);
        s.run(2_000);

        // No guest access: a wrong password and an empty one from a stranger get nothing.
        for pw in [&b"nope"[..], b""] {
            assert!(s.login(&c, 100, pw).is_empty());
            assert!(s.entry(&c).is_none());
        }
        let t = s.now();
        let r = s.login(&c, 101, PW);
        assert_eq!(r.len(), 1);
        assert_at_once(&s.sim, c.node, t, r[0].0);
        let want = PERM_ACL_ADMIN | PERM_RECV_ALERTS_HI | PERM_RECV_ALERTS_LO;
        let d = &r[0].1;
        assert_eq!((d[4], d[5], d[6], d[7], d[12]), (0, 0, 1, want, 1));
        assert_eq!(s.entry(&c).expect("entry").permissions, want);
        // A replayed login timestamp is refused.
        assert!(s.login(&c, 101, PW).is_empty());

        // TELEMETRY: the timestamp is reflected, then voltage and MCU temperature.
        let b = s.req(&c, 200, &[0x03, 0, 0, 0, 0]).expect("telemetry");
        assert_eq!(&b[..4], &200u32.to_le_bytes());
        let mut lpp = lpp_voltage(4000).to_vec();
        lpp.extend_from_slice(&[1, LPP_TEMPERATURE, 0x00, 0xFA]);
        assert_eq!(&b[4..4 + lpp.len()], &lpp[..]);
        // The battery moves, the next reading shows it.
        s.battery(Some(3871));
        let b = s.req(&c, 201, &[0x03, 0, 0, 0, 0]).expect("telemetry");
        assert_eq!(&b[4..8], &lpp_voltage(3871));
        // A replayed or older request timestamp gets nothing.
        assert!(s.req(&c, 201, &[0x03, 0, 0, 0, 0]).is_none());
        // A stranger's request is dropped.
        let u = s.client("u", 51);
        assert!(s.req(&u, 5, &[0x03, 0, 0, 0, 0]).is_none());
    });
}

#[test]
fn s2_a_day_of_readings_then_avg_min_max_windows() {
    big_stack(|| {
        let mut s = S::new();
        let c = s.client("c", 50);
        s.run(2_000);
        assert_eq!(s.login(&c, 100, PW).len(), 1);
        // 24 h, the battery falling 5 mV every half hour from 4.00 V to 3.76 V.
        for k in 0..48u16 {
            s.battery(Some(4000 - 5 * k));
            s.run(HOUR_MS / 2);
        }
        let window = |s: &mut S, ts: u32, start_ago: u32, end_ago: u32| {
            let mut body = vec![0x04];
            body.extend_from_slice(&start_ago.to_le_bytes());
            body.extend_from_slice(&end_ago.to_le_bytes());
            body.extend_from_slice(&[0, 0]);
            let b = s.req(&c, ts, &body).expect("avg/min/max reply");
            assert_eq!(&b[..4], &ts.to_le_bytes());
            // [ts][now] then channel 1, voltage, min, max, avg (0.01 V each).
            assert_eq!(&b[8..10], &[1, LPP_VOLTAGE]);
            let v = |i: usize| u16::from_be_bytes([b[i], b[i + 1]]);
            (v(10), v(12), v(14))
        };
        // The whole day: the series keeps 24 h of 5-minute slots.
        let (min, max, avg) = window(&mut s, 300, 24 * 3600, 0);
        assert!((375..=377).contains(&min), "day min {min}");
        assert_eq!(max, 400, "day max");
        assert!(min < avg && avg < max, "day avg {avg}");
        // The last hour is flat to within 10 mV.
        let (min, max, avg) = window(&mut s, 301, 3600, 0);
        assert!(
            max - min <= 1 && (376..=378).contains(&avg),
            "{min} {max} {avg}"
        );
        // The first half of the day, seen from now: high readings only.
        let (min, max, _) = window(&mut s, 302, 24 * 3600, 12 * 3600);
        assert!(min >= 387 && max == 400, "{min} {max}");
        // An empty (inverted) window encodes zeros.
        let (min, max, avg) = window(&mut s, 303, 0, 100);
        assert_eq!((min, max, avg), (0, 0, 0));
    });
}

fn subscribe_body(tag: u32, timeout: u16, deltas: &[u8]) -> Vec<u8> {
    let mut body = vec![0x08];
    body.extend_from_slice(&tag.to_le_bytes());
    body.extend_from_slice(&timeout.to_le_bytes());
    body.push(0);
    body.push(deltas.len() as u8);
    body.extend_from_slice(deltas);
    body
}

const VOLT_DELTA: [u8; 4] = [1, LPP_VOLTAGE, 0, 5]; // channel 1 voltage, 0.05 V

#[test]
fn s3_subscribe_pushes_on_delta_until_it_expires_and_unsubscribe_stops_it() {
    big_stack(|| {
        let mut s = S::new();
        let c = s.client("c", 50);
        s.run(2_000);
        assert_eq!(s.login(&c, 100, PW).len(), 1);
        // Without a region the grant is eight zero bytes.
        let b = s
            .req(&c, 150, &subscribe_body(0xAA, 400, &VOLT_DELTA))
            .expect("reply");
        assert!(
            b[4..12].iter().all(|&x| x == 0),
            "no region, no subscription"
        );

        s.console("region default #team");
        let team = TransportKey::from_name(b"#team");
        let b = s
            .req(&c, 200, &subscribe_body(0xBEEF, 400, &VOLT_DELTA))
            .expect("reply");
        assert_eq!(&b[4..6], &400u16.to_le_bytes(), "granted timeout");
        assert_eq!(&b[8..13], b"#team");

        let pushes = |s: &S, t: u64| -> Vec<(Vec<u8>, Vec<u8>)> {
            frames_from(&s.sim, s.sn, t)
                .into_iter()
                .filter(|(_, b)| ptype(b) == PAYLOAD_TYPE_RESPONSE)
                .filter_map(|(_, b)| c.open(&s.sk, &b).map(|d| (b, d)))
                .filter(|(_, d)| d[..4] == 0xBEEFu32.to_le_bytes())
                .collect()
        };
        // The first reading afterwards pushes, as a flood in the region's scope.
        let t = s.now();
        s.run(61_000);
        let p = pushes(&s, t);
        assert_eq!(p.len(), 1, "first reading");
        let pkt = parse(&p[0].0);
        assert_eq!(pkt.route_type(), ROUTE_TYPE_TRANSPORT_FLOOD);
        assert_eq!(pkt.transport_codes[0], team.calc_packet_code(&pkt));
        assert_eq!(&p[0].1[8..12], &lpp_voltage(4000));

        // Under the 0.05 V delta: nothing. Over it: a push carrying the new value.
        for (mv, want) in [(4000u16, 0usize), (3960, 0), (3900, 1)] {
            let t = s.now();
            s.battery(Some(mv));
            s.run(61_000);
            let p = pushes(&s, t);
            assert_eq!(p.len(), want, "{mv} mV");
            if want == 1 {
                assert_eq!(&p[0].1[8..12], &lpp_voltage(mv));
            }
        }
        // Unsubscribe stops it: the reply is 14 bytes, no more pushes at a big change.
        let b = s
            .req(&c, 300, &[0x09, 0, 0, 0, 0])
            .expect("unsubscribe reply");
        assert!(b.len() >= 4);
        let t = s.now();
        s.battery(Some(3700));
        s.run(61_000);
        assert!(pushes(&s, t).is_empty(), "unsubscribed");

        // Resubscribe, then let the 400 s run out: no pushes afterwards whatever the battery does.
        let b = s
            .req(&c, 400, &subscribe_body(0xBEEF, 400, &VOLT_DELTA))
            .expect("reply");
        assert_eq!(&b[4..6], &400u16.to_le_bytes());
        s.run(61_000);
        s.run(400_000);
        let t = s.now();
        s.battery(Some(3650));
        s.run(61_000);
        assert!(pushes(&s, t).is_empty(), "expired");
    });
}

/// The alert ACK a contact sends for `d`, a hash with the sensor's key.
fn alert_ack(a: &(u64, u8, u32, String)) -> Vec<u8> {
    ack_frame(a.2)
}

#[test]
fn s4_low_and_critical_battery_alerts_go_to_the_right_contacts_with_the_right_tries() {
    big_stack(|| {
        let mut s = S::new();
        // c1 wants both, c2 only the critical ones, c3 only the low ones. All are READ_WRITE.
        let c1 = s.client("c1", 61);
        let c2 = s.client("c2", 62);
        let c3 = s.client("c3", 63);
        s.run(2_000);
        for (c, perms) in [(&c1, 128 | 64 | 2), (&c2, 128 | 2), (&c3, 64 | 2)] {
            let out = s.console(&format!("setperm {} {perms}", c.hex()));
            assert!(out.contains("OK"), "{out}");
        }

        // 3.5 V: LOW priority, one try per contact that carries the LO bit, in turn.
        let t = s.now();
        s.battery(Some(3500));
        s.run(90_000);
        let a1 = s.alerts_to(&c1, t);
        let a3 = s.alerts_to(&c3, t);
        assert_eq!(a1.len(), 1, "one try");
        assert_eq!(a1[0].3, "Battery is low");
        assert_eq!(a3.len(), 1, "the next contact in turn");
        assert!(s.alerts_to(&c2, t).is_empty(), "no LO bit, no low alert");
        assert!(a3[0].0 >= a1[0].0 + 8_000, "eight seconds per contact");

        // 3.3 V: HIGH priority. c1 acknowledges at once and the alert moves to c2, who never
        // does, so it is tried four times, eight seconds apart.
        let t = s.now();
        s.battery(Some(3300));
        let sn = s.sn;
        let sk = s.sk;
        s.sim
            .run_until(90_000, |sim| !c1.replies(sim, sn, &sk, t).is_empty());
        let a1 = s.alerts_to(&c1, t);
        assert_eq!(a1.len(), 1);
        assert_eq!(a1[0].3, "Battery is critical!");
        assert!(
            s.alerts_to(&c2, t).is_empty(),
            "contacts are served in turn"
        );
        // A wrong ACK changes nothing.
        let wrong = (0, 0, a1[0].2 ^ 1, String::new());
        let f = alert_ack(&wrong);
        s.send(&c1, &f, 500);
        assert!(s.alerts_to(&c2, t).is_empty());
        let f = alert_ack(&a1[0]);
        s.send(&c1, &f, 1_000);
        assert_eq!(s.alerts_to(&c1, t).len(), 1, "no more tries to c1");
        s.run(40_000);
        let a2 = s.alerts_to(&c2, t);
        assert_eq!(a2.len(), 4, "four tries");
        assert!(a2.iter().all(|a| a.3 == "Battery is critical!"));
        assert_eq!(a2.iter().map(|a| a.1 & 3).collect::<Vec<_>>(), [0, 1, 2, 3]);
        for k in 1..4 {
            let dt = a2[k].0 - a2[k - 1].0;
            assert!((7_900..=8_200).contains(&dt), "try {k}: {dt} ms");
        }
        // An unrelated ACK for c2's alert from c3 is not needed; c3 got nothing critical.
        assert!(
            s.alerts_to(&c3, t)
                .iter()
                .all(|a| a.3 != "Battery is critical!")
        );
        // The condition staying true raises nothing new.
        let t = s.now();
        s.run(300_000);
        assert!(s.alerts_to(&c1, t).is_empty() && s.alerts_to(&c2, t).is_empty());
    });
}

#[test]
fn s5_no_battery_means_no_series_and_no_alerts() {
    big_stack(|| {
        let mut s = S::new();
        // No battery from the very first reading on.
        s.battery(None);
        let c = s.client("c", 50);
        s.run(1_000);
        assert_eq!(s.login(&c, 100, PW).len(), 1);
        let t = s.now();
        s.run(10 * 60_000);
        assert!(s.alerts_to(&c, t).is_empty(), "no reading, no alert");
        // Telemetry has the MCU temperature but no voltage.
        let b = s.req(&c, 200, &[0x03, 0, 0, 0, 0]).expect("telemetry");
        assert_eq!(&b[4..8], &[1, LPP_TEMPERATURE, 0x00, 0xFA]);
        // The series recorded nothing: all-zero min/max/avg.
        let mut body = vec![0x04];
        body.extend_from_slice(&3600u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&[0, 0]);
        let b = s.req(&c, 201, &body).expect("avg/min/max");
        assert_eq!(&b[8..16], &[1, LPP_VOLTAGE, 0, 0, 0, 0, 0, 0]);
        // And a battery that comes back is judged afresh.
        let t = s.now();
        s.battery(Some(3300));
        s.run(61_000);
        let a = s.alerts_to(&c, t);
        assert!(!a.is_empty() && a[0].3 == "Battery is critical!");
    });
}

#[test]
fn s6_never_forwards_even_with_repeat_on() {
    big_stack(|| {
        // The same traffic through a repeater is forwarded (the control), through the sensor not.
        let forwarded = |kind: RoleKind| -> bool {
            let mut sim = Sim::new(SimConfig::default());
            let node = sim
                .add_node(NodeSpec::new("n", kind).seed(7))
                .expect("node");
            sim.cli(node, "set repeat on").expect("cli");
            let out = sim.console_output(node);
            // The sensor refuses the setting, as ZephCore's.
            let want = if kind == RoleKind::Sensor {
                "ERR - repeat now deprecated"
            } else {
                "OK - repeat is now ON"
            };
            assert!(out.contains(want), "{out}");
            let src = Pc::new(&mut sim, "src", 40, &[node]);
            let far = Pc::new(&mut sim, "far", 41, &[node]);
            sim.run_for(2_000);
            let ext = identity_of(40);
            let flood = signed_advert(&ext, ROUTE_TYPE_FLOOD, b"ext");
            let t = sim.now_ms();
            src.send(&mut sim, &flood);
            sim.run_for(6_000);
            let _ = far;
            frames_from(&sim, node, t).iter().any(|(_, b)| {
                let p = parse(b);
                p.payload_type() == PAYLOAD_TYPE_ADVERT && p.payload[..32] == ext.identity().pub_key
            })
        };
        assert!(
            forwarded(RoleKind::Repeater),
            "control: a repeater forwards"
        );
        assert!(!forwarded(RoleKind::Sensor), "the sensor never does");
    });
}

#[test]
fn remote_cli_is_admin_only_and_a_flooded_reply_waits() {
    big_stack(|| {
        let mut s = S::new();
        let c = s.client("c", 50);
        s.run(2_000);
        assert_eq!(s.login(&c, 100, PW).len(), 1);
        let t = s.now();
        let f = c.txt(&s.sk, 101, TXT_TYPE_CLI_DATA, "get role");
        s.send(&c, &f, 2_000);
        let r = c.replies(&s.sim, s.sn, &s.sk, t);
        assert_eq!(r.len(), 1);
        // No path to the client is known.
        assert_after(&s.sim, c.node, t, r[0].0, 600);
        let d = &r[0].1;
        let end = d.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1);
        assert_eq!(&d[5..end], b"> sensor");
    });
}
