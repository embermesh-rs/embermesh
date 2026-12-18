//! The manifest (`MANIFA.BIN` / `MANIFB.BIN`, written alternately; the highest valid counter
//! wins). Every block is sealed with the manifest key; the AD is
//! `"EMSDv1-manifest" | card_id[16] | block_index u32 LE | final u8`, and every block's
//! plaintext starts with the counter (u64 LE), so blocks of different commits or folders never
//! mix. The payload after the counters, concatenated (version 2):
//!
//! ```text
//! ver u8 = 2
//! seg_count u16 LE, [seg_no u32, file_id u32, committed_slots u16, msgs u16] * seg_count
//!                   (ascending seg_no; msgs: message records in the committed slots,
//!                   0xFFFF when not known)
//! snap_count u8,    [kind u8, file_id u32, gen u32, len u32] * snap_count
//! last_backup u32 LE  (unix seconds of the newest backup; 0: none)
//! ```
//!
//! Version 1 is still read: its segment entries have no `msgs` (the counts are then not known)
//! and it has no `last_backup`. The next commit writes version 2.
//!
//! The last segment is the open one.

use alloc::vec::Vec;

use rand_core::CryptoRng;
use zeroize::Zeroizing;

use crate::crypto::{self, BLOCK, Opened, PAYLOAD};

/// Payload bytes per manifest block (after the counter).
const DATA: usize = PAYLOAD - 8;
/// The version written.
const VERSION: u8 = 2;
/// The first version, still read: no message counts, no backup time.
const VERSION_1: u8 = 1;
/// Bytes of a version 2 segment entry.
const SEG_LEN: usize = 12;
/// A segment's message count that is not known (a version 1 manifest, a rebuilt one).
const MSGS_UNKNOWN: u16 = 0xFFFF;
/// The most segments a manifest lists; older ones are pruned at a roll.
pub(crate) const MAX_SEGMENTS: usize = 4096;
/// The most blocks a manifest can take (bounds the read of a hostile file).
pub(crate) const MAX_BLOCKS: usize = (3 + MAX_SEGMENTS * SEG_LEN + 1 + 2 * 13 + 4).div_ceil(DATA);
/// Journal segment file kind.
pub(crate) const KIND_SEGMENT: u8 = 1;

/// One listed journal segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SegEntry {
    pub seg_no: u32,
    pub file_id: u32,
    pub committed: u16,
    /// Message records (not delivery or mark-read records) in the committed slots; `None`
    /// when not known.
    pub msgs: Option<u16>,
}

/// One listed snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnapEntry {
    pub kind: u8,
    pub file_id: u32,
    pub generation: u32,
    pub len: u32,
}

/// A decoded manifest.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Manifest {
    pub counter: u64,
    pub segs: Vec<SegEntry>,
    pub snaps: Vec<SnapEntry>,
    /// Unix seconds of the newest backup written from this folder.
    pub last_backup: Option<u32>,
}

fn ad(card_id: &[u8; 16], index: u32, last: bool) -> [u8; 36] {
    let mut a = [0u8; 36];
    a[..15].copy_from_slice(b"EMSDv1-manifest");
    a[15..31].copy_from_slice(card_id);
    a[31..35].copy_from_slice(&index.to_le_bytes());
    a[35] = u8::from(last);
    a
}

impl Manifest {
    /// The snapshot entry of `kind`.
    pub(crate) fn snap(&self, kind: u8) -> Option<&SnapEntry> {
        self.snaps.iter().find(|s| s.kind == kind)
    }

    fn payload(&self) -> Vec<u8> {
        let mut p = Vec::with_capacity(8 + self.segs.len() * SEG_LEN + self.snaps.len() * 13);
        p.push(VERSION);
        p.extend_from_slice(&(self.segs.len() as u16).to_le_bytes());
        for s in &self.segs {
            p.extend_from_slice(&s.seg_no.to_le_bytes());
            p.extend_from_slice(&s.file_id.to_le_bytes());
            p.extend_from_slice(&s.committed.to_le_bytes());
            p.extend_from_slice(&s.msgs.unwrap_or(MSGS_UNKNOWN).to_le_bytes());
        }
        p.push(self.snaps.len() as u8);
        for s in &self.snaps {
            p.push(s.kind);
            p.extend_from_slice(&s.file_id.to_le_bytes());
            p.extend_from_slice(&s.generation.to_le_bytes());
            p.extend_from_slice(&s.len.to_le_bytes());
        }
        p.extend_from_slice(&self.last_backup.unwrap_or(0).to_le_bytes());
        p
    }

    /// The sealed file content.
    pub(crate) fn seal<R: CryptoRng + ?Sized>(
        &self,
        key: &[u8; 32],
        card_id: &[u8; 16],
        rng: &mut R,
    ) -> Vec<u8> {
        let p = self.payload();
        let n = p.len().div_ceil(DATA).max(1);
        let mut out = Vec::with_capacity(n * BLOCK);
        for (i, chunk) in p.chunks(DATA).enumerate() {
            let mut pt = Zeroizing::new([0u8; PAYLOAD]);
            pt[..8].copy_from_slice(&self.counter.to_le_bytes());
            pt[8..8 + chunk.len()].copy_from_slice(chunk);
            let blk = crypto::seal(key, rng, &ad(card_id, i as u32, i + 1 == n), &pt);
            out.extend_from_slice(&blk);
        }
        out
    }

    /// Opens a manifest file. `Err(Some(counter))` when the first block authenticates but the
    /// rest does not (the counter still counts for a rebuild), `Err(None)` when nothing does.
    pub(crate) fn open(
        key: &[u8; 32],
        card_id: &[u8; 16],
        file: &[u8],
    ) -> Result<Self, Option<u64>> {
        let mut payload = Zeroizing::new(Vec::new());
        let mut counter = None;
        let mut done = false;
        for (i, blk) in file
            .as_chunks::<BLOCK>()
            .0
            .iter()
            .take(MAX_BLOCKS)
            .enumerate()
        {
            let pt = match crypto::open(key, &ad(card_id, i as u32, true), blk) {
                Opened::Ok(pt) => {
                    done = true;
                    pt
                }
                _ => match crypto::open(key, &ad(card_id, i as u32, false), blk) {
                    Opened::Ok(pt) => pt,
                    _ => return Err(counter),
                },
            };
            let mut c = [0u8; 8];
            c.copy_from_slice(&pt[..8]);
            let c = u64::from_le_bytes(c);
            match counter {
                None => counter = Some(c),
                Some(prev) if prev != c => return Err(counter),
                Some(_) => {}
            }
            payload.extend_from_slice(&pt[8..]);
            if done {
                break;
            }
        }
        let counter_v = counter.ok_or(None)?;
        if !done {
            return Err(counter);
        }
        decode(counter_v, &payload).ok_or(counter)
    }
}

struct Rd<'a>(&'a [u8]);

impl Rd<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (h, t) = self.0.split_at_checked(N)?;
        self.0 = t;
        h.try_into().ok()
    }
    fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }
    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }
}

fn decode(counter: u64, p: &[u8]) -> Option<Manifest> {
    let mut r = Rd(p);
    let v2 = match r.u8()? {
        VERSION => true,
        VERSION_1 => false,
        _ => return None,
    };
    let n = usize::from(r.u16()?);
    if n > MAX_SEGMENTS {
        return None;
    }
    let mut segs: Vec<SegEntry> = Vec::with_capacity(n);
    for _ in 0..n {
        let (seg_no, file_id, committed) = (r.u32()?, r.u32()?, r.u16()?);
        let msgs = if v2 {
            match r.u16()? {
                MSGS_UNKNOWN => None,
                // More messages than committed slots: not a manifest this store wrote.
                m if m > committed => return None,
                m => Some(m),
            }
        } else {
            None
        };
        let s = SegEntry {
            seg_no,
            file_id,
            committed,
            msgs,
        };
        if segs.last().is_some_and(|l| l.seg_no >= s.seg_no) {
            return None;
        }
        segs.push(s);
    }
    let m = usize::from(r.u8()?);
    if m > 2 {
        return None;
    }
    let mut snaps: Vec<SnapEntry> = Vec::with_capacity(m);
    for _ in 0..m {
        let s = SnapEntry {
            kind: r.u8()?,
            file_id: r.u32()?,
            generation: r.u32()?,
            len: r.u32()?,
        };
        if !matches!(s.kind, 2 | 3) || snaps.iter().any(|o| o.kind == s.kind) {
            return None;
        }
        snaps.push(s);
    }
    let last_backup = if v2 {
        Some(r.u32()?).filter(|&t| t != 0)
    } else {
        None
    };
    // Every file id appears once.
    let mut ids: Vec<u32> = segs
        .iter()
        .map(|s| s.file_id)
        .chain(snaps.iter().map(|s| s.file_id))
        .collect();
    crate::small_sort::sort_by_key(&mut ids, |&i| i);
    if ids.windows(2).any(|w| w[0] == w[1]) {
        return None;
    }
    Some(Manifest {
        counter,
        segs,
        snaps,
        last_backup,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::test_rng::TestRng;
    use alloc::vec;

    fn sample(nsegs: u32) -> Manifest {
        Manifest {
            counter: 42,
            segs: (0..nsegs)
                .map(|i| SegEntry {
                    seg_no: i + 3,
                    file_id: 0x1000 + i,
                    committed: 2047,
                    // Known and unknown counts alternate.
                    msgs: (i % 2 == 0).then_some(1000 + (i % 1000) as u16),
                })
                .collect(),
            snaps: vec![SnapEntry {
                kind: 2,
                file_id: 9,
                generation: 4,
                len: 1520,
            }],
            last_backup: Some(1_796_688_000),
        }
    }

    /// The version 1 payload of `m` (what the first store wrote): no message counts, no
    /// backup time.
    fn payload_v1(m: &Manifest) -> Vec<u8> {
        let mut p = vec![VERSION_1];
        p.extend_from_slice(&(m.segs.len() as u16).to_le_bytes());
        for s in &m.segs {
            p.extend_from_slice(&s.seg_no.to_le_bytes());
            p.extend_from_slice(&s.file_id.to_le_bytes());
            p.extend_from_slice(&s.committed.to_le_bytes());
        }
        p.push(m.snaps.len() as u8);
        for s in &m.snaps {
            p.push(s.kind);
            p.extend_from_slice(&s.file_id.to_le_bytes());
            p.extend_from_slice(&s.generation.to_le_bytes());
            p.extend_from_slice(&s.len.to_le_bytes());
        }
        p
    }

    #[test]
    fn version_1_is_read_without_counts_or_backup_time() {
        let m = sample(5);
        let got = decode(7, &payload_v1(&m)).expect("a version 1 payload decodes");
        assert_eq!(got.counter, 7);
        assert_eq!(got.snaps, m.snaps);
        assert_eq!(got.last_backup, None);
        assert_eq!(got.segs.len(), 5);
        for (g, w) in got.segs.iter().zip(&m.segs) {
            assert_eq!(
                (g.seg_no, g.file_id, g.committed),
                (w.seg_no, w.file_id, w.committed)
            );
            assert_eq!(g.msgs, None, "a version 1 manifest has no message counts");
        }
        // Written again it becomes version 2 and keeps what it had.
        let p = got.payload();
        assert_eq!(p[0], VERSION);
        assert_eq!(decode(7, &p), Some(got));
        // An empty version 1 manifest too.
        let e = Manifest::default();
        assert_eq!(decode(0, &payload_v1(&e)), Some(e));
    }

    #[test]
    fn version_2_keeps_counts_and_backup_time() {
        let mut m = sample(3);
        m.counter = 9;
        assert_eq!(decode(9, &m.payload()), Some(m.clone()));
        // No backup is written as 0 and read back as none.
        m.last_backup = None;
        let p = m.payload();
        assert_eq!(&p[p.len() - 4..], &[0; 4]);
        assert_eq!(decode(9, &p), Some(m.clone()));
        // A count of exactly the committed slots is valid; one more is not.
        m.segs[0].msgs = Some(m.segs[0].committed);
        assert_eq!(decode(9, &m.payload()), Some(m.clone()));
        m.segs[0].committed = 10;
        m.segs[0].msgs = Some(11);
        assert!(decode(9, &m.payload()).is_none());
        // A version 2 payload without its backup time is cut short.
        let p = sample(1).payload();
        assert!(decode(1, &p[..p.len() - 4]).is_none());
    }

    #[test]
    fn roundtrip_one_and_many_blocks() {
        let key = [1u8; 32];
        let card = [2u8; 16];
        for n in [0, 1, 46, 47, 200, MAX_SEGMENTS as u32] {
            let m = sample(n);
            let f = m.seal(&key, &card, &mut TestRng(4));
            assert_eq!(
                Manifest::open(&key, &card, &f),
                Ok(m.clone()),
                "{n} segments"
            );
        }
        const { assert!(MAX_BLOCKS * DATA >= 3 + MAX_SEGMENTS * SEG_LEN + 1 + 26 + 4) };
    }

    #[test]
    fn other_card_key_or_tampering_fail() {
        let key = [1u8; 32];
        let card = [2u8; 16];
        let f = sample(100).seal(&key, &card, &mut TestRng(4));
        assert_eq!(Manifest::open(&key, &[3u8; 16], &f), Err(None));
        assert_eq!(Manifest::open(&[9u8; 32], &card, &f), Err(None));
        // Truncated: the first block authenticates, the final one is missing.
        assert_eq!(Manifest::open(&key, &card, &f[..BLOCK]), Err(Some(42)));
        // Reordered blocks.
        let mut r = f.clone();
        r[..BLOCK].copy_from_slice(&f[BLOCK..2 * BLOCK]);
        r[BLOCK..2 * BLOCK].copy_from_slice(&f[..BLOCK]);
        assert!(Manifest::open(&key, &card, &r).is_err());
        // A block of another commit (other counter).
        let mut other = sample(100);
        other.counter = 43;
        let g = other.seal(&key, &card, &mut TestRng(5));
        let mut mix = f.clone();
        mix[BLOCK..2 * BLOCK].copy_from_slice(&g[BLOCK..2 * BLOCK]);
        assert_eq!(Manifest::open(&key, &card, &mix), Err(Some(42)));
        // Trailing stale blocks after the final one are ignored.
        let mut long = sample(1).seal(&key, &card, &mut TestRng(6));
        long.extend_from_slice(&f[BLOCK..]);
        assert_eq!(Manifest::open(&key, &card, &long), Ok(sample(1)));
    }

    #[test]
    fn decode_rejects_bad_structure() {
        let mut m = sample(3);
        m.segs[2].seg_no = m.segs[1].seg_no;
        assert!(decode(1, &m.payload()).is_none());
        let mut m = sample(3);
        m.snaps[0].file_id = m.segs[0].file_id;
        assert!(decode(1, &m.payload()).is_none());
        let mut m = sample(0);
        m.snaps[0].kind = 1;
        assert!(decode(1, &m.payload()).is_none());
        let mut p = sample(1).payload();
        p[0] = 3;
        assert!(decode(1, &p).is_none());
        p[0] = 0;
        assert!(decode(1, &p).is_none());
        let p = sample(2).payload();
        assert!(decode(1, &p[..p.len() - 1]).is_none());
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let key = [1u8; 32];
        let card = [2u8; 16];
        let mut rng = TestRng(77);
        let mut buf = vec![0u8; 4 * BLOCK];
        for n in 0..3000usize {
            use rand_core::Rng;
            rng.fill_bytes(&mut buf);
            let len = (n * 37) % buf.len();
            assert!(Manifest::open(&key, &card, &buf[..len]).is_err());
            let _ = decode(n as u64, &buf[..len % 300]);
        }
        // Valid seals of random payload structures.
        for n in 0..500usize {
            use rand_core::Rng;
            let mut p = vec![0u8; n % 120];
            rng.fill_bytes(&mut p);
            if let Some(first) = p.first_mut() {
                *first = VERSION;
            }
            let _ = decode(0, &p);
        }
    }
}
