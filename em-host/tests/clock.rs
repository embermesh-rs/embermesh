//! Clock wrap and offsets.

mod common;

use common::*;
use em_host::SimConfig;

#[test]
fn nodes_see_a_wrapped_clock_while_the_sim_keeps_counting() {
    let offset = u32::MAX - 100;
    let cfg = SimConfig {
        start_offset: offset,
        ..SimConfig::default()
    };
    let (mut sim, ids) = probes(cfg, &["a", "b"]);
    sim.link(ids[0], ids[1], good()).unwrap();
    assert_eq!(sim.clock().wrapped(), offset);

    sim.probe_send(ids[0], &frame(1, 20)).unwrap();
    sim.run_for(airtime(20) + 10);
    let heard = sim.probe(ids[1]).unwrap().take_heard();
    assert_eq!(heard.len(), 1);
    let want = offset.wrapping_add(airtime(20) as u32);
    assert_eq!(heard[0].at_ms, want);
    assert!(
        heard[0].at_ms < 1000,
        "wrapped past zero: {}",
        heard[0].at_ms
    );
    assert_eq!(sim.now_ms(), airtime(20) + 10);
    assert!(sim.clock().wrapped() < 1000);
}

#[test]
fn deadlines_work_across_the_wrap() {
    // A refused probe retries 50 ms later; start it just before the wrap.
    let cfg = SimConfig {
        start_offset: u32::MAX - 10,
        ..SimConfig::default()
    };
    let (mut sim, ids) = probes(cfg, &["a", "b"]);
    sim.link(ids[0], ids[1], good()).unwrap();
    sim.probe(ids[1]).unwrap().listen_first = false;
    sim.probe_send(ids[0], &frame(1, 40)).unwrap();
    sim.run_for(1);
    sim.probe_send(ids[1], &frame(2, 10)).unwrap();
    sim.run_for(10_000);
    let log = sim.air_log();
    assert_eq!(log.len(), 2);
    assert!(log[1].start_ms >= log[0].end_ms);
}

#[test]
fn default_epoch_seeds_wall_clocks() {
    let (sim, _) = probes(SimConfig::default(), &["a"]);
    assert_eq!(sim.config().epoch, em_host::sim::DEFAULT_EPOCH);
}
