//! QA: the companion's offline queue (messages while the app is away, MSG_WAITING, sync
//! order, overflow with channel messages evicted first) and the contact table limits.

pub mod qa_support;

use em_host::medium::NodeId;
use em_host::sim::DEFAULT_EPOCH;
use em_host::{RoleKind, SimConfig};
use meshcore::companion::{
    CMD_ADD_UPDATE_CONTACT, CMD_GET_CONTACTS, CMD_SEND_CHANNEL_TXT_MSG, CMD_SET_AUTOADD_CONFIG,
    ChannelMsg, ContactFrame, ContactMsg, ContactsStart, ERR_CODE_TABLE_FULL,
    PUSH_CODE_CONTACT_DELETED, PUSH_CODE_CONTACTS_FULL, PUSH_CODE_MSG_WAITING,
    PUSH_CODE_SEND_CONFIRMED, RESP_CODE_CONTACT, RESP_CODE_CONTACTS_START,
    RESP_CODE_END_OF_CONTACTS, RESP_CODE_ERR, RESP_CODE_OK,
};
use meshcore::identity::LocalIdentity;
use qa_support::{Net, big_stack, exchange_adverts, good, sent};

/// a — b directly linked, both apps connected, contacts exchanged.
fn pair() -> (Net, NodeId, NodeId) {
    let mut net = Net::new(41);
    let a = net.add("a", RoleKind::Companion, 1);
    let b = net.add("b", RoleKind::Companion, 2);
    net.link(a, b, good());
    net.connect(a);
    net.connect(b);
    exchange_adverts(&mut net, &[a, b]);
    net.take(a);
    net.take(b);
    (net, a, b)
}

/// Sends a DM from `a` to `b` and waits for its confirmation.
fn dm_confirmed(net: &mut Net, a: NodeId, kb: &[u8; 32], ts: u32, text: &str) -> bool {
    let s = sent(&net.dm(a, kb, ts, text));
    net.wait_for(
        a,
        PUSH_CODE_SEND_CONFIRMED,
        u64::from(s.est_timeout_ms) + 2000,
    )
    .is_some()
}

fn channel_msg(net: &mut Net, a: NodeId, ts: u32, text: &str) {
    let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
    f.extend_from_slice(&ts.to_le_bytes());
    f.extend_from_slice(text.as_bytes());
    let r = net.request(a, &f).expect("reply");
    assert_eq!(r[0], RESP_CODE_OK);
    net.run(2500);
}

fn dm_text(f: &[u8]) -> Option<String> {
    ContactMsg::decode(f).map(|m| String::from_utf8_lossy(m.data).into_owned())
}

#[test]
fn messages_while_app_away_are_acked_then_prompted_and_synced_in_order() {
    big_stack(|| {
        let (mut net, a, b) = pair();
        let kb = net.key(b);
        net.disconnect(b);
        for i in 0..5u32 {
            assert!(
                dm_confirmed(&mut net, a, &kb, DEFAULT_EPOCH + 100 + i, &format!("m{i}")),
                "message {i} not ACKed while b's app was away"
            );
        }
        // The app comes back; without syncing, the node prompts with MSG_WAITING.
        net.connect(b);
        net.take(b);
        assert!(
            net.wait_for(b, PUSH_CODE_MSG_WAITING, 15_000).is_some(),
            "no MSG_WAITING after reconnect with 5 queued"
        );
        let msgs = net.sync_all(b, 20);
        let texts: Vec<String> = msgs.iter().filter_map(|m| dm_text(m)).collect();
        assert_eq!(texts, ["m0", "m1", "m2", "m3", "m4"]);
        let ts: Vec<u32> = msgs
            .iter()
            .filter_map(|m| ContactMsg::decode(m).map(|m| m.timestamp))
            .collect();
        assert!(ts.windows(2).all(|w| w[0] < w[1]), "{ts:?}");
    });
}

#[test]
fn unconfirmed_sync_survives_disconnect_and_is_redelivered() {
    big_stack(|| {
        let (mut net, a, b) = pair();
        let kb = net.key(b);
        for i in 0..3u32 {
            assert!(dm_confirmed(
                &mut net,
                a,
                &kb,
                DEFAULT_EPOCH + 100 + i,
                &format!("x{i}")
            ));
        }
        // Peek the first one, then lose the link before asking for the next.
        let first = net
            .request(b, &[meshcore::companion::CMD_SYNC_NEXT_MESSAGE])
            .expect("reply");
        assert_eq!(dm_text(&first).as_deref(), Some("x0"));
        net.disconnect(b);
        net.run(100);
        net.connect(b);
        let msgs = net.sync_all(b, 10);
        let texts: Vec<String> = msgs.iter().filter_map(|m| dm_text(m)).collect();
        assert_eq!(
            texts,
            ["x0", "x1", "x2"],
            "unconfirmed message lost or reordered"
        );
    });
}

/// 10 channel messages then 256 DMs arrive while the app is away: the queue holds 256, so the
/// channel messages go first and every DM stays. Then 4 more DMs push out the 4 oldest DMs.
#[test]
fn offline_queue_overflow_evicts_channel_messages_first_then_oldest() {
    big_stack(|| {
        let (mut net, a, b) = pair();
        let kb = net.key(b);
        net.disconnect(b);
        for i in 0..10u32 {
            channel_msg(&mut net, a, DEFAULT_EPOCH + 10 + i, &format!("ch{i}"));
        }
        let mut lost = Vec::new();
        for i in 0..260u32 {
            if !dm_confirmed(&mut net, a, &kb, DEFAULT_EPOCH + 1000 + i, &format!("d{i}")) {
                lost.push(i);
            }
        }
        assert!(lost.is_empty(), "DMs not ACKed on a clean link: {lost:?}");
        net.connect(b);
        let msgs = net.sync_all(b, 400);
        assert_eq!(msgs.len(), 256, "queue should hold exactly 256");
        let chans = msgs
            .iter()
            .filter(|m| ChannelMsg::decode(m).is_some())
            .count();
        assert_eq!(chans, 0, "channel messages should be evicted first");
        let texts: Vec<String> = msgs.iter().filter_map(|m| dm_text(m)).collect();
        let want: Vec<String> = (4..260).map(|i| format!("d{i}")).collect();
        assert_eq!(texts, want);
    });
}

fn contact_frame(seed: u32, name: &str) -> Vec<u8> {
    let mut s = [0u8; 32];
    s[..4].copy_from_slice(&seed.to_le_bytes());
    s[31] = 0x5A;
    let id = LocalIdentity::from_seed(&s);
    let mut nm = [0u8; 32];
    nm[..name.len()].copy_from_slice(name.as_bytes());
    let f = ContactFrame {
        code: CMD_ADD_UPDATE_CONTACT,
        pub_key: id.identity().pub_key,
        adv_type: 1,
        flags: 0,
        out_path_len: 0xFF,
        out_path: [0; 64],
        name: nm,
        last_advert_timestamp: DEFAULT_EPOCH,
        gps_lat: 0,
        gps_lon: 0,
        lastmod: DEFAULT_EPOCH + seed,
    };
    let mut b = [0u8; ContactFrame::LEN];
    let n = f.encode(&mut b).expect("encode");
    b[..n].to_vec()
}

/// Counts contacts with `CMD_GET_CONTACTS`: the CONTACTS_START count. The dump itself stalls
/// past the link queue (see `contact_dump_larger_than_link_queue_completes`), so the session is
/// reset with APP_START afterwards instead of waiting for END_OF_CONTACTS.
/// Turns the companion's v-contact off. These tests count the contact table, and the v-contact
/// (on by default) is a virtual extra entry of every dump.
fn vcontact_off(net: &mut Net, c: NodeId) {
    let mut f = vec![meshcore::companion::CMD_RUN_CLI_COMMAND];
    f.extend_from_slice(b"set v.contact off");
    net.request(c, &f).expect("reply");
    net.take(c);
}

fn count_contacts(net: &mut Net, c: NodeId) -> u32 {
    net.take(c);
    let r = net.request(c, &[CMD_GET_CONTACTS]).expect("reply");
    assert_eq!(r[0], RESP_CODE_CONTACTS_START);
    let start = ContactsStart::decode(&r).expect("decode").count;
    net.run(100);
    net.connect(c);
    net.take(c);
    start
}

/// The app asks for 70 contacts and keeps reading its link every 20 ms, as a TCP or BLE client
/// does. The link queues 32 frames, so the node has to come back for the rest by itself: the
/// companion's `next_deadline` must bring it back (LINK_RETRY_MS). Nothing else is going on
/// (lazy writes are flushed first), so no other wake-up hides the problem.
#[test]
fn contact_dump_larger_than_link_queue_completes() {
    big_stack(|| {
        let mut net = Net::new(53);
        let c = net.add("c", RoleKind::Companion, 1);
        net.connect(c);
        vcontact_off(&mut net, c);
        for i in 0..70u32 {
            let r = net
                .request(c, &contact_frame(i, &format!("n{i}")))
                .expect("reply");
            assert_eq!(r, [RESP_CODE_OK]);
        }
        net.run(10_000);
        net.take(c);
        net.sim.app_send(c, &[CMD_GET_CONTACTS]).expect("send");
        let mut got = Vec::new();
        for _ in 0..250 {
            got.extend(net.sim.app_recv(c));
            net.sim.run_for(20);
        }
        got.extend(net.sim.app_recv(c));
        let contacts = got.iter().filter(|f| f[0] == RESP_CODE_CONTACT).count();
        let ended = got.iter().any(|f| f[0] == RESP_CODE_END_OF_CONTACTS);
        assert_eq!(
            (contacts, ended),
            (70, true),
            "dump stalled after the link queue filled (5 s of draining)"
        );
    });
}

/// A fresh state directory for one test.
fn state_dir(name: &str) -> std::path::PathBuf {
    let d = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("qa_offline_{name}"));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn full_table_survives_reboot(mut net: Net) {
    let c = net.add("c", RoleKind::Companion, 1);
    net.connect(c);
    vcontact_off(&mut net, c);
    {
        let mut ok = 0;
        let mut full = 0;
        for i in 0..360u32 {
            let r = net
                .request(c, &contact_frame(i, &format!("n{i}")))
                .expect("reply");
            match r.as_slice() {
                [RESP_CODE_OK] => ok += 1,
                [RESP_CODE_ERR, ERR_CODE_TABLE_FULL] => full += 1,
                other => panic!("unexpected reply {other:02x?}"),
            }
        }
        assert_eq!((ok, full), (350, 10), "350 real contacts, then TABLE_FULL");
        assert_eq!(count_contacts(&mut net, c), 350);
        // Lazy write, then reboot: every contact is back.
        net.run(10_000);
        let fails: Vec<String> = net
            .sim
            .take_messages()
            .into_iter()
            .filter(|m| m.contains("fail"))
            .collect();
        assert!(fails.is_empty(), "{fails:?}");
        net.sim.reboot(c).expect("reboot");
        net.connect(c);
        assert_eq!(
            count_contacts(&mut net, c),
            350,
            "contacts lost across reboot"
        );
    }
}

#[test]
fn contact_table_fills_at_350_reports_full_and_survives_reboot() {
    big_stack(|| {
        full_table_survives_reboot(Net::with_config(SimConfig {
            seed: 51,
            state_dir: Some(state_dir("full_table")),
            ..SimConfig::default()
        }));
    });
}

/// The same on the simulator's default RAM volume: its 6144-byte files hold 40 contact records,
/// so saving the table fails ("no space left") and 310 contacts are gone after a reboot.
#[test]
fn default_ram_volume_keeps_a_full_contact_table_across_reboot() {
    big_stack(|| full_table_survives_reboot(Net::new(51)));
}

/// A full backup from the MeshCore app restores. The app exports the v-contact as an ordinary
/// contact and stops a restore at the first refusal, so a full node's backup carries one entry
/// more than the table holds: the v-contact of the node it was taken on. Restored onto another
/// node (or after a key change) that entry is a foreign key. With the table full it is accepted
/// without being stored; while there is room it is stored like any contact.
#[test]
fn full_backup_with_a_foreign_vcontact_restores() {
    big_stack(|| {
        let mut net = Net::new(54);
        let c = net.add("c", RoleKind::Companion, 1);
        net.connect(c);
        assert_eq!(count_contacts(&mut net, c), 1, "only the v-contact");
        // While there is room, a "v..." contact is an ordinary contact.
        let r = net
            .request(c, &contact_frame(1000, "vEarly"))
            .expect("reply");
        assert_eq!(r, [RESP_CODE_OK]);
        for i in 0..349u32 {
            let r = net
                .request(c, &contact_frame(i, &format!("n{i}")))
                .expect("reply");
            assert_eq!(r, [RESP_CODE_OK], "contact {i} refused");
        }
        assert_eq!(
            count_contacts(&mut net, c),
            351,
            "350 contacts and the v-contact"
        );
        // The backup's last entry: another node's v-contact.
        let r = net
            .request(c, &contact_frame(2000, "vOther"))
            .expect("reply");
        assert_eq!(
            r,
            [RESP_CODE_OK],
            "foreign v-contact refused on a full table"
        );
        assert_eq!(count_contacts(&mut net, c), 351, "it was not stored");
        // Any other new contact is still refused.
        let r = net.request(c, &contact_frame(2001, "x")).expect("reply");
        assert_eq!(r, [RESP_CODE_ERR, ERR_CODE_TABLE_FULL]);
        // With overwrite-oldest on, it still does not push out a real contact.
        let r = net.request(c, &[CMD_SET_AUTOADD_CONFIG, 1]).expect("reply");
        assert_eq!(r, [RESP_CODE_OK]);
        net.take(c);
        let r = net
            .request(c, &contact_frame(2002, "vThird"))
            .expect("reply");
        assert_eq!(r, [RESP_CODE_OK]);
        assert!(net.take_code(c, PUSH_CODE_CONTACT_DELETED).is_none());
        assert_eq!(count_contacts(&mut net, c), 351);
    });
}

#[test]
fn advert_when_table_full_pushes_contacts_full_or_overwrites_when_enabled() {
    big_stack(|| {
        let mut net = Net::new(52);
        let c = net.add("c", RoleKind::Companion, 1);
        let other = net.add("other", RoleKind::Companion, 2);
        net.link(c, other, good());
        net.connect(c);
        vcontact_off(&mut net, c);
        net.connect(other);
        for i in 0..350u32 {
            let r = net
                .request(c, &contact_frame(i, &format!("n{i}")))
                .expect("reply");
            assert_eq!(r, [RESP_CODE_OK]);
        }
        net.take(c);
        net.advert(other, false);
        net.run(5000);
        assert!(
            net.take_code(c, PUSH_CODE_CONTACTS_FULL).is_some(),
            "no CONTACTS_FULL push: {:02x?}",
            qa_support::codes(&net.inbox[c])
        );
        // With overwrite-oldest on, the next advert replaces the oldest contact.
        let r = net.request(c, &[CMD_SET_AUTOADD_CONFIG, 1]).expect("reply");
        assert_eq!(r, [RESP_CODE_OK]);
        net.run(2000);
        net.advert(other, false);
        net.run(5000);
        let del = net
            .take_code(c, PUSH_CODE_CONTACT_DELETED)
            .expect("CONTACT_DELETED when overwriting");
        // Oldest lastmod is seed 0.
        let k0 = contact_frame(0, "n0");
        assert_eq!(&del[1..33], &k0[1..33]);
        assert_eq!(count_contacts(&mut net, c), 350);
    });
}

/// The app sends 33 quick commands without reading, so 32 replies fill the link and the 33rd is
/// held by the node. The app then reads everything and keeps reading every 20 ms; nothing else
/// happens on the node. The held reply must arrive (the node must come back on its own once
/// the link has room).
#[test]
fn reply_held_for_a_full_link_is_delivered_after_the_app_reads() {
    big_stack(|| {
        let mut net = Net::new(54);
        let c = net.add("c", RoleKind::Companion, 1);
        net.connect(c);
        net.run(10_000);
        net.take(c);
        for _ in 0..33 {
            net.sim
                .app_send(c, &[meshcore::companion::CMD_GET_DEVICE_TIME])
                .expect("send");
        }
        let mut got = Vec::new();
        for _ in 0..50 {
            got.extend(net.sim.app_recv(c));
            net.sim.run_for(20);
        }
        got.extend(net.sim.app_recv(c));
        let replies = got
            .iter()
            .filter(|f| f[0] == meshcore::companion::RESP_CODE_CURR_TIME)
            .count();
        assert_eq!(replies, 33, "held reply never delivered (1 s of reading)");
    });
}

/// A contact added just before an app-requested reboot (inside the 5 s lazy-write window) is
/// flushed before the node restarts.
#[test]
fn app_reboot_flushes_a_just_added_contact() {
    big_stack(|| {
        let mut net = Net::new(55);
        let c = net.add("c", RoleKind::Companion, 1);
        net.connect(c);
        vcontact_off(&mut net, c);
        net.run(1000);
        let r = net.request(c, &contact_frame(7, "fresh")).expect("reply");
        assert_eq!(r, [RESP_CODE_OK]);
        let mut f = vec![meshcore::companion::CMD_REBOOT];
        f.extend_from_slice(b"reboot");
        assert_eq!(net.request(c, &f).expect("reply"), [RESP_CODE_OK]);
        let boots = net.sim.boot_count(c);
        net.run(3000);
        assert_eq!(net.sim.boot_count(c), boots + 1, "no reboot");
        net.connect(c);
        assert_eq!(
            count_contacts(&mut net, c),
            1,
            "lazy contact write lost on reboot"
        );
    });
}

/// One message arrives while the app is connected but never syncs: the node prompts at once and
/// then re-prompts on its watchdog (about every 5 s), without flooding the link.
#[test]
fn msg_waiting_is_reprompted_while_the_app_does_not_sync() {
    big_stack(|| {
        let (mut net, a, b) = pair();
        let kb = net.key(b);
        net.run(5000);
        net.take(b);
        assert!(dm_confirmed(&mut net, a, &kb, DEFAULT_EPOCH + 9, "ping"));
        net.run(30_000);
        let n = net.take_all(b, PUSH_CODE_MSG_WAITING).len();
        assert!((4..=10).contains(&n), "{n} MSG_WAITING pushes in ~30 s");
        assert_eq!(net.sync_all(b, 5).len(), 1);
        net.take(b);
        net.run(15_000);
        assert!(
            net.take_all(b, PUSH_CODE_MSG_WAITING).is_empty(),
            "prompted with an empty queue"
        );
    });
}
