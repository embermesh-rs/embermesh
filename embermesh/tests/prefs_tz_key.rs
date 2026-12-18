//! A build without the on-device UI (feature `ui-tap`) ignores the screen-only prefs keys
//! `zc.tzn` (the named time zone) and `zc.ovf`: a file that has them loads, and the node writes
//! the file back without them, byte for byte as if they had never been there.
//!
//! This is an integration test because the library only builds its test-time fields for its own
//! unit tests: here it is built as the firmware builds it. A workspace test run turns `ui-tap` on
//! (through `em-app`), so run it alone: `cargo test -p embermesh --test prefs_tz_key`.
#![cfg(not(feature = "ui-tap"))]

use embermesh::prefs::json::{PREFS_JSON_MAX, companion_from_json, companion_to_json};
use embermesh::prefs::{BuildDefaults, NodePrefs};
use meshcore::config::SliceWriter;

fn save(p: &NodePrefs) -> Vec<u8> {
    let mut buf = [0u8; PREFS_JSON_MAX];
    let mut w = SliceWriter::new(&mut buf);
    companion_to_json(p, &mut w).expect("fits");
    w.as_bytes().to_vec()
}

#[test]
fn a_build_without_the_ui_ignores_the_time_zone_key() {
    let build = BuildDefaults::default();
    let plain = save(&NodePrefs::companion(&build));
    let text = String::from_utf8(plain.clone()).expect("text");
    assert!(!text.contains("tzn") && !text.contains("ovf"));
    // The same file with the screen's keys added at the end of `zc`.
    let with = text.replacen("zc:{", "zc:{tzn:6,ovf:1,", 1);
    assert!(with.contains("tzn:6") && with != text, "{text}");
    let mut p = NodePrefs::companion(&build);
    companion_from_json(&mut p, with.as_bytes(), &build).expect("loads");
    assert_eq!(save(&p), plain, "the keys are neither kept nor written");
}
