//! Runs the scenario files in `scenarios/p5/`: `<name>.topo`, `<name>.script` and `<name>.expect`
//! (lines `msg ~ <text>` for the host messages, `console <node> ~ <text>` for a node's console).
//! These cover the topology and script formats, including the P5 verbs `console_bytes`,
//! `kiss_send`, `kiss_recv` and `set_battery_mv`; the asserting scenarios R1-R8, S1-S6 and K1-K5
//! are in `p5_room.rs`, `p5_sensor.rs` and `p5_kiss.rs`.

mod p5_support;

use std::fs;
use std::path::PathBuf;

use em_host::script::{parse_script, parse_topology};
use em_host::{Sim, SimConfig};
use p5_support::big_stack;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scenarios/p5")
}

fn run(name: &str) {
    let read = |ext: &str| {
        fs::read_to_string(dir().join(format!("{name}.{ext}")))
            .unwrap_or_else(|e| panic!("{name}.{ext}: {e}"))
    };
    let topo = parse_topology(&read("topo")).expect("topology");
    let script = parse_script(&read("script")).expect("script");
    let last = script.last().map_or(0, |i| i.at_ms);
    let mut sim = Sim::from_topology(SimConfig::default(), &topo).expect("sim");
    sim.schedule(script);
    let mut messages = sim.take_messages();
    let mut consoles: Vec<(String, String)> = Vec::new();
    // Step in slices so each console is read as it speaks (reading it also clears it).
    let end = last + 2_000;
    while sim.now_ms() < end {
        sim.run_for(500);
        messages.extend(sim.take_messages());
        for (i, n) in topo.nodes.iter().enumerate() {
            // A KISS node's console is a raw byte stream that `:kiss_recv` consumes.
            if n.role == em_host::RoleKind::Kiss {
                continue;
            }
            let out = sim.console_output(i);
            if !out.is_empty() {
                consoles.push((n.name.clone(), out));
            }
        }
    }
    assert!(
        !messages.iter().any(|m| m.starts_with("error:")),
        "{name}: {messages:?}"
    );
    for line in read("expect")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        if let Some(want) = line.strip_prefix("msg ~ ") {
            assert!(
                messages.iter().any(|m| m.contains(want)),
                "{name}: no message with '{want}': {messages:?}"
            );
        } else if let Some(rest) = line.strip_prefix("console ") {
            let (node, want) = rest.split_once(" ~ ").expect("console <node> ~ <text>");
            assert!(
                consoles.iter().any(|(n, o)| n == node && o.contains(want)),
                "{name}: console of {node} has no '{want}': {consoles:?}"
            );
        } else {
            panic!("{name}.expect: bad line '{line}'");
        }
    }
}

#[test]
fn room_scenario_file() {
    big_stack(|| run("room"));
}

#[test]
fn sensor_scenario_file() {
    big_stack(|| run("sensor"));
}

#[test]
fn kiss_scenario_file() {
    big_stack(|| run("kiss"));
}
