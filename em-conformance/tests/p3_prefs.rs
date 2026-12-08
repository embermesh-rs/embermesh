//! `embermesh::prefs::json` against `vectors/prefs.json` (ZephCore `helpers/PrefsJson.cpp` on the
//! host, nRF52 build defaults = `BuildDefaults::default()`). Byte-for-byte comparison of the saved
//! text; for loads also the load result.
//!
//! Run: `cargo test -p em-conformance --test p3_prefs -- --nocapture`

use std::path::PathBuf;

use embermesh::prefs::json::{
    ServerJson, companion_from_json, companion_to_json, server_from_json, server_to_json,
};
use embermesh::prefs::{BuildDefaults, NodePrefs};
use serde_json::Value;

/// Deliberate divergences: `(case id, reason)`.
const ALLOW: &[(&str, &str)] = &[
    (
        "prefs/load/repeater/srv-backoff",
        "integer loads use 32-bit `long` atol (ARM); the host oracle's 64-bit atol loads u32 4294967295",
    ),
    (
        "prefs/load/room/srv-backoff",
        "integer loads use 32-bit `long` atol (ARM); the host oracle's 64-bit atol loads u32 4294967295",
    ),
    (
        "prefs/load/companion/tz-bad",
        "a tz_offset in range loads as written (0.3), as MeshCore 1.19; ZephCore rounds it to the \
         quarter hour (0.25). docs/differences.md, companion `set tz.offset`",
    ),
];

/// `ro_pass:""` as ZephCore 1.19.0 / MeshCore 1.19 write it (always, right after `guest`).
const RO_PASS_EMPTY: &str = "ro_pass:\"\",";

/// The oracle text with an empty `ro_pass` removed when EmberMesh's text has no `ro_pass` key.
/// Deliberate difference (docs/differences.md, Prefs file: `ro_pass` is written only when set, so a
/// node without a read-only password keeps ZephCore 1.18's bytes). Nothing else is normalized: a
/// non-empty `ro_pass`, or any other byte, still has to match.
fn without_empty_ro_pass(oracle: &str, ours: &str) -> String {
    if ours.contains("ro_pass:") {
        oracle.to_string()
    } else {
        oracle.replacen(RO_PASS_EMPTY, "", 1)
    }
}

/// Integer tokens of an input text.
fn int_tokens(t: &str) -> Vec<i128> {
    t.split([',', '{', '}', ':'])
        .filter_map(|x| x.parse::<i128>().ok())
        .collect()
}

fn load(name: &str) -> Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../ember-meshcore/vectors")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Role defaults, optional load, save: `(load_ok, text)`.
fn run(role: &str, input: Option<&[u8]>) -> (bool, Vec<u8>) {
    let build = BuildDefaults::default();
    let mut p = match role {
        "companion" => NodePrefs::companion(&build),
        "repeater" => NodePrefs::repeater(&build),
        "room" => NodePrefs::room(&build),
        r => panic!("role {r}"),
    };
    let comp = role == "companion";
    let ok = input.is_none_or(|t| {
        if comp {
            companion_from_json(&mut p, t, &build).is_ok()
        } else {
            server_from_json(&mut p, t, &build).is_ok()
        }
    });
    let mut out: heapless::Vec<u8, 8192> = heapless::Vec::new();
    if comp {
        companion_to_json(&p, &mut out).unwrap();
    } else {
        server_to_json(&p, &mut out, ServerJson { bridge: false }).unwrap();
    }
    (ok, out.to_vec())
}

#[test]
fn prefs_vectors() {
    let doc = load("prefs.json");
    let cases = doc["cases"].as_array().unwrap();
    let mut fails = vec![];
    let mut allowed: Vec<String> = vec![];
    for c in cases {
        let id = c["id"].as_str().unwrap();
        let n_before = fails.len();
        let i = &c["input"];
        let e = &c["expect"];
        let role = i["role"].as_str().unwrap();
        let input = i.get("text").map(|t| unhex(t.as_str().unwrap()));
        let (ok, text) = run(role, input.as_deref());
        let want = unhex(e["text"].as_str().unwrap());
        let want = if role == "companion" {
            want
        } else {
            without_empty_ro_pass(&lossy(&want), &lossy(&text)).into_bytes()
        };
        if let Some(lo) = e.get("load_ok")
            && lo.as_bool().unwrap() != ok
        {
            fails.push(format!(
                "FAIL {id} [load_ok]\n    input:    {}\n    expected: {lo}\n    actual:   {ok}",
                lossy(input.as_deref().unwrap_or_default())
            ));
        }
        if want != text {
            let at = want
                .iter()
                .zip(&text)
                .position(|(a, b)| a != b)
                .unwrap_or(want.len().min(text.len()));
            let lo = at.saturating_sub(40);
            fails.push(format!(
                "FAIL {id} [text] first difference at byte {at}\n    input:    {}\n    expected: ...{}\n    actual:   ...{}",
                lossy(input.as_deref().unwrap_or_default()),
                lossy(&want[lo..(at + 60).min(want.len())]),
                lossy(&text[lo..(at + 60).min(text.len())]),
            ));
        }
        if fails.len() > n_before && ALLOW.iter().any(|(a, _)| *a == id) {
            fails.truncate(n_before);
            allowed.push(id.to_string());
        }
    }
    for (a, why) in ALLOW {
        assert!(allowed.iter().any(|x| x == a), "stale allow-list entry {a}");
        println!("   allow-listed {a}: {why}");
    }
    println!(
        "== prefs: cases {}, pass {}, allow-listed {}, FAILED {}",
        cases.len(),
        cases.len() - allowed.len() - fails.len(),
        allowed.len(),
        fails.len()
    );
    for f in &fails {
        println!("{f}");
    }
    assert!(fails.is_empty(), "{} prefs divergences", fails.len());
}

/// Re-proves each allow-list reason from the data. For the `atol` entries: the input holds an
/// integer above `i32::MAX` (where a 32-bit and a 64-bit `long` atol differ) and the oracle text
/// carries it unsaturated. For the time zone entry: the input holds an offset that is not a
/// whole quarter hour and the oracle text has it rounded.
#[test]
fn allow_list_rationales_hold() {
    let doc = load("prefs.json");
    // The `ro_pass` normalization: ZephCore 1.19.0 writes `ro_pass:""` right after `guest` in
    // the repeater and room defaults, EmberMesh (nothing set) writes no such key.
    for id in ["prefs/default/repeater", "prefs/default/room"] {
        let c = doc["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap();
        let out = String::from_utf8(unhex(c["expect"]["text"].as_str().unwrap())).unwrap();
        assert!(
            out.contains(",guest:\"\",ro_pass:\"\",owner:"),
            "{id}: oracle ro_pass"
        );
        let (_, ours) = run(id.rsplit('/').next().unwrap(), None);
        let ours = String::from_utf8(ours).unwrap();
        assert!(
            !ours.contains("ro_pass"),
            "{id}: EmberMesh omits an empty ro_pass"
        );
        assert_eq!(without_empty_ro_pass(&out, &ours), ours, "{id}");
    }
    for (id, _) in ALLOW {
        let c = doc["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == *id)
            .unwrap();
        let input = String::from_utf8(unhex(c["input"]["text"].as_str().unwrap())).unwrap();
        if *id == "prefs/load/companion/tz-bad" {
            let out = String::from_utf8(unhex(c["expect"]["text"].as_str().unwrap())).unwrap();
            assert!(input.contains("comp:{tz_offset:0.3}"), "{id}: input");
            assert!(out.contains("tz_offset:0.2500"), "{id}: oracle rounds");
            continue;
        }
        let big: Vec<i128> = int_tokens(&input)
            .into_iter()
            .filter(|&n| n > i128::from(i32::MAX))
            .collect();
        assert!(!big.is_empty(), "{id}: no integer above i32::MAX");
        let out = String::from_utf8(unhex(c["expect"]["text"].as_str().unwrap())).unwrap();
        assert!(
            big.iter().any(|n| out.contains(&n.to_string())),
            "{id}: oracle output does not carry the >i32 value"
        );
    }
}
