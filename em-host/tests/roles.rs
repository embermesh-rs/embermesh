//! Real roles in the simulator. These need `RepeaterRole::boot` and `CompanionRole::boot`
//! (until they exist these tests are ignored because the stubs are `todo!()`).

use em_host::sim::DEFAULT_EPOCH;
use em_host::{LinkParams, NodeSpec, RoleKind, Sim, SimConfig};
use meshcore::consts::*;
use meshcore::crypto::{encrypt_then_mac, mac_then_decrypt};
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::packet::Packet;
use meshcore::txt::{TXT_TYPE_CLI_DATA, c_str};

/// Runs `f` on a thread with a big stack: a booted role is large.
fn big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

fn build(route: u8, ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut p = Packet::new();
    p.header = route | (ty << PH_TYPE_SHIFT);
    p.payload[..payload.len()].copy_from_slice(payload);
    p.payload_len = payload.len() as u8;
    let mut buf = [0u8; MAX_TRANS_UNIT];
    let n = p.write_to(&mut buf);
    buf[..n].to_vec()
}

/// A remote client with its own keys, speaking to a repeater.
struct Client(LocalIdentity);

impl Client {
    fn secret(&self, rep: &Identity) -> [u8; 32] {
        *self.0.shared_secret(&rep.pub_key).unwrap().as_bytes()
    }
    fn pubk(&self) -> [u8; 32] {
        self.0.identity().pub_key
    }
    fn login(&self, rep: &Identity, ts: u32, pw: &[u8]) -> Vec<u8> {
        let mut data = ts.to_le_bytes().to_vec();
        data.extend_from_slice(pw);
        data.push(0);
        let mut payload = vec![rep.pub_key[0]];
        payload.extend_from_slice(&self.pubk());
        let mut ct = [0u8; 200];
        let n = encrypt_then_mac(&self.secret(rep), &mut ct, &data);
        payload.extend_from_slice(&ct[..n]);
        build(ROUTE_TYPE_DIRECT, PAYLOAD_TYPE_ANON_REQ, &payload)
    }
    fn cli(&self, rep: &Identity, ts: u32, text: &str) -> Vec<u8> {
        let mut plain = ts.to_le_bytes().to_vec();
        plain.push(TXT_TYPE_CLI_DATA << 2);
        plain.extend_from_slice(text.as_bytes());
        let mut payload = vec![rep.pub_key[0], self.pubk()[0]];
        let mut ct = [0u8; 200];
        let n = encrypt_then_mac(&self.secret(rep), &mut ct, &plain);
        payload.extend_from_slice(&ct[..n]);
        build(ROUTE_TYPE_DIRECT, PAYLOAD_TYPE_TXT_MSG, &payload)
    }
    /// The decrypted text of a CLI reply (TXT_MSG or the PATH return around one), if `frame`
    /// is one for this client.
    fn cli_reply(&self, rep: &Identity, frame: &[u8]) -> Option<Vec<u8>> {
        let mut p = Packet::new();
        p.read_from(frame).ok()?;
        let ty = p.payload_type();
        if !matches!(ty, PAYLOAD_TYPE_TXT_MSG | PAYLOAD_TYPE_PATH)
            || p.payload[0] != self.pubk()[0]
            || p.payload[1] != rep.pub_key[0]
        {
            return None;
        }
        let mut out = [0u8; MAX_PACKET_PAYLOAD];
        let n = mac_then_decrypt(
            &self.secret(rep),
            &mut out,
            &p.payload[2..usize::from(p.payload_len)],
        )?;
        let d = &out[..n];
        if ty == PAYLOAD_TYPE_PATH {
            let bl = usize::from(d[0] & 63) * (usize::from(d[0] >> 6) + 1);
            Some(c_str(&d[2 + bl + 5..]).to_vec())
        } else {
            Some(c_str(&d[5..]).to_vec())
        }
    }
}

#[test]
fn repeater_answers_ver_and_keeps_its_identity_across_reboot() {
    big_stack(repeater_ver);
}

fn repeater_ver() {
    let mut sim = Sim::new(SimConfig::default());
    let r = sim
        .add_node(NodeSpec::new("r", RoleKind::Repeater).seed(1))
        .unwrap();
    let key = sim.public_key(r).expect("repeater has an identity");
    sim.cli(r, "ver").unwrap();
    sim.run_for(50);
    assert!(
        sim.console_output(r)
            .contains("  -> 1.18.2-zephcore (Build: 2026 Nov 24)")
    );
    sim.reboot(r).unwrap();
    assert_eq!(sim.public_key(r), Some(key));
}

#[test]
fn companion_advert_reaches_a_repeater() {
    big_stack(|| {
        let mut sim = Sim::new(SimConfig::default());
        let r = sim
            .add_node(NodeSpec::new("r", RoleKind::Repeater).seed(1))
            .unwrap();
        let c = sim
            .add_node(NodeSpec::new("c", RoleKind::Companion).seed(2))
            .unwrap();
        sim.link(r, c, LinkParams::default()).unwrap();
        let (modem, _) = sim.medium().borrow().modem_of(r).unwrap();
        sim.set_modem(c, modem).unwrap();
        // The companion app handshake answers with SELF_INFO (code 5).
        sim.app_send(c, &[1, 3, b'a', b'p', b'p', b' ', b' ', b' ', b' '])
            .unwrap();
        sim.run_for(200);
        let frames = sim.app_recv(c);
        assert!(
            frames.iter().any(|f| f[0] == 5),
            "{:?}",
            frames.iter().map(|f| f[0]).collect::<Vec<_>>()
        );
        // Its zero-hop advert is heard by the repeater. (A repeater lists only repeaters as
        // neighbours, so the neighbour table stays empty.)
        sim.cli(c, "advert.zerohop").unwrap();
        sim.run_for(10_000);
        let log = sim.air_log();
        let adv = log
            .iter()
            .find(|f| f.src == c)
            .expect("companion transmitted");
        assert_eq!(adv.heard, vec![(r, em_host::medium::Fate::Delivered)]);
    });
}

#[test]
fn two_repeaters_neighbours_and_remote_login_cli() {
    big_stack(two_repeaters);
}

fn two_repeaters() {
    let mut sim = Sim::new(SimConfig::default());
    let r1 = sim
        .add_node(NodeSpec::new("r1", RoleKind::Repeater).seed(1))
        .unwrap();
    let r2 = sim
        .add_node(NodeSpec::new("r2", RoleKind::Repeater).seed(2))
        .unwrap();
    let p = sim
        .add_node(NodeSpec::new("client", RoleKind::Probe).seed(3))
        .unwrap();
    // The probe runs the repeater's modem (set from its prefs at boot).
    let (modem, _) = sim.medium().borrow().modem_of(r1).unwrap();
    sim.set_modem(p, modem).unwrap();
    sim.link(r1, r2, LinkParams::default()).unwrap();
    sim.link(r1, p, LinkParams::default()).unwrap();
    let k1 = sim.public_key(r1).unwrap();
    assert_ne!(k1, sim.public_key(r2).unwrap(), "distinct sim identities");

    // r2 hears r1's zero-hop advert and lists it as a neighbour.
    sim.cli(r1, "advert.zerohop").unwrap();
    sim.run_for(10_000);
    sim.cli(r2, "neighbors").unwrap();
    sim.run_for(100);
    let out = sim.console_output(r2).to_uppercase();
    let prefix: String = k1[..4].iter().map(|b| format!("{b:02X}")).collect();
    assert!(out.contains(&prefix), "neighbours of r2: {out:?}");

    // A remote client logs in to r1 over the air and runs a CLI command.
    let client = Client(LocalIdentity::from_seed(&[9; 32]));
    let rep = Identity::new(k1);
    let ts = DEFAULT_EPOCH + 100;
    sim.probe(p).unwrap().take_heard();
    sim.probe_send(p, &client.login(&rep, ts, b"password"))
        .unwrap();
    sim.run_for(3000);
    sim.probe_send(p, &client.cli(&rep, ts + 1, "ver")).unwrap();
    sim.run_for(5000);
    let replies: Vec<Vec<u8>> = sim
        .probe(p)
        .unwrap()
        .take_heard()
        .iter()
        .filter_map(|h| client.cli_reply(&rep, &h.bytes))
        .collect();
    assert_eq!(
        replies,
        vec![b"1.18.2-zephcore (Build: 2026 Nov 24)".to_vec()]
    );

    // A wrong password gets no CLI service.
    let intruder = Client(LocalIdentity::from_seed(&[8; 32]));
    sim.probe_send(p, &intruder.login(&rep, ts, b"wrong"))
        .unwrap();
    sim.run_for(3000);
    sim.probe_send(p, &intruder.cli(&rep, ts + 1, "ver"))
        .unwrap();
    sim.run_for(5000);
    let got = sim
        .probe(p)
        .unwrap()
        .take_heard()
        .iter()
        .filter_map(|h| intruder.cli_reply(&rep, &h.bytes))
        .count();
    assert_eq!(got, 0);
}

#[test]
fn generated_identity_is_warned_about_and_marked_sim_only() {
    big_stack(|| {
        let dir = std::env::temp_dir().join(format!("em-host-simonly-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = SimConfig {
            state_dir: Some(dir.clone()),
            ..SimConfig::default()
        };
        let mut sim = Sim::new(cfg);
        assert!(
            sim.add_node(NodeSpec::new("..", RoleKind::Repeater))
                .is_err()
        );
        assert!(
            sim.add_node(NodeSpec::new("a.b", RoleKind::Repeater))
                .is_err()
        );
        sim.add_node(NodeSpec::new("r", RoleKind::Repeater).seed(1))
            .unwrap();
        let msgs = sim.take_messages().join("\n");
        assert!(
            msgs.contains("WARNING: generated a SIM-ONLY identity"),
            "{msgs}"
        );
        assert!(dir.join("r").join(em_host::sim::SIM_ONLY_MARKER).is_file());
        // A reboot loads the identity: no new warning, the marker stays.
        let r = sim.node_id("r").unwrap();
        sim.reboot(r).unwrap();
        assert!(!sim.take_messages().join("\n").contains("WARNING"));
        assert!(dir.join("r").join("SIM_ONLY").is_file());
        // Factory reset must not wipe the state dir's parent or the marker.
        sim.cli(r, "erase").unwrap();
        sim.run_for(2100);
        assert!(dir.join("r").join("SIM_ONLY").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    });
}
