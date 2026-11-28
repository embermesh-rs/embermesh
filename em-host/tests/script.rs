//! Topology and script files driving a run.

mod common;

use em_host::script::{parse_script, parse_topology};
use em_host::{Sim, SimConfig};

#[test]
fn topology_and_script_drive_a_run() {
    let topo = parse_topology(
        "node a probe seed=1\nnode b probe seed=2\nlink a b snr=6 rssi=-90 loss=0\n",
    )
    .unwrap();
    let mut sim = Sim::from_topology(SimConfig::default(), &topo).unwrap();
    let (a, b) = (sim.node_id("a").unwrap(), sim.node_id("b").unwrap());
    let script = parse_script(
        "@100 :time\n@200 a: save hi\n@300 :link a b loss=1\n@400 :nodes\n@500 :unlink a b\n@600 :reboot b\n",
    )
    .unwrap();
    sim.schedule(script);
    sim.run_for(99);
    assert!(sim.take_messages().iter().all(|m| !m.starts_with("t=")));
    sim.run_for(1);
    assert!(
        sim.take_messages()
            .iter()
            .any(|m| m.starts_with("t=100 ms"))
    );
    sim.run_for(600);
    assert_eq!(sim.probe(a).unwrap().note(), "hi");
    assert_eq!(sim.boot_count(b), 2);
    assert!(sim.medium().borrow().link(a, b).is_none());
    let msgs = sim.take_messages().join("\n");
    assert!(msgs.contains("0: a Probe on"), "{msgs}");
}

#[test]
fn script_errors_are_reported_not_fatal() {
    let (mut sim, _) = common::probes(SimConfig::default(), &["a"]);
    sim.schedule(parse_script("@5 ghost: ver\n@6 :reboot nobody\n").unwrap());
    sim.run_for(10);
    let m = sim.take_messages();
    assert_eq!(
        m.iter().filter(|l| l.starts_with("error:")).count(),
        2,
        "{m:?}"
    );
}

#[test]
fn from_topology_rejects_unknown_link_ends() {
    let mut t = parse_topology("node a probe\n").unwrap();
    t.links.push(em_host::script::LinkDecl {
        a: "a".into(),
        b: "zz".into(),
        params: em_host::LinkParams::default(),
        oneway: false,
    });
    assert!(Sim::from_topology(SimConfig::default(), &t).is_err());
}
