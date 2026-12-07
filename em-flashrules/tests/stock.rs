//! A manual check against real release files, outside the repository. It is ignored by default
//! and reads its inputs from the environment:
//!
//! ```sh
//! EM_FLASHRULES_STOCK=<file-or-dir>[:<file-or-dir>...] \
//!     cargo test -p em-flashrules --test stock -- --ignored --nocapture
//! ```
//!
//! It prints the verdict of each file on every board and asserts nothing about the files.

mod common;

use em_flashrules::{BOARDS, NodeFacts, check};
use std::path::PathBuf;

fn files() -> Vec<PathBuf> {
    let Some(list) = std::env::var_os("EM_FLASHRULES_STOCK") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for p in std::env::split_paths(&list) {
        if p.is_dir() {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&p)
                .map(|d| d.filter_map(|e| e.ok().map(|e| e.path())).collect())
                .unwrap_or_default();
            entries.sort();
            out.extend(entries.into_iter().filter(|e| e.is_file()));
        } else {
            out.push(p);
        }
    }
    out
}

#[test]
#[ignore = "reads release files named by EM_FLASHRULES_STOCK"]
fn stock_files() {
    for f in files() {
        let Ok(img) = std::fs::read(&f) else {
            println!("{}: unreadable", f.display());
            continue;
        };
        let name = f
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        println!("== {name} ({} bytes)", img.len());
        let t = common::table(&common::stock_rows());
        for b in BOARDS {
            let mut v = check(b, &img, &NodeFacts::default());
            let mut note = "";
            if v.needs_node_table {
                v = check(
                    b,
                    &img,
                    &NodeFacts {
                        esp_table: Some(&t),
                    },
                );
                note = " (over a stock default_8MB node table)";
            }
            // Accepted once the user gives the confirmations asked for.
            let verdict = if v.is_allowed(&v.confirm) {
                "ACCEPT"
            } else {
                "REFUSE"
            };
            let codes: Vec<String> = v
                .refusals
                .iter()
                .chain(v.warnings.iter().skip(1))
                .map(|f| f.code.as_str().to_owned())
                .collect();
            let plan = v
                .plan
                .as_ref()
                .map(|p| format!("{:?}", p.touches))
                .unwrap_or_default();
            println!("  {:<28} {verdict}{note} {codes:?} {plan}", b.name);
            if !v.confirm.is_empty() {
                println!("    confirm {:?}", v.confirm);
            }
            if !v.refusals.is_empty() {
                println!("    {}", v.refusals[0]);
            }
        }
    }
}

// ---- Attacks on the real files (moved here from the QA tests, so no test in the repository
// depends on files outside it). Each test skips a file it cannot find.

/// The named file from the first directory of `EM_FLASHRULES_STOCK` that has it.
fn stock(name: &str) -> Option<Vec<u8>> {
    let list = std::env::var_os("EM_FLASHRULES_STOCK")?;
    std::env::split_paths(&list)
        .map(|d| d.join(name))
        .find_map(|p| std::fs::read(p).ok())
}

fn accepted(v: &em_flashrules::Verdict) -> bool {
    v.refusals.is_empty() && v.plan.is_some()
}

const XIAO_S3_MERGED: &str = "Xiao_S3_repeater-v1.19.0-a292187-merged.bin";
const XIAO_S3_APP: &str = "Xiao_S3_repeater-v1.19.0-a292187.bin";
const XIAO_UF2: &str = "Xiao_nrf52_repeater-v1.19.0-a292187.uf2";

#[test]
#[ignore = "reads release files named by EM_FLASHRULES_STOCK"]
fn stock_esp_truncated_or_corrupted_is_refused() {
    use common::{b, judge, stock_rows, table};
    if let Some(img) = stock(XIAO_S3_MERGED) {
        assert!(accepted(&judge("xiaos3", &img)));
        for cut in [img.len() / 2, img.len() - 1, 0x10000 + 0x40] {
            assert!(!accepted(&judge("xiaos3", &img[..cut])), "merged cut {cut}");
        }
        for at in [0x100, 0x10000 + 0x100, img.len() / 2] {
            let mut m = img.clone();
            m[at] ^= 0xFF;
            assert!(
                judge("xiaos3", &m).has(em_flashrules::Code::EspImageCorrupt),
                "{at:#x}"
            );
        }
    }
    if let Some(img) = stock(XIAO_S3_APP) {
        let t = table(&stock_rows());
        let node = NodeFacts {
            esp_table: Some(&t),
        };
        assert!(accepted(&check(b("xiaos3"), &img, &node)));
        for cut in [img.len() / 2, img.len() - 1] {
            assert!(
                !accepted(&check(b("xiaos3"), &img[..cut], &node)),
                "app cut {cut}"
            );
        }
        let mut m = img.clone();
        let mid = m.len() / 2;
        m[mid] ^= 0xFF;
        assert!(!accepted(&check(b("xiaos3"), &m, &node)));
    }
}

#[test]
#[ignore = "reads release files named by EM_FLASHRULES_STOCK"]
fn stock_uf2_mutations_are_refused() {
    use common::{judge, put32};
    let Some(x) = stock(XIAO_UF2) else { return };
    assert!(accepted(&judge("xiao", &x)));
    let n = x.len() / 512;
    for blk in [0, n / 2, n - 1] {
        let mut m = x.clone();
        put32(&mut m, blk * 512 + 28, 0xADA5_2841);
        assert!(!accepted(&judge("xiao", &m)), "family, block {blk}");
        let mut m = x.clone();
        put32(&mut m, blk * 512 + 8, 0);
        assert!(!accepted(&judge("xiao", &m)), "flag, block {blk}");
    }
    for cut in [512, n / 2 * 512, x.len() - 512, x.len() - 1] {
        assert!(!accepted(&judge("xiao", &x[..cut])), "cut {cut}");
    }
    let mut twice = x.clone();
    twice.extend_from_slice(&x);
    assert!(!accepted(&judge("xiao", &twice)));
    assert!(!accepted(&judge("xiao", &x[512..])));
    for bd in [
        "t1", "rak", "techo", "xiao54", "xiao54lr", "xiaos3", "rak3112",
    ] {
        assert!(!accepted(&judge(bd, &x)), "{bd}");
    }
}

#[test]
#[ignore = "reads release files named by EM_FLASHRULES_STOCK"]
fn stock_hex_mutations_are_refused() {
    use common::judge;
    let Some(h) = stock("xiao_nrf54l15-nrf54l15-cpuapp-repeater-c6e4958.hex") else {
        return;
    };
    assert!(accepted(&judge("xiao54", &h)));
    assert!(!accepted(&judge("xiao54", &h[..h.len() / 2])));
    let mut m = h.clone();
    let i = m.iter().position(|c| *c == b'\n').map_or(12, |p| p + 12);
    m[i] = if m[i] == b'0' { b'1' } else { b'0' };
    assert!(!accepted(&judge("xiao54", &m)));
    let mut two = h.clone();
    two.extend_from_slice(&h);
    assert!(!accepted(&judge("xiao54", &two)));
}

#[test]
#[ignore = "reads release files named by EM_FLASHRULES_STOCK"]
fn stock_files_mutated_never_plan_when_refused() {
    use common::{Rng, stock_rows, table};
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let t = table(&stock_rows());
    for f in files() {
        let Ok(img) = std::fs::read(&f) else { continue };
        if img.is_empty() {
            continue;
        }
        for _ in 0..40 {
            let mut m = img.clone();
            for _ in 0..1 + rng.below(4) {
                let i = rng.below(m.len().min(0x9100));
                m[i] = rng.next() as u8;
            }
            if rng.below(3) == 0 {
                m.truncate(rng.below(m.len() + 1));
            }
            for bd in BOARDS {
                let v = check(
                    bd,
                    &m,
                    &NodeFacts {
                        esp_table: Some(&t),
                    },
                );
                assert!(!(v.plan.is_some() && !v.refusals.is_empty()));
                if let Some(p) = &v.plan {
                    for t in &p.touches {
                        assert!(bd.app.contains(t) || bd.chip == em_flashrules::Chip::Esp32s3);
                        assert!(t.end() <= u64::from(bd.flash_size));
                    }
                }
            }
        }
    }
}
