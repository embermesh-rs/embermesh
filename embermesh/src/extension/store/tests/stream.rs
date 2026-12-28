//! `commit_from` and `read_section_parts`: the same store as with whole slices, in small parts.

use super::*;

/// A source that can misbehave.
struct Src {
    data: Vec<(u8, Vec<u8>)>,
    /// Most bytes it gives at once.
    chunk: usize,
    /// Added to the true length of every section.
    extra: isize,
    /// What it claims to have given beyond what fitted.
    overclaim: usize,
    /// Every byte it gives differs from the one it gave last time for the same place, and so does
    /// the length it states.
    changing: Option<u8>,
    /// It has nothing for this section.
    without: Option<u8>,
    /// Calls of `len`, and the next offset asked for.
    lens: core::cell::Cell<u32>,
    next: (u8, usize),
}

impl Src {
    fn new(dirty: &[(u8, &[u8])], chunk: usize) -> Self {
        Self {
            data: dirty.iter().map(|&(id, d)| (id, d.to_vec())).collect(),
            chunk,
            extra: 0,
            overclaim: 0,
            changing: None,
            without: None,
            lens: core::cell::Cell::new(0),
            next: (255, 0),
        }
    }

    fn of(&self, id: u8) -> &[u8] {
        &self.data.iter().find(|d| d.0 == id).unwrap().1
    }
}

impl SectionSource for Src {
    fn len(&self, id: u8) -> Option<usize> {
        if self.without == Some(id) {
            return None;
        }
        let n = self.lens.get();
        self.lens.set(n + 1);
        let mut len = self.of(id).len();
        if self.changing.is_some() {
            len -= n as usize;
        }
        Some(len.checked_add_signed(self.extra).unwrap())
    }

    fn read(&mut self, id: u8, at: usize, out: &mut [u8]) -> usize {
        if self.next.0 != id {
            self.next = (id, 0);
        }
        assert_eq!(self.next.1, at, "in order, each part once");
        let from = self.of(id).get(at..).unwrap_or_default();
        let n = from.len().min(out.len()).min(self.chunk);
        out[..n].copy_from_slice(&from[..n]);
        if let Some(c) = &mut self.changing {
            for b in &mut out[..n] {
                *c = c.wrapping_mul(5).wrapping_add(1);
                *b ^= *c;
            }
        }
        self.next.1 += n;
        n + self.overclaim
    }
}

fn commit_from(r: &mut Ram, src: &mut Src) -> Result<(), CommitError> {
    let ids: Vec<u8> = src.data.iter().map(|d| d.0).collect();
    block_on(ExtStore::new(r).commit_from(G, &ids, src))
}

/// The content of every file of the group, by name.
fn volume(r: &Ram) -> Vec<(StdString, Option<Vec<u8>>)> {
    let slots = (0..SECTIONS_MAX).flat_map(|id| {
        Slot::BOTH.map(|s| StdString::from(slot_path(G, id, s, "").unwrap().as_str()))
    });
    core::iter::once(StdString::from(INDEX))
        .chain(slots)
        .map(|p| {
            let data = r.get(&p).map(<[u8]>::to_vec);
            (p, data)
        })
        .collect()
}

type Parts = Vec<(usize, Vec<u8>)>;

fn parts(r: &mut Ram, id: u8, buf: usize) -> (Result<usize, StoreError>, Parts) {
    let mut buf = vec![0xEE; buf];
    let mut got = Parts::new();
    let res = block_on(
        ExtStore::new(r)
            .read_section_parts(G, id, &mut buf, |at, part| got.push((at, part.to_vec()))),
    );
    (res, got)
}

#[test]
fn the_size_of_the_parts_makes_no_difference_on_the_volume() {
    let long: Vec<u8> = (0..8500u32).map(|i| (i * 7 / 3) as u8).collect();
    let steps: [&[(u8, &[u8])]; 4] = [
        &[(0, b"first"), (9, &long)],
        &[(9, &long[..4096]), (0, b"")],
        &[(4, &long[1..130])],
        &[(15, b"x"), (4, b"yy"), (9, b"")],
    ];
    for chunk in [1, 7, 128, 9000] {
        let (mut a, mut b) = (ram(), ram());
        for dirty in steps {
            commit(&mut a, dirty).unwrap();
            let mut src = Src::new(dirty, chunk);
            commit_from(&mut b, &mut src).unwrap();
            assert_eq!(src.lens.get() as usize, dirty.len(), "asked once for each");
            assert_eq!(volume(&a), volume(&b), "chunk {chunk}");
            assert_eq!(a.ops, b.ops);
            for (id, data) in dirty {
                assert_eq!(section(&mut b, *id).unwrap(), *data);
            }
        }
    }
}

#[test]
fn a_cut_or_failure_at_every_write_gives_the_whole_old_or_new_state() {
    let ops = change_ops();
    for k in 0..=ops {
        for mode in 0..3 {
            let mut r = seeded();
            let at = Some(r.ops + k);
            match mode {
                0 => r.cut_at_op = at,
                1 => r.fail_at_op = at,
                _ => r.late_error_at_op = at,
            }
            let res = commit_from(&mut r, &mut Src::new(&CHANGE, 3));
            r.cut_at_op = None;
            r.fail_at_op = None;
            r.late_error_at_op = None;
            // The index write is the third one.
            let stored = k > 2 || (mode == 2 && k == 2);
            let want = if stored { Ok(()) } else { UNCHANGED_IO };
            assert_eq!(res, want, "op {k}, mode {mode}");
            let want = if stored { NEW } else { OLD };
            assert_eq!(state(&mut r), want, "op {k}, mode {mode}");
            block_on(ExtStore::new(&mut *r).clean_up()).unwrap();
            assert_eq!(r.file_count(), 4, "op {k}, mode {mode}");
        }
    }
}

#[test]
fn a_source_that_ends_early_or_overclaims_changes_nothing() {
    let faults: [fn(&mut Src); 3] = [
        |s| s.extra = 1,
        |s| s.extra = 5000,
        |s| (s.chunk, s.overclaim) = (9000, 9000),
    ];
    for (i, fault) in faults.iter().enumerate() {
        let mut r = seeded();
        let before = volume(&r);
        let mut src = Src::new(&CHANGE, 3);
        fault(&mut src);
        assert_eq!(commit_from(&mut r, &mut src), UNCHANGED_IO, "fault {i}");
        assert_eq!(volume(&r), before, "fault {i}: no slot is left either");
        // The first commit of a group: it still counts as never written.
        let mut r = ram();
        let mut src = Src::new(&CHANGE, 3);
        fault(&mut src);
        assert_eq!(commit_from(&mut r, &mut src), UNCHANGED_IO);
        assert_eq!(section(&mut r, 0), Err(StoreError::NotFound));
        commit(&mut r, &CHANGE).unwrap();
    }
}

#[test]
fn a_source_without_one_of_the_sections_writes_nothing() {
    for without in [0, 1] {
        for mut r in [ram(), seeded()] {
            // Not even leftovers are removed to make room.
            r.put("/x/f-a.tmp", b"left").unwrap();
            r.volume_blocks = Some(1);
            let (before, ops, files) = (volume(&r), r.ops, r.file_count());
            let mut src = Src::new(&CHANGE, 9);
            src.without = Some(without);
            assert_eq!(commit_from(&mut r, &mut src), UNCHANGED_IO);
            assert_eq!(volume(&r), before);
            assert_eq!((r.ops, r.file_count()), (ops, files));
        }
    }
}

/// It is asked for no more than its length: what lies behind is not stored.
#[test]
fn a_source_with_more_than_its_length_is_stored_up_to_it() {
    let mut r = ram();
    let mut src = Src::new(&[(0, b"four and more")], 9000);
    src.extra = -9;
    commit_from(&mut r, &mut src).unwrap();
    assert_eq!(section(&mut r, 0).unwrap(), b"four");
}

#[test]
fn the_index_fits_what_a_changing_source_gave() {
    for seed in 0..20 {
        let mut r = seeded();
        let data = [b'a'; 700];
        let mut src = Src::new(&[(0, &data), (1, &data)], 64);
        src.changing = Some(seed);
        commit_from(&mut r, &mut src).unwrap();
        // Both read back whole, with the length each stated the one time it was asked.
        assert_eq!(section(&mut r, 0).unwrap().len(), 700);
        assert_eq!(section(&mut r, 1).unwrap().len(), 699);
        assert_eq!(section(&mut r, 15).unwrap(), OLD[2]);
    }
}

#[test]
fn arguments_and_the_reserve_are_checked_as_in_a_commit() {
    let mut r = ram();
    let mut src = Src::new(&[(1, b"x"), (16, b"y")], 9);
    let mut st = ExtStore::new(&mut *r);
    for (group, ids, want) in [
        (G, &[16][..], UNCHANGED_IO),
        (G, &[1, 1], UNCHANGED_IO),
        (GROUPS_MAX, &[1], UNCHANGED_IO),
        (G, &[], Ok(())),
    ] {
        assert_eq!(block_on(st.commit_from(group, ids, &mut src)), want);
    }
    assert_eq!((r.ops, r.file_count()), (0, 0));

    // 3 blocks of data, two copies of the index, 2 of metadata, 4 of reserve.
    let big = [7u8; 8192];
    r.volume_blocks = Some(10);
    let mut src = Src::new(&[(0, &big)], 128);
    assert_eq!(commit_from(&mut r, &mut src), UNCHANGED_FULL);
    assert_eq!((r.ops, r.file_count(), src.next.0), (0, 0, 255));
    r.volume_blocks = Some(11);
    commit_from(&mut r, &mut src).unwrap();
    assert_eq!(section(&mut r, 0).unwrap(), big);

    let mut bad = r.get(INDEX).unwrap().to_vec();
    bad[9] ^= 1;
    r.put(INDEX, &bad).unwrap();
    let res = commit_from(&mut r, &mut Src::new(&CHANGE, 9));
    assert_eq!(res, Err(CommitError::IndexLost));
}

#[test]
fn parts_come_in_order_and_make_the_section() {
    let long: Vec<u8> = (0..700u32).map(|i| i as u8).collect();
    let mut r = ram();
    commit(&mut r, &[(0, &long), (1, b"")]).unwrap();
    for buf in [1, 64, 699, 700, 4000] {
        let (res, got) = parts(&mut r, 0, buf);
        assert_eq!(res, Ok(700));
        let mut all = Vec::new();
        for (at, part) in got {
            assert!(at == all.len() && (1..=buf).contains(&part.len()));
            all.extend(part);
        }
        assert_eq!(all, long);
    }
    assert_eq!(parts(&mut r, 1, 8), (Ok(0), vec![]));
    assert_eq!(parts(&mut r, 1, 0), (Ok(0), vec![]));
    assert_eq!(parts(&mut r, 0, 0), (Err(StoreError::NoSpace), vec![]));
    assert_eq!(parts(&mut r, 2, 8), (Err(StoreError::NotFound), vec![]));
    assert_eq!(parts(&mut r, 16, 8), (Err(StoreError::Io), vec![]));

    let mut buf = [0xEE; 16];
    // A call that is dropped half way: the last part is in the buffer until then.
    {
        struct Stall<'a>(&'a mut Ram);
        impl Storage for Stall<'_> {
            async fn read(&mut self, p: &str, o: u32, b: &mut [u8]) -> Result<usize, StoreError> {
                let n = self.0.read(p, o, b).await?;
                if p == SLOT_0A && o > 0 {
                    core::future::pending::<()>().await;
                }
                Ok(n)
            }
            async fn len(&mut self, p: &str) -> Result<u32, StoreError> {
                self.0.len(p).await
            }
            async fn write_atomic<W: WriteSource>(
                &mut self,
                _: &str,
                _: &mut W,
            ) -> Result<(), StoreError> {
                Err(StoreError::Io)
            }
            async fn write_in_place<W: WriteSource>(
                &mut self,
                _: &str,
                _: &mut W,
            ) -> Result<(), StoreError> {
                Err(StoreError::Io)
            }
            async fn write_at(&mut self, _: &str, _: u32, _: &[u8]) -> Result<(), StoreError> {
                Err(StoreError::Io)
            }
            async fn remove(&mut self, _: &str) -> Result<(), StoreError> {
                Err(StoreError::Io)
            }
            async fn format(&mut self) -> Result<(), StoreError> {
                Err(StoreError::Io)
            }
        }
        let mut stall = Stall(&mut r);
        let mut st = ExtStore::new(&mut stall);
        let mut read = core::pin::pin!(st.read_section_parts(G, 0, &mut buf, |_, _| {}));
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        assert!(read.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(buf, [0; 16], "dropped");
    buf = [0xEE; 16];
    block_on(ExtStore::new(&mut *r).read_section_parts(G, 0, &mut buf, |_, _| {})).unwrap();
    assert_eq!(buf, [0; 16], "nothing of the section stays");
}

#[test]
fn a_damaged_section_never_reaches_the_sink() {
    let mut flipped = OLD[0].to_vec();
    *flipped.last_mut().unwrap() ^= 1;
    for bad in [Some(&flipped[..]), Some(&OLD[0][..4]), Some(b""), None] {
        let mut r = seeded();
        match bad {
            Some(b) => r.put(SLOT_0A, b).unwrap(),
            None => block_on(r.remove(SLOT_0A)).unwrap(),
        }
        assert_eq!(parts(&mut r, 0, 3), (Err(StoreError::Corrupt), vec![]));
        assert_eq!(parts(&mut r, 1, 3).0, Ok(OLD[1].len()));
    }
}

/// The check that comes last: the first reading was good, the second one is not.
#[test]
fn a_fault_in_the_second_reading_is_an_error_after_the_parts() {
    /// Changes, or refuses, the read with this number.
    struct Flaky<'a>(&'a mut Ram, u32, bool);
    impl Storage for Flaky<'_> {
        async fn read(&mut self, p: &str, o: u32, b: &mut [u8]) -> Result<usize, StoreError> {
            let n = self.0.read(p, o, b).await?;
            if p == SLOT_0A {
                self.1 = self.1.wrapping_sub(1);
                if self.1 == u32::MAX {
                    if self.2 {
                        return Err(StoreError::Io);
                    }
                    b[0] ^= 1;
                }
            }
            Ok(n)
        }
        async fn len(&mut self, p: &str) -> Result<u32, StoreError> {
            self.0.len(p).await
        }
        async fn write_atomic<W: WriteSource>(
            &mut self,
            _: &str,
            _: &mut W,
        ) -> Result<(), StoreError> {
            Err(StoreError::Io)
        }
        async fn write_in_place<W: WriteSource>(
            &mut self,
            _: &str,
            _: &mut W,
        ) -> Result<(), StoreError> {
            Err(StoreError::Io)
        }
        async fn write_at(&mut self, _: &str, _: u32, _: &[u8]) -> Result<(), StoreError> {
            Err(StoreError::Io)
        }
        async fn remove(&mut self, _: &str) -> Result<(), StoreError> {
            Err(StoreError::Io)
        }
        async fn format(&mut self) -> Result<(), StoreError> {
            Err(StoreError::Io)
        }
    }
    // 8 bytes in parts of 4: two reads each time.
    for refuse in [false, true] {
        for at in 0..5 {
            let mut r = seeded();
            let mut got = Vec::new();
            let mut buf = [0; 4];
            let mut f = Flaky(&mut r, at, refuse);
            let mut st = ExtStore::new(&mut f);
            let res = block_on(
                st.read_section_parts(G, 0, &mut buf, |_, part| got.extend_from_slice(part)),
            );
            match at {
                // The first reading is repeated.
                0 | 1 => assert_eq!((res, &got[..]), (Ok(8), OLD[0])),
                // Not lost, so not `Corrupt`; and no part twice.
                2 | 3 => {
                    assert_eq!(res, Err(StoreError::Io), "read {at}, {refuse}");
                    assert!(got.len() <= 8);
                }
                _ => assert_eq!((res, &got[..]), (Ok(8), OLD[0])),
            }
        }
    }
}
