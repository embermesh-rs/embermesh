//! `adv_blobs` through the driver: a contact's last advert is kept in flash, so
//! share and export keep working after a reboot, on a RAM volume and on a directory volume.

pub mod qa_support;

use em_host::{DirStorage, LinkParams, NodeSpec, NodeStorage, RoleKind, SimConfig};
use meshcore::companion::{
    CMD_EXPORT_CONTACT, CMD_SHARE_CONTACT, ERR_CODE_NOT_FOUND, RESP_CODE_ERR,
    RESP_CODE_EXPORT_CONTACT, RESP_CODE_OK,
};
use meshcore::consts::PAYLOAD_TYPE_ADVERT;
use qa_support::{Net, big_stack, exchange_adverts, ptype, sent_by};

const BLOB_REC: usize = 180;

fn key_cmd(op: u8, key: &[u8; 32]) -> Vec<u8> {
    let mut f = vec![op];
    f.extend_from_slice(key);
    f
}

/// Sends a command whose reply comes a step later (the advert is read from flash first) and
/// returns that reply.
fn ask(net: &mut Net, node: usize, frame: &[u8]) -> Option<Vec<u8>> {
    net.send(node, frame);
    net.run(100);
    let i = net.inbox[node]
        .iter()
        .position(|f| f.first().is_some_and(|&c| c < 0x80))?;
    Some(net.inbox[node].remove(i))
}

/// The slot of the file holding `key`, as (timestamp, advert bytes).
fn slot_of(file: &[u8], key: &[u8; 32]) -> Option<(u32, Vec<u8>)> {
    file.as_chunks::<BLOB_REC>().0.iter().find_map(|r| {
        let len = usize::from(r[11]);
        (r[4..11] == key[..7] && len != 0).then(|| {
            (
                u32::from_le_bytes([r[0], r[1], r[2], r[3]]),
                r[12..12 + len].to_vec(),
            )
        })
    })
}

fn scenario(net: &mut Net, a: usize, b: usize) {
    net.link(a, b, LinkParams::default());
    net.connect(a);
    net.connect(b);
    exchange_adverts(net, &[a, b]);
    let kb = net.key(b);

    let before = ask(net, a, &key_cmd(CMD_EXPORT_CONTACT, &kb)).expect("export reply");
    assert_eq!(before[0], RESP_CODE_EXPORT_CONTACT);
    let file = net.sim.read_file(a, "/adv_blobs").expect("adv_blobs");
    assert_eq!(file.len(), 20 * BLOB_REC, "ZephCore's internal-volume size");
    // The export came from RAM: the advert is written to the file in a batch, later.
    assert!(slot_of(&file, &kb).is_none(), "not written yet");

    // The contact list is written lazily; run past the delay, then reboot.
    net.run(8_000);
    assert!(
        net.sim
            .read_file(a, "/contacts3.000")
            .is_some_and(|f| !f.is_empty())
    );
    net.disconnect(a);
    net.sim.reboot(a).expect("reboot");
    // The reboot wrote the batch: the advert is in the file, as ZephCore would have it.
    let file = net.sim.read_file(a, "/adv_blobs").expect("adv_blobs");
    assert_eq!(file.len(), 20 * BLOB_REC);
    let (ts, advert) = slot_of(&file, &kb).expect("b's advert is stored");
    assert!(ts >= em_host::sim::DEFAULT_EPOCH);
    assert_eq!(advert, &before[1..]);
    net.run(1_000);
    net.connect(a);

    assert_eq!(ask(net, a, &key_cmd(CMD_EXPORT_CONTACT, &kb)), Some(before));
    let air_before = sent_by(&net.air(), a, PAYLOAD_TYPE_ADVERT).len();
    assert_eq!(
        ask(net, a, &key_cmd(CMD_SHARE_CONTACT, &kb)),
        Some(vec![RESP_CODE_OK])
    );
    net.run(3_000);
    let shared = sent_by(&net.air(), a, PAYLOAD_TYPE_ADVERT);
    assert_eq!(shared.len(), air_before + 1, "the stored advert went out");
    assert_eq!(ptype(&shared[air_before].bytes), Some(PAYLOAD_TYPE_ADVERT));

    // An unknown contact is not found, as before.
    assert_eq!(
        ask(net, a, &key_cmd(CMD_SHARE_CONTACT, &[9; 32])),
        Some(vec![RESP_CODE_ERR, ERR_CODE_NOT_FOUND])
    );
}

#[test]
fn share_and_export_survive_a_reboot_on_a_ram_volume() {
    big_stack(|| {
        let mut net = Net::new(61);
        let a = net.add("a", RoleKind::Companion, 1);
        let b = net.add("b", RoleKind::Companion, 2);
        scenario(&mut net, a, b);
    });
}

#[test]
fn share_and_export_survive_a_reboot_on_a_directory_volume() {
    big_stack(|| {
        let dir = std::env::temp_dir().join(format!("em-host-blobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut net = Net::with_config(SimConfig {
            seed: 62,
            state_dir: Some(dir.clone()),
            ..SimConfig::default()
        });
        let a = net.add("a", RoleKind::Companion, 1);
        let b = net.add("b", RoleKind::Companion, 2);
        scenario(&mut net, a, b);
        // The slots are written in place: the file never changes size.
        assert_eq!(
            std::fs::metadata(dir.join("a").join("adv_blobs"))
                .ok()
                .map(|m| m.len()),
            Some(20 * BLOB_REC as u64)
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn a_migrated_file_keeps_its_slot_count() {
    big_stack(|| {
        let dir = std::env::temp_dir().join(format!("em-host-blobs-mig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let vol = DirStorage::in_state_dir(&dir, "a").expect("volume");
        // A ZephCore `/ext` file: 100 empty slots.
        std::fs::write(vol.root().join("adv_blobs"), vec![0u8; 100 * BLOB_REC]).unwrap();
        let mut net = Net::with_config(SimConfig {
            seed: 63,
            state_dir: Some(dir.clone()),
            ..SimConfig::default()
        });
        let a = net.add_spec(
            NodeSpec::new("a", RoleKind::Companion)
                .seed(1)
                .storage(NodeStorage::Dir(vol)),
        );
        let b = net.add("b", RoleKind::Companion, 2);
        net.link(a, b, LinkParams::default());
        net.connect(a);
        net.connect(b);
        exchange_adverts(&mut net, &[a, b]);
        // The batch is written 15 minutes after the first advert.
        net.run(15 * 60 * 1000);
        let file = net.sim.read_file(a, "/adv_blobs").expect("file");
        assert_eq!(file.len(), 100 * BLOB_REC, "the file's length decides");
        assert!(slot_of(&file, &net.key(b)).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    });
}
