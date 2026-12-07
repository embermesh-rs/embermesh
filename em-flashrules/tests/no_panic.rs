//! Deterministic fuzz-style tests: random, truncated and mutated inputs on every board. `check`
//! must return, and every verdict must keep the crate's promises: a plan exactly when nothing is
//! refused or pending, and no plan that writes outside the board's app area or past the image.

mod common;

use common::*;
use em_flashrules::{
    BOARDS, BoardSpec, Chip, Code, Confirm, NodeFacts, Region, Step, Verdict, check,
};

fn assert_sound(board: &BoardSpec, image: &[u8], v: &Verdict) {
    let ctx = || format!("{} on {} bytes", board.name, image.len());
    assert_eq!(
        v.warnings.first().map(|f| f.code),
        Some(Code::IdentityAtRisk),
        "{}",
        ctx()
    );
    assert!(v.refusals.iter().all(|f| f.code.is_refusal()), "{}", ctx());
    assert!(v.warnings.iter().all(|f| !f.code.is_refusal()), "{}", ctx());
    for f in v.warnings.iter().chain(&v.refusals) {
        assert!(
            f.detail.is_ascii() && f.detail.len() < 400,
            "{}: {f}",
            ctx()
        );
    }
    assert_eq!(
        v.plan.is_some(),
        v.refusals.is_empty() && !v.needs_node_table,
        "{}: {:?}",
        ctx(),
        v.refusals
    );
    assert_eq!(
        v.confirm.contains(&Confirm::ReplaceBootloader),
        v.has(Code::ReplacesBootloader),
        "{}",
        ctx()
    );
    assert_eq!(
        v.confirm.contains(&Confirm::BoardUnverified),
        v.has(Code::BoardNotInImage),
        "{}",
        ctx()
    );
    assert!(!v.is_allowed(&[]) || v.confirm.is_empty(), "{}", ctx());
    let Some(plan) = &v.plan else { return };
    assert_eq!(Some(plan.format), v.format);
    let area = match board.chip {
        Chip::Esp32s3 => Region::new(0, board.flash_size),
        _ => board.app,
    };
    assert!(!plan.touches.is_empty(), "{}", ctx());
    for t in &plan.touches {
        assert!(t.len > 0 && area.contains(t), "{}: {t}", ctx());
        if board.chip != Chip::Esp32s3 {
            assert!(board.data.iter().all(|d| !d.overlaps(t)), "{}: {t}", ctx());
        }
    }
    for s in &plan.steps {
        match s {
            Step::WriteBytes { addr, from, len } => {
                assert!(
                    u64::from(*from) + u64::from(*len) <= image.len() as u64,
                    "{}",
                    ctx()
                );
                assert!(
                    plan.touches.contains(&Region::new(*addr, *len)),
                    "{}",
                    ctx()
                );
            }
            Step::EraseOtadata { addr, len } => {
                let r = Region::new(*addr, *len);
                assert!(Region::new(0x9000, 0x7000).contains(&r), "{}: {r}", ctx());
            }
            Step::Program { spans, .. } => assert_eq!(spans, &plan.touches, "{}", ctx()),
        }
    }
}

fn judge_all(image: &[u8], table: Option<&[u8]>) {
    for b in BOARDS {
        let v = check(b, image, &NodeFacts::default());
        assert_sound(b, image, &v);
        if table.is_some() {
            let v = check(b, image, &NodeFacts { esp_table: table });
            assert_sound(b, image, &v);
        }
    }
}

fn seeds() -> Vec<Vec<u8>> {
    vec![
        uf2(&[0x26000, 0x26100, 0x26200], NRF52_FAMILY),
        uf2(&[0x27000, 0x27100], NRF52_FAMILY),
        esp_header(9, 3, true, 0x200),
        merged(&stock_rows(), 3, 0x10000, 0x400),
        ihex_range(0x149F80, 0x14A000),
        ihex(&[
            (2, 0, vec![0x10, 0]),
            (0, 0, vec![1; 8]),
            (3, 0, vec![0, 0, 0, 0]),
        ]),
        elf32_arm(&[(0, 0x40), (0x1000, 0x20)]),
        vector_table(0x2004_0000, 0x201, 0x400),
        b"PK\x03\x04".to_vec(),
    ]
}

#[test]
fn every_prefix_of_every_seed_is_judged() {
    let t = table(&stock_rows());
    for seed in seeds() {
        // The merged seed is large: step through its prefixes, densely near the structures.
        let step = if seed.len() > 0x4000 { 61 } else { 1 };
        for n in (0..=seed.len())
            .step_by(step)
            .chain([0x8000, 0x8001, 0x8002, 0x10000, 0x10023])
        {
            if let Some(p) = seed.get(..n) {
                judge_all(p, Some(&t));
            }
        }
    }
}

#[test]
fn random_inputs_are_judged() {
    let mut rng = Rng(0x5EED_F1A5_0000_0001);
    let prefixes: [&[u8]; 7] = [
        b"",
        b"PK\x03\x04",
        &[0x55, 0x46, 0x32, 0x0A, 0x57, 0x51, 0x5D, 0x9E],
        &[0xE9],
        b"\x7fELF\x01\x01\x01",
        b":",
        &[0, 0, 4, 0x20, 0x01, 0x02, 0, 0],
    ];
    for i in 0..3000 {
        let mut img = prefixes[i % prefixes.len()].to_vec();
        let n = rng.below(1500);
        img.extend((0..n).map(|_| rng.next() as u8));
        if i % 7 == 0 {
            // Intel HEX-ish text.
            img = img
                .iter()
                .map(|b| b":0123456789ABCDEF\r\n"[usize::from(*b) % 19])
                .collect();
        }
        let table: Vec<u8> = (0..rng.below(0x1100)).map(|_| rng.next() as u8).collect();
        judge_all(&img, Some(&table));
    }
}

#[test]
fn mutated_seeds_are_judged() {
    let mut rng = Rng(0x0DDB_A11C_AFE0_0002);
    let seeds = seeds();
    let good_table = table(&stock_rows());
    for i in 0..2500 {
        let mut img = seeds[i % seeds.len()].clone();
        let mut t = good_table.clone();
        for _ in 0..=rng.below(6) {
            match rng.below(5) {
                0 if !img.is_empty() => {
                    let at = rng.below(img.len());
                    img[at] = rng.next() as u8;
                }
                1 if img.len() >= 4 => {
                    // A random or extreme word at a header-like, aligned offset.
                    let at = rng.below(img.len().min(0x100) / 4) * 4;
                    let w = [0, 1, 0xFF, 0x8000_0000, u32::MAX, rng.next() as u32][rng.below(6)];
                    put32(&mut img, at, w);
                }
                2 => img.truncate(rng.below(img.len() + 1)),
                3 => {
                    let at = rng.below(t.len());
                    t[at] = rng.next() as u8;
                }
                _ => {
                    let at = rng.below(t.len() / 4) * 4;
                    put32(&mut t, at, rng.next() as u32);
                }
            }
        }
        judge_all(&img, Some(&t));
    }
}

#[test]
fn the_seeds_themselves_are_accepted_somewhere() {
    // So the mutations start from images that reach the plan code.
    let t = table(&stock_rows());
    for seed in seeds().iter().filter(|s| !s.starts_with(b"PK")) {
        let ok = BOARDS.iter().any(|b| {
            check(
                b,
                seed,
                &NodeFacts {
                    esp_table: Some(&t),
                },
            )
            .is_allowed(&[Confirm::ReplaceBootloader, Confirm::BoardUnverified])
        });
        assert!(ok, "{} bytes", seed.len());
    }
}
