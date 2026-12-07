//! Synthetic images for the tests. Nothing here reads a file: every image is built in memory.

#![allow(dead_code)] // Each test file uses a different part of the fixtures.

use em_flashrules::{BoardSpec, NodeFacts, Verdict, board, check};

/// The nRF52840 UF2 family id.
pub const NRF52_FAMILY: u32 = 0xADA5_2840;

/// The board named `name`, which must exist.
pub fn b(name: &str) -> &'static BoardSpec {
    board(name).expect("a board of the table")
}

/// `check` with no node facts.
pub fn judge(name: &str, image: &[u8]) -> Verdict {
    check(b(name), image, &NodeFacts::default())
}

/// The refusal codes of a verdict, as text.
pub fn refusals(v: &Verdict) -> Vec<&'static str> {
    v.refusals.iter().map(|f| f.code.as_str()).collect()
}

/// The warning codes of a verdict, as text.
pub fn warnings(v: &Verdict) -> Vec<&'static str> {
    v.warnings.iter().map(|f| f.code.as_str()).collect()
}

/// A UF2 file with one 256-byte block per address, numbered in order.
pub fn uf2(addrs: &[u32], family: u32) -> Vec<u8> {
    let total = addrs.len() as u32;
    let mut out = Vec::with_capacity(addrs.len() * 512);
    for (n, addr) in addrs.iter().enumerate() {
        let mut blk = [0u8; 512];
        let words = [
            0x0A32_4655,
            0x9E5D_5157,
            0x2000,
            *addr,
            256,
            n as u32,
            total,
            family,
        ];
        for (i, w) in words.iter().enumerate() {
            blk[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        for (i, d) in blk[32..288].iter_mut().enumerate() {
            *d = (addr >> 8) as u8 ^ i as u8;
        }
        blk[508..].copy_from_slice(&0x0AB1_6F30u32.to_le_bytes());
        out.extend_from_slice(&blk);
    }
    out
}

/// A contiguous UF2 over `[lo, hi)`.
pub fn uf2_range(lo: u32, hi: u32, family: u32) -> Vec<u8> {
    let addrs: Vec<u32> = (lo..hi).step_by(256).collect();
    uf2(&addrs, family)
}

/// Sets the 32-bit little-endian word at `at`.
pub fn put32(buf: &mut [u8], at: usize, v: u32) {
    buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// A well-formed ESP-IDF image of `len` bytes (at least 0x30): chip id, flash-size nibble, one
/// segment whose first word is the app descriptor magic when `app_desc` (else 0xFFFFFFFF), the
/// XOR checksum, no appended SHA-256 (the crate's unit tests cover that), then 0xFF up to `len`.
pub fn esp_header(chip: u16, size_nibble: u8, app_desc: bool, len: usize) -> Vec<u8> {
    let len = len.max(0x30);
    // The image proper ends at the last 16-byte boundary at or below `len`.
    let core = len / 16 * 16;
    let data_len = core - 33;
    let mut h = vec![0u8; core];
    h[0] = 0xE9;
    h[1] = 1;
    h[2] = 2;
    h[3] = (size_nibble << 4) | 0xF;
    h[12..14].copy_from_slice(&chip.to_le_bytes());
    put32(&mut h, 24, 0x4200_0020);
    put32(&mut h, 28, data_len as u32);
    put32(
        &mut h,
        0x20,
        if app_desc { 0xABCD_5432 } else { 0xFFFF_FFFF },
    );
    for (i, b) in h[0x24..32 + data_len].iter_mut().enumerate() {
        *b = (i * 7) as u8;
    }
    h[core - 1] = h[32..32 + data_len].iter().fold(0xEF, |s, b| s ^ b);
    h.resize(len, 0xFF);
    h
}

/// One partition table row.
pub fn row(ty: u8, sub: u8, addr: u32, len: u32, label: &str) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[0] = 0xAA;
    e[1] = 0x50;
    e[2] = ty;
    e[3] = sub;
    e[4..8].copy_from_slice(&addr.to_le_bytes());
    e[8..12].copy_from_slice(&len.to_le_bytes());
    e[12..12 + label.len()].copy_from_slice(label.as_bytes());
    e
}

/// A 0x1000-byte partition table: the rows, an MD5 row, then erased flash.
pub fn table(rows: &[[u8; 32]]) -> Vec<u8> {
    let mut t: Vec<u8> = rows.iter().flatten().copied().collect();
    let mut md5 = [0xFFu8; 32];
    md5[0] = 0xEB;
    md5[1] = 0xEB;
    t.extend_from_slice(&md5);
    t.resize(0x1000, 0xFF);
    t
}

/// Arduino's `default_8MB` table, as the stock MeshCore ESP32-S3 files carry it.
pub fn stock_rows() -> Vec<[u8; 32]> {
    vec![
        row(1, 2, 0x9000, 0x5000, "nvs"),
        row(1, 0, 0xE000, 0x2000, "otadata"),
        row(0, 0x10, 0x10000, 0x330000, "app0"),
        row(0, 0x11, 0x340000, 0x330000, "app1"),
        row(1, 0x82, 0x670000, 0x180000, "spiffs"),
        row(1, 3, 0x7F0000, 0x10000, "coredump"),
    ]
}

/// EmberMesh's own XIAO ESP32-S3 table.
pub fn embermesh_xiao_rows() -> Vec<[u8; 32]> {
    vec![
        row(1, 2, 0x9000, 0x4000, "nvs"),
        row(1, 0, 0xD000, 0x2000, "otadata"),
        row(1, 1, 0xF000, 0x1000, "phy_init"),
        row(0, 0x10, 0x10000, 0x1C6000, "ota_0"),
        row(0, 0x11, 0x1E0000, 0x1BC000, "ota_1"),
        row(1, 0x06, 0x39C000, 0x4000, "bonds"),
        row(1, 0x83, 0x3A0000, 0x60000, "lfs"),
    ]
}

/// A merged image: bootloader header at 0 (no app descriptor), `rows` at 0x8000, an app header
/// at `slot`, `app_len` bytes of app in all.
pub fn merged(rows: &[[u8; 32]], size_nibble: u8, slot: usize, app_len: usize) -> Vec<u8> {
    let mut img = esp_header(9, size_nibble, false, 0x8000);
    img.extend_from_slice(&table(rows));
    img.resize(slot, 0xFF);
    img.extend_from_slice(&esp_header(9, size_nibble, true, app_len));
    img
}

/// One Intel HEX record line with its checksum.
pub fn ihex_record(ty: u8, addr: u16, data: &[u8]) -> String {
    let mut bytes = vec![data.len() as u8, (addr >> 8) as u8, addr as u8, ty];
    bytes.extend_from_slice(data);
    let sum = bytes.iter().fold(0u8, |s, b| s.wrapping_add(*b));
    bytes.push(sum.wrapping_neg());
    let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
    format!(":{hex}\r\n")
}

/// An Intel HEX file of the given records, then the end-of-file record.
pub fn ihex(records: &[(u8, u16, Vec<u8>)]) -> Vec<u8> {
    let mut s: String = records
        .iter()
        .map(|(t, a, d)| ihex_record(*t, *a, d))
        .collect();
    s.push_str(&ihex_record(1, 0, &[]));
    s.into_bytes()
}

/// Intel HEX data covering `[lo, hi)` in 16-byte records, with extended linear address records.
pub fn ihex_range(lo: u32, hi: u32) -> Vec<u8> {
    let mut recs = Vec::new();
    let mut upper = None;
    let mut a = lo;
    while a < hi {
        let n = (hi - a).min(16).min(0x1_0000 - (a & 0xFFFF));
        if upper != Some(a >> 16) {
            upper = Some(a >> 16);
            recs.push((4u8, 0u16, ((a >> 16) as u16).to_be_bytes().to_vec()));
        }
        recs.push((0, a as u16, vec![0x5A; n as usize]));
        a += n;
    }
    ihex(&recs)
}

/// A 32-bit little-endian ELF for `machine` with one `PT_LOAD` per `(paddr, len)`.
pub fn elf32(machine: u16, segments: &[(u32, u32)]) -> Vec<u8> {
    let phoff = 52u32;
    let data_at = phoff + 32 * segments.len() as u32;
    let mut e = vec![0u8; data_at as usize];
    e[..4].copy_from_slice(b"\x7fELF");
    e[4] = 1;
    e[5] = 1;
    e[6] = 1;
    e[16..18].copy_from_slice(&2u16.to_le_bytes());
    e[18..20].copy_from_slice(&machine.to_le_bytes());
    put32(&mut e, 28, phoff);
    e[42..44].copy_from_slice(&32u16.to_le_bytes());
    e[44..46].copy_from_slice(&(segments.len() as u16).to_le_bytes());
    let mut off = data_at;
    for (i, (paddr, len)) in segments.iter().enumerate() {
        let ph = 52 + 32 * i;
        put32(&mut e, ph, 1);
        put32(&mut e, ph + 4, off);
        put32(&mut e, ph + 8, *paddr);
        put32(&mut e, ph + 12, *paddr);
        put32(&mut e, ph + 16, *len);
        put32(&mut e, ph + 20, *len);
        off += len;
    }
    e.resize(off as usize, 0xA5);
    e
}

/// An ARM ELF.
pub fn elf32_arm(segments: &[(u32, u32)]) -> Vec<u8> {
    elf32(40, segments)
}

/// A raw binary of `len` bytes starting with a Cortex-M vector table.
pub fn vector_table(sp: u32, reset: u32, len: usize) -> Vec<u8> {
    let mut v = vec![0u8; len.max(8)];
    put32(&mut v, 0, sp);
    put32(&mut v, 4, reset);
    v
}

/// A small deterministic generator (xorshift64*), so the fuzz-style tests repeat exactly.
pub struct Rng(pub u64);

impl Rng {
    /// The next 64 random bits.
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A value in `0..n` (`n > 0`).
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}
