//! The twin guard in the repeater: a damaged copy of a forwarded flood is not forwarded, and
//! the `twin.guard` CLI.

use super::*;

/// A flood `TXT_MSG` of 24 payload bytes; `n` makes the message distinct.
fn flood_txt(n: u8) -> Vec<u8> {
    let mut body = vec![0x31, 0x32];
    body.extend((0..22u8).map(|i| i.wrapping_mul(11).wrapping_add(n)));
    build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_TXT_MSG, None, &[], &body)
}

/// The same frame with its last payload byte damaged in two bits.
fn damaged(frame: &[u8]) -> Vec<u8> {
    let mut f = frame.to_vec();
    *f.last_mut().unwrap() ^= 0x30;
    f
}

/// Injects `frame` and returns whether the node forwarded it.
fn offer(w: &mut World, frame: &[u8]) -> bool {
    let t = w.t;
    w.inject(0, frame);
    w.run(800);
    w.frames_from(0, t)
        .iter()
        .any(|a| World::type_of(&a.2) == World::type_of(frame))
}

fn say(w: &mut World, line: &str) -> std::string::String {
    let out = console(w, 0, line);
    let at = out.find("  -> ").map_or(out.len(), |i| i + 5);
    std::string::ToString::to_string(out[at..].trim_end())
}

fn world() -> World {
    let mut w = World::new(vec![Node::new(1)]);
    w.run(2);
    w
}

/// Forwards `frame`, then hears it again from a neighbour: the forward has support 2.
fn forward_heard_twice(w: &mut World, frame: &[u8]) {
    assert!(offer(w, frame));
    assert!(!offer(w, frame), "a duplicate is not forwarded");
}

#[test]
fn a_damaged_copy_of_a_forward_heard_twice_is_not_forwarded() {
    let mut w = world();
    let a = flood_txt(1);
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 0 refused");
    forward_heard_twice(&mut w, &a);
    assert!(!offer(&mut w, &damaged(&a)));
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 1 refused");
    // An unrelated message still goes.
    assert!(offer(&mut w, &flood_txt(2)));
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 1 refused");
}

#[test]
fn a_forward_heard_once_has_no_twins() {
    let mut w = world();
    let a = flood_txt(1);
    assert!(offer(&mut w, &a));
    // Our own copy may have been the damaged one: the genuine one must pass.
    assert!(offer(&mut w, &damaged(&a)));
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 0 refused");
}

#[test]
fn a_twin_after_the_window_is_forwarded() {
    let mut w = world();
    let a = flood_txt(1);
    forward_heard_twice(&mut w, &a);
    w.t += 60_000;
    assert!(offer(&mut w, &damaged(&a)));
}

#[test]
fn off_forwards_twins_and_default_turns_it_on() {
    let mut w = world();
    let a = flood_txt(1);
    forward_heard_twice(&mut w, &a);
    assert_eq!(say(&mut w, "set twin.guard off"), "OK");
    assert_eq!(w.nodes[0].role.prefs().twin_guard, 0);
    assert!(w.fx.iter().any(|(_, f)| f.save.contains(SaveMask::PREFS)));
    assert_eq!(say(&mut w, "get twin.guard"), "> off, 0 refused");
    // Off takes no notes: the guard has nothing to go by once it is on again.
    assert!(offer(&mut w, &damaged(&a)));
    assert_eq!(say(&mut w, "set twin.guard default"), "OK");
    assert_eq!(w.nodes[0].role.prefs().twin_guard, 1);
    assert_eq!(say(&mut w, "set twin.guard 0"), "OK");
    assert_eq!(say(&mut w, "set twin.guard 1"), "OK");
    assert_eq!(
        say(&mut w, "set twin.guard maybe"),
        "Error: must be on, off or default"
    );
    assert_eq!(w.nodes[0].role.prefs().twin_guard, 1);
}

#[test]
fn clear_stats_resets_the_refused_count() {
    let mut w = world();
    let a = flood_txt(1);
    forward_heard_twice(&mut w, &a);
    assert!(!offer(&mut w, &damaged(&a)));
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 1 refused");
    assert_eq!(say(&mut w, "clear stats"), "(OK - stats reset)");
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 0 refused");
}
