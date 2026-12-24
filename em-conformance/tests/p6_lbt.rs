//! Listen-before-talk slot model: replays `vectors/lbt.json` (ZephCore's `mesh/LbtBackoff.h` and
//! `Dispatcher::formatLbtStatus`, compiled) against `embermesh::ext::lbt_backoff`.
//!
//! Run: `cargo test -p em-conformance --test p6_lbt`

use std::path::PathBuf;

use embermesh::ext::lbt_backoff::{format_lbt_status, lbt_backoff_delay_ms, lbt_backoff_slots};
use meshcore::dispatcher::LbtStats;
use serde_json::Value;

fn cases() -> Vec<Value> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../ember-meshcore/vectors/lbt.json");
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let doc: Value = serde_json::from_str(&text).unwrap();
    doc["cases"].as_array().unwrap().clone()
}

fn num(v: &Value) -> u32 {
    v.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or_else(|| panic!("not a u32: {v}"))
}

fn text(v: &Value) -> String {
    let h = v.as_str().unwrap();
    let bytes = (0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
        .collect();
    String::from_utf8(bytes).unwrap()
}

/// The whole reply text (the dispatcher's part, then the radio's), cut to `cap - 1` characters
/// as the C buffer cuts it. EmberMesh's CLI does that cut in its writer, which the
/// `cli/repeater/lbt-long` session checks.
fn status(i: &Value) -> String {
    let start = num(&i["busy_start"]);
    let streak_ms = if start == 0 {
        0
    } else {
        num(&i["now"]).wrapping_sub(start)
    };
    let stats = LbtStats {
        streak_ms,
        max_ms: streak_ms.max(num(&i["streak_max"])),
        refusals: u8::try_from(num(&i["refusals"])).unwrap(),
        forced: num(&i["forced"]),
    };
    let mut out = String::new();
    format_lbt_status(&stats, &mut out).unwrap();
    if !i["radio"].is_null() {
        out += &text(&i["radio"]);
    }
    let room = usize::try_from(i["cap"].as_i64().unwrap() - 1).unwrap_or(0);
    out.truncate(room);
    out
}

#[test]
fn lbt_vectors() {
    let (mut slots, mut delays, mut statuses) = (0, 0, 0);
    for c in cases() {
        let (id, i, e) = (&c["id"], &c["input"], &c["expect"]);
        match c["kind"].as_str().unwrap() {
            "lbt_slots" => {
                slots += 1;
                let est = f32::from_bits(num(&i["est_bits"]));
                assert_eq!(lbt_backoff_slots(Some(est)), num(&e["slots"]), "{id}");
            }
            "lbt_delay" => {
                delays += 1;
                let got =
                    lbt_backoff_delay_ms(num(&i["window_ms"]), num(&i["slot_ms"]), num(&i["rnd"]));
                assert_eq!(got, num(&e["ms"]), "{id}");
            }
            "lbt_status" => {
                statuses += 1;
                let got = status(i);
                assert_eq!(got, text(&e["text"]), "{id}");
                assert_eq!(got.len() as u64, e["ret"].as_u64().unwrap(), "{id}");
            }
            other => panic!("{id}: unknown kind {other}"),
        }
    }
    assert!(slots > 0 && delays > 0 && statuses > 0, "a kind is missing");
}
