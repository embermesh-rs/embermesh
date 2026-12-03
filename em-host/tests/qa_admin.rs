//! QA: repeater administration from a companion over the air — login (admin, guest,
//! wrong), remote CLI, ACL persistence across reboot, failed-login limiting, replay.

pub mod qa_support;

use em_host::RoleKind;
use em_host::medium::NodeId;
use meshcore::companion::{
    CMD_SEND_LOGIN, ContactMsg, PUSH_CODE_LOGIN_FAIL, PUSH_CODE_LOGIN_SUCCESS,
    PUSH_CODE_MSG_WAITING, RESP_CODE_SENT, SendTxtMsg,
};
use meshcore::txt::TXT_TYPE_CLI_DATA;
use qa_support::{Client, Net, big_stack, good};

/// c — r1 — r2: the companion administers r2, two hops away. Boot adverts are zero-hop
/// (upstream), so r2 is told to flood one and the network runs until it reached c.
fn two_hops() -> (Net, NodeId, NodeId, NodeId) {
    let mut net = Net::new(31);
    let c = net.add("c", RoleKind::Companion, 1);
    let r1 = net.add("r1", RoleKind::Repeater, 2);
    let r2 = net.add("r2", RoleKind::Repeater, 3);
    net.link(c, r1, good());
    net.link(r1, r2, good());
    net.connect(c);
    net.run(12_000);
    net.sim.cli(r2, "advert").expect("advert");
    net.run(20_000);
    (net, c, r1, r2)
}

/// `CMD_SEND_LOGIN`; returns the LOGIN_SUCCESS / LOGIN_FAIL push, if any came within 15 s.
fn login(net: &mut Net, c: NodeId, rep: &[u8; 32], pw: &str) -> Option<Vec<u8>> {
    let mut f = vec![CMD_SEND_LOGIN];
    f.extend_from_slice(rep);
    f.extend_from_slice(pw.as_bytes());
    let r = net.request(c, &f).expect("reply to SEND_LOGIN");
    assert_eq!(r[0], RESP_CODE_SENT, "SEND_LOGIN refused: {r:02x?}");
    for _ in 0..150 {
        net.run(100);
        if let Some(f) = net.take_code(c, PUSH_CODE_LOGIN_SUCCESS) {
            return Some(f);
        }
        if let Some(f) = net.take_code(c, PUSH_CODE_LOGIN_FAIL) {
            return Some(f);
        }
    }
    None
}

/// Sends `cmd` as CLI data to `rep` and returns the reply text, if one arrived within 15 s.
fn remote_cli(net: &mut Net, c: NodeId, rep: &[u8; 32], cmd: &str) -> Option<String> {
    let mut prefix = [0u8; 6];
    prefix.copy_from_slice(&rep[..6]);
    let m = SendTxtMsg {
        txt_type: TXT_TYPE_CLI_DATA,
        attempt: 0,
        timestamp: 0,
        pub_key_prefix: prefix,
        text: cmd.as_bytes(),
    };
    let mut b = [0u8; 200];
    let n = m.encode(&mut b).expect("encode");
    let r = net.request(c, &b[..n]).expect("reply");
    assert_eq!(r[0], RESP_CODE_SENT, "CLI send refused: {r:02x?}");
    net.wait_for(c, PUSH_CODE_MSG_WAITING, 15_000)?;
    let msgs = net.sync_all(c, 20);
    msgs.iter().find_map(|m| {
        let m = ContactMsg::decode(m)?;
        (m.txt_type == TXT_TYPE_CLI_DATA && m.sender_prefix == rep[..6])
            .then(|| String::from_utf8_lossy(m.data).into_owned())
    })
}

fn local_cli(net: &mut Net, node: NodeId, line: &str) -> String {
    net.sim.console_output(node);
    net.sim.cli(node, line).expect("cli");
    net.run(50);
    net.sim.console_output(node)
}

#[test]
fn admin_login_two_hops_then_remote_ver_set_get_neighbors() {
    big_stack(|| {
        let (mut net, c, r1, r2) = two_hops();
        let k2 = net.key(r2);
        let ok = login(&mut net, c, &k2, "password").expect("login reply");
        assert_eq!(ok[0], PUSH_CODE_LOGIN_SUCCESS, "{ok:02x?}");
        assert_eq!(ok[1], 1, "admin flag");
        assert_eq!(&ok[2..8], &k2[..6]);

        let ver = remote_cli(&mut net, c, &k2, "ver").expect("ver reply");
        assert_eq!(ver, "1.18.2-zephcore (Build: 2026 Nov 24)");

        let set = remote_cli(&mut net, c, &k2, "set name QA-R2").expect("set reply");
        assert_eq!(set, "OK");
        let get = remote_cli(&mut net, c, &k2, "get name").expect("get reply");
        assert_eq!(get, "> QA-R2");
        let local = local_cli(&mut net, r2, "get name");
        assert!(local.contains("> QA-R2"), "{local:?}");

        // r2's neighbour table lists r1 (repeaters list repeaters only).
        let k1 = net.key(r1);
        let nb = remote_cli(&mut net, c, &k2, "neighbors").expect("neighbors reply");
        let p1: String = k1[..4].iter().map(|b| format!("{b:02X}")).collect();
        assert!(nb.to_uppercase().contains(&p1), "neighbors: {nb:?}");
    });
}

#[test]
fn wrong_password_gets_no_service_and_guest_cannot_run_cli() {
    big_stack(|| {
        let (mut net, c, _r1, r2) = two_hops();
        let k2 = net.key(r2);
        // Wrong password: the repeater stays silent (upstream and ZephCore return nothing).
        let r = login(&mut net, c, &k2, "nope");
        assert!(
            r.as_ref().is_none_or(|f| f[0] == PUSH_CODE_LOGIN_FAIL),
            "wrong password accepted: {r:02x?}"
        );
        assert!(remote_cli(&mut net, c, &k2, "ver").is_none());

        // Empty guest password = open guest access on a repeater (upstream, ZephCore).
        let g = login(&mut net, c, &k2, "").expect("guest login reply");
        assert_eq!(g[0], PUSH_CODE_LOGIN_SUCCESS);
        assert_eq!(g[1], 0, "guest must not be admin");
        assert!(
            remote_cli(&mut net, c, &k2, "set name PWNED").is_none(),
            "guest ran a CLI command"
        );
        let local = local_cli(&mut net, r2, "get name");
        assert!(!local.contains("PWNED"), "{local:?}");
    });
}

#[test]
fn admin_session_survives_repeater_reboot_acl_persisted() {
    big_stack(|| {
        let (mut net, c, _r1, r2) = two_hops();
        let k2 = net.key(r2);
        let ok = login(&mut net, c, &k2, "password").expect("login");
        assert_eq!(ok[0], PUSH_CODE_LOGIN_SUCCESS);
        net.run(6000);
        net.sim.reboot(r2).expect("reboot");
        net.run(15_000);
        assert_eq!(net.key(r2), k2, "identity changed across reboot");
        let ver = remote_cli(&mut net, c, &k2, "ver");
        assert!(ver.is_some(), "admin lost after reboot: ACL not persisted");
        let acl = local_cli(&mut net, r2, "get acl");
        let mine: String = net.key(c)[..4].iter().map(|b| format!("{b:02X}")).collect();
        assert!(acl.to_uppercase().contains(&mine), "ACL: {acl:?}");
    });
}

#[test]
fn remote_reboot_command_reboots_repeater_and_it_comes_back() {
    big_stack(|| {
        let (mut net, c, _r1, r2) = two_hops();
        let k2 = net.key(r2);
        login(&mut net, c, &k2, "password").expect("login");
        let boots = net.sim.boot_count(r2);
        let _ = remote_cli(&mut net, c, &k2, "reboot");
        net.run(10_000);
        assert_eq!(net.sim.boot_count(r2), boots + 1, "repeater did not reboot");
        assert!(net.sim.is_on(r2));
        assert!(remote_cli(&mut net, c, &k2, "ver").is_some());
    });
}

#[test]
fn wrong_logins_hold_off_every_password_until_the_window_ends() {
    big_stack(|| {
        let (mut net, c, _r1, r2) = two_hops();
        let k2 = net.key(r2);
        for i in 0..4 {
            let r = login(&mut net, c, &k2, &format!("bad{i}"));
            assert!(r.is_none_or(|f| f[0] == PUSH_CODE_LOGIN_FAIL));
        }
        // The limit (4 per 180 s) is spent: the right password is not even compared.
        let r = login(&mut net, c, &k2, "password");
        assert!(
            r.as_ref().is_none_or(|f| f[0] == PUSH_CODE_LOGIN_FAIL),
            "{r:?}"
        );
        // Once the window has passed it works again.
        net.run(185_000);
        let ok = login(&mut net, c, &k2, "password").expect("login after the window");
        assert_eq!(ok[0], PUSH_CODE_LOGIN_SUCCESS);
    });
}

#[test]
fn password_change_over_the_air_takes_effect_and_persists() {
    big_stack(|| {
        let (mut net, c, _r1, r2) = two_hops();
        let k2 = net.key(r2);
        login(&mut net, c, &k2, "password").expect("login");
        let r = remote_cli(&mut net, c, &k2, "password s3cret").expect("reply");
        assert!(
            r.contains("s3cret") || r.starts_with("password now"),
            "{r:?}"
        );
        net.run(6000);
        net.sim.reboot(r2).expect("reboot");
        net.run(15_000);
        // A different client (fresh companion) must use the new password.
        let c2 = net.add("c2", RoleKind::Companion, 77);
        let r1 = net.sim.node_id("r1").expect("r1");
        net.link(c2, r1, good());
        net.connect(c2);
        // c2 needs r2 as a contact: a fresh flood advert from r2.
        net.sim.cli(r2, "advert").expect("advert");
        net.run(20_000);
        let old = login(&mut net, c2, &k2, "password");
        assert!(
            old.is_none_or(|f| f[0] == PUSH_CODE_LOGIN_FAIL),
            "old password still works after change+reboot"
        );
        let new = login(&mut net, c2, &k2, "s3cret").expect("login with new password");
        assert_eq!(new[0], PUSH_CODE_LOGIN_SUCCESS);
        assert_eq!(new[1], 1);
    });
}

/// A repeater with a raw client on a probe next to it.
fn raw_rig(seed: u64) -> (Net, NodeId, NodeId, [u8; 32]) {
    let mut net = Net::new(seed);
    let r = net.add("r", RoleKind::Repeater, 1);
    let p = net.add("p", RoleKind::Probe, 2);
    let (modem, _) = net.sim.medium().borrow().modem_of(r).expect("modem");
    net.sim.set_modem(p, modem).expect("modem");
    net.link(r, p, good());
    net.run(12_000);
    let k = net.key(r);
    (net, r, p, k)
}

/// Sends `frame` from the probe, runs 4 s, and counts replies from `rep` to `client`.
fn exchange(net: &mut Net, p: NodeId, client: &Client, rep: &[u8; 32], frame: &[u8]) -> usize {
    net.sim.probe(p).expect("probe").take_heard();
    net.sim.probe_send(p, frame).expect("send");
    net.run(4000);
    net.sim
        .probe(p)
        .expect("probe")
        .take_heard()
        .iter()
        .filter(|h| client.is_reply(rep, &h.bytes))
        .count()
}

#[test]
fn login_and_cli_with_older_timestamps_are_ignored_as_replays() {
    big_stack(|| {
        let (mut net, _r, p, k) = raw_rig(33);
        let cl = Client::new(5);
        let t = 1_767_225_700;
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &cl.login(&k, t, b"password")),
            1
        );
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &cl.cli(&k, t + 10, "ver")),
            1
        );
        // Older than the last accepted timestamp: replay, no answer.
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &cl.cli(&k, t + 5, "ver")),
            0,
            "CLI with an older timestamp answered"
        );
        // Re-login with the password and an older timestamp: replay (ZephCore RepeaterMesh.cpp).
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &cl.login(&k, t - 100, b"password")),
            0,
            "login with an older timestamp answered"
        );
        // A known client's empty-password re-login is answered from the ACL.
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &cl.login(&k, t + 20, b"")),
            1
        );
        // A fresh client replaying with ts 0 after a real login is refused.
        let c2 = Client::new(6);
        assert_eq!(
            exchange(&mut net, p, &c2, &k, &c2.login(&k, t, b"password")),
            1
        );
        assert_eq!(
            exchange(&mut net, p, &c2, &k, &c2.login(&k, t - 1, b"password")),
            0,
            "login with an older timestamp accepted"
        );
    });
}

/// The client's clock runs ten minutes behind the repeater's, so every CLI reply carries a
/// timestamp ahead of the client's next command. Back-to-back commands still run: a reply is
/// told apart from a command by its timestamp and content together, and ordinary replies are
/// pushed out of the client's reply marks without raising anything, however many there are.
/// Only replies that read as state-changing commands (`password now: ...`) are kept: when all
/// `REPLY_MARKS` marks are such replies, the next reply pushes the oldest out and raises the
/// client's mark to its timestamp, so the next command waits until the client's clock passes it.
#[test]
fn back_to_back_commands_from_a_client_whose_clock_is_behind() {
    big_stack(|| {
        let (mut net, r, p, k) = raw_rig(35);
        let cl = Client::new(5);
        let t = net.sim.wall_secs(r).expect("wall") - 600;
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &cl.login(&k, t, b"password")),
            1
        );
        let n = meshcore::acl::REPLY_MARKS as u32;
        // Many more ordinary commands than there are marks: no lockout.
        for i in 1..=3 * n {
            assert_eq!(
                exchange(&mut net, p, &cl, &k, &cl.cli(&k, t + i, "ver")),
                1,
                "command {i}"
            );
        }
        // `password` changes within the lag: the seventh raises the mark.
        for i in 1..=n + 1 {
            let cmd = format!("password pw{i}");
            assert_eq!(
                exchange(&mut net, p, &cl, &k, &cl.cli(&k, t + 3 * n + i, &cmd)),
                1,
                "password {i}"
            );
        }
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &cl.cli(&k, t + 4 * n + 2, "ver")),
            0,
            "behind the raised mark"
        );
        let now = net.sim.wall_secs(r).expect("wall");
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &cl.cli(&k, now + 1, "ver")),
            1,
            "once the client's clock has caught up"
        );
    });
}

#[test]
fn anonymous_basic_requests_are_rate_limited_then_recover() {
    big_stack(|| {
        let (mut net, _r, p, k) = raw_rig(34);
        let t = 1_767_225_700;
        let mut answered = 0;
        for i in 0..6u8 {
            let cl = Client::new(20 + i);
            // kind BASIC, reply path length 0.
            answered += exchange(
                &mut net,
                p,
                &cl,
                &k,
                &cl.anon(&k, t + u32::from(i), &[3, 0]),
            );
        }
        assert_eq!(answered, 4, "limiter allows 4 per 180 s");
        net.run(181_000);
        let cl = Client::new(40);
        assert_eq!(
            exchange(&mut net, p, &cl, &k, &cl.anon(&k, t + 400, &[3, 0])),
            1
        );
    });
}

#[test]
fn status_and_telemetry_requests_to_a_logged_in_repeater_are_answered() {
    big_stack(|| {
        let (mut net, c, _r1, r2) = two_hops();
        let k2 = net.key(r2);
        login(&mut net, c, &k2, "password").expect("login");
        let mut f = vec![meshcore::companion::CMD_SEND_STATUS_REQ];
        f.extend_from_slice(&k2);
        let r = net.request(c, &f).expect("reply");
        assert_eq!(r[0], RESP_CODE_SENT, "{r:02x?}");
        let st = net
            .wait_for(c, meshcore::companion::PUSH_CODE_STATUS_RESPONSE, 15_000)
            .expect("STATUS_RESPONSE");
        assert_eq!(&st[2..8], &k2[..6]);
        assert!(st.len() > 8 + 40, "status body too short: {}", st.len());

        let mut f = vec![meshcore::companion::CMD_SEND_TELEMETRY_REQ, 0, 0, 0];
        f.extend_from_slice(&k2);
        let r = net.request(c, &f).expect("reply");
        assert_eq!(r[0], RESP_CODE_SENT, "{r:02x?}");
        let te = net
            .wait_for(c, meshcore::companion::PUSH_CODE_TELEMETRY_RESPONSE, 15_000)
            .expect("TELEMETRY_RESPONSE");
        assert_eq!(&te[2..8], &k2[..6]);
    });
}
