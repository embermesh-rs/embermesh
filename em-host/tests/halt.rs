//! Halt handling: reboot, power-off and erase rebuild or remove the node.

mod common;

use common::*;
use em_host::probe::NOTE_PATH;
use em_host::{DirStorage, NodeSpec, NodeStorage, RoleKind, Sim, SimConfig};

#[test]
fn reboot_rebuilds_the_node_from_its_storage_after_two_seconds() {
    let (mut sim, ids) = probes(SimConfig::default(), &["p"]);
    let p = ids[0];
    assert_eq!(sim.probe(p).unwrap().boots(), 1);
    sim.cli(p, "save remembered").unwrap();
    sim.run_for(10);
    assert_eq!(
        sim.read_file(p, NOTE_PATH).as_deref(),
        Some(&b"remembered"[..])
    );
    sim.cli(p, "reboot").unwrap();
    assert!(sim.console_output(p).contains("rebooting"));

    sim.run_for(1990);
    assert_eq!(sim.boot_count(p), 1, "the halt waits REBOOT_DELAY_MS");
    sim.run_for(20);
    assert_eq!(sim.boot_count(p), 2);
    let probe = sim.probe(p).unwrap();
    assert_eq!(probe.boots(), 2, "counter read back from the volume");
    assert_eq!(probe.note(), "remembered");
    sim.cli(p, "note").unwrap();
    assert!(sim.console_output(p).contains("note=remembered"));
    let msgs = sim.take_messages().join("\n");
    assert!(msgs.contains("rebooting"), "{msgs}");
}

#[test]
fn power_off_removes_the_node_from_the_air() {
    let (mut sim, ids) = probes(SimConfig::default(), &["a", "b"]);
    let (a, b) = (ids[0], ids[1]);
    sim.link(a, b, good()).unwrap();
    sim.cli(b, "poweroff").unwrap();
    sim.run_for(2100);
    assert!(!sim.is_on(b));
    assert!(sim.probe(b).is_none());
    assert!(sim.probe_send(b, &[1]).is_err());
    assert!(sim.cli(b, "boots").is_err());
    sim.probe_send(a, &frame(1, 10)).unwrap();
    sim.run_for(3000);
    assert!(sim.air_log()[0].heard.is_empty(), "nobody left to hear it");
    assert!(sim.is_on(a));
}

#[test]
fn erase_formats_before_the_rebuild() {
    let (mut sim, ids) = probes(SimConfig::default(), &["p"]);
    let p = ids[0];
    sim.cli(p, "save keep").unwrap();
    sim.run_for(5);
    sim.cli(p, "erase").unwrap();
    sim.run_for(2100);
    assert_eq!(sim.boot_count(p), 2);
    assert_eq!(sim.probe(p).unwrap().note(), "");
    assert_eq!(
        sim.probe(p).unwrap().boots(),
        1,
        "the counter went with the volume"
    );
    assert!(sim.read_file(p, NOTE_PATH).is_none());
}

#[test]
fn reboot_api_and_wall_clock_reseed() {
    let (mut sim, ids) = probes(SimConfig::default(), &["p"]);
    sim.run_for(5000);
    sim.reboot(ids[0]).unwrap();
    assert_eq!(sim.boot_count(ids[0]), 2);
    assert!(sim.reboot(99).is_err());
}

#[test]
fn state_dir_survives_a_new_sim() {
    let dir = std::env::temp_dir().join(format!("em-host-halt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for expect in 1..=2u32 {
        let mut sim = Sim::new(SimConfig::default());
        let storage = NodeStorage::Dir(DirStorage::new(dir.join("p")).unwrap());
        let p = sim
            .add_node(NodeSpec::new("p", RoleKind::Probe).storage(storage))
            .unwrap();
        assert_eq!(sim.probe(p).unwrap().boots(), expect);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn duplicate_names_and_unknown_nodes_are_errors() {
    let (mut sim, _) = probes(SimConfig::default(), &["p"]);
    assert!(sim.add_node(NodeSpec::new("p", RoleKind::Probe)).is_err());
    assert!(sim.cli(7, "x").is_err());
    assert!(sim.link(0, 9, good()).is_err());
}

#[test]
fn reboot_in_the_middle_of_a_transmission_leaves_no_stray_outcome() {
    let (mut sim, ids) = probes(SimConfig::default(), &["a", "b"]);
    let (a, b) = (ids[0], ids[1]);
    sim.link(a, b, good()).unwrap();
    sim.probe_send(a, &frame(1, 40)).unwrap();
    sim.run_for(10);
    sim.reboot(a).unwrap();
    // The new boot can transmit at once (no Busy) and sees only its own outcomes.
    assert!(!sim.medium().borrow().air_log().is_empty());
    sim.run_for(5000);
    assert!(
        sim.probe(a).unwrap().take_outcomes().is_empty(),
        "no stray Sent"
    );
    sim.probe_send(a, &frame(2, 5)).unwrap();
    sim.run_for(5000);
    let out = sim.probe(a).unwrap().take_outcomes();
    assert_eq!(out.len(), 1);
    assert!(matches!(out[0].1, meshcore::radio::TxOutcome::Sent { .. }));
    // The frame already on air still reached the listener.
    let heard = sim.probe(b).unwrap().take_heard();
    assert!(heard.iter().any(|h| h.bytes == frame(1, 40)));
}

#[test]
fn rebooting_a_powered_off_node_restores_its_radio() {
    let (mut sim, ids) = probes(SimConfig::default(), &["a", "b"]);
    let (a, b) = (ids[0], ids[1]);
    sim.link(a, b, good()).unwrap();
    sim.cli(b, "poweroff").unwrap();
    sim.run_for(2100);
    assert!(!sim.is_on(b));
    sim.reboot(b).unwrap();
    assert!(sim.is_on(b));
    sim.probe_send(a, &frame(3, 10)).unwrap();
    sim.run_for(5000);
    assert_eq!(
        sim.probe(b).unwrap().take_heard().len(),
        1,
        "the radio hears again"
    );
}

#[test]
fn reboot_bounces_the_app_link() {
    use embermesh::link::LinkEvent::{Connected, Disconnected};
    let (mut sim, ids) = probes(SimConfig::default(), &["p"]);
    let p = ids[0];
    // No client: nothing to bounce.
    sim.reboot(p).unwrap();
    assert!(sim.link_events(p).is_empty());
    sim.app_send(p, &[1, 2, 3]).unwrap();
    assert_eq!(sim.link_events(p), vec![Connected]);
    // A reboot through the API and one through the CLI both drop and restore the link.
    sim.reboot(p).unwrap();
    assert_eq!(sim.link_events(p), vec![Connected, Disconnected, Connected]);
    sim.cli(p, "reboot").unwrap();
    sim.run_for(2100);
    assert_eq!(sim.boot_count(p), 4);
    let ev = sim.link_events(p);
    assert_eq!(&ev[ev.len() - 2..], &[Disconnected, Connected]);
}
