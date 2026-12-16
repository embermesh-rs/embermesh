//! The write plan of a full restore: `full.bin` is cut into chunks of data to write and runs of
//! erased flash to erase.
//!
//! Observed on a 16 MB RAK3112: one `espflash write-bin` of the whole image stopped with
//! `Timeout while running FlashDeflData` at 0x7e8000, in the erased tail of the image. The 8 MB
//! XIAO image did not hit it. The cause is not confirmed, and this has not been verified on
//! hardware yet.
//!
//! What `espflash` 4.7 does: it deflates the whole file, and gives each `FlashDeflData` block a
//! limit of `max(10 s, 40 s/MB x decoded size of the block)`, the size being what the host-side
//! decoder has produced since the previous block (`CommandType::timeout_for_size` in `command.rs`,
//! `flash_target/esp32.rs`). A run of `0xFF` deflates about 1000 to 1. A likely mechanism is that
//! the decoder's output lags the stub's, so a block is measured at a small size (the 10 s floor)
//! while the stub is still writing the megabytes of an earlier one. Whatever the mechanism, the
//! plan removes the long runs and bounds what any one command stands for: a run of `0xFF` is
//! erased (the erase leaves exactly what the image holds), and the rest is written in chunks of at
//! most [`CHUNK`] bytes.
//!
//! Every step starts and ends on a 4 KiB sector (the last data step ends where the image ends), so
//! no step's erase reaches into another's, and the steps together cover the whole image.

/// The flash sector: what a write erases and an erase is a whole number of.
pub const SECTOR: usize = 0x1000;
/// The most bytes of one write (`write-bin`): small enough that the work behind one deflate block
/// stays well inside `espflash`'s time limits, large enough that the per-command cost does not
/// matter. A multiple of the 16 KiB flash write block.
pub const CHUNK: usize = 0x8_0000;
/// The most bytes of one erase.
pub const MAX_ERASE: usize = 0x10_0000;
/// A run of this many erased sectors (16 KiB) or more is erased instead of written. A shorter
/// run stays inside the data around it, where it costs nothing.
pub const MIN_BLANK_SECTORS: usize = 4;

/// One step of a restore, with `addr` relative to the start of the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Erase `len` bytes (the image holds `0xFF` there).
    Erase {
        /// First byte.
        addr: usize,
        /// Length in bytes.
        len: usize,
    },
    /// Write `len` bytes of the image.
    Write {
        /// First byte.
        addr: usize,
        /// Length in bytes.
        len: usize,
    },
}

impl Step {
    /// The first byte of the step.
    pub fn addr(&self) -> usize {
        match *self {
            Step::Erase { addr, .. } | Step::Write { addr, .. } => addr,
        }
    }

    /// The length of the step.
    pub fn len(&self) -> usize {
        match *self {
            Step::Erase { len, .. } | Step::Write { len, .. } => len,
        }
    }

    /// One past the last byte of the step.
    pub fn end(&self) -> usize {
        self.addr() + self.len()
    }
}

/// Plans the restore of `image`: ordered, adjacent, non-overlapping steps that cover it all. An
/// empty image has an empty plan.
pub fn plan(image: &[u8]) -> Vec<Step> {
    // Whole sectors of 0xFF; a partial last sector is data (an erase would reach past the image).
    let blank: Vec<bool> = image
        .chunks(SECTOR)
        .map(|s| s.len() == SECTOR && s.iter().all(|b| *b == 0xFF))
        .collect();
    // Maximal runs of equal blankness, as (blank, first sector, sector count).
    let mut runs: Vec<(bool, usize, usize)> = Vec::new();
    for (i, &b) in blank.iter().enumerate() {
        match runs.last_mut() {
            Some((kind, _, n)) if *kind == b => *n += 1,
            _ => runs.push((b, i, 1)),
        }
    }
    // A short blank run is data; neighbours of data merge.
    let mut segs: Vec<(bool, usize, usize)> = Vec::new();
    for (b, first, n) in runs {
        let erase = b && n >= MIN_BLANK_SECTORS;
        match segs.last_mut() {
            Some((kind, _, m)) if *kind == erase => *m += n,
            _ => segs.push((erase, first, n)),
        }
    }
    let mut steps = Vec::new();
    for (erase, first, n) in segs {
        let start = first * SECTOR;
        let end = ((first + n) * SECTOR).min(image.len());
        let step = if erase { MAX_ERASE } else { CHUNK };
        let mut at = start;
        while at < end {
            let len = step.min(end - at);
            steps.push(if erase {
                Step::Erase { addr: at, len }
            } else {
                Step::Write { addr: at, len }
            });
            at += len;
        }
    }
    steps
}

/// The first byte at which `want` and `got` differ (a length difference counts), rounded down to
/// its sector, or `None` when they are equal.
pub fn first_difference(want: &[u8], got: &[u8]) -> Option<usize> {
    let at = want
        .iter()
        .zip(got)
        .position(|(a, b)| a != b)
        .or_else(|| (want.len() != got.len()).then_some(want.len().min(got.len())))?;
    Some(at - at % SECTOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic 16 MB flash: data at the start, a hole, more data, and an erased tail.
    fn image16() -> Vec<u8> {
        let mut v = vec![0xFFu8; 0x100_0000];
        for (i, b) in v[..0x20_0000].iter_mut().enumerate() {
            *b = (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[2] | 1;
        }
        v[0x7E_0000..0x7E_8000].fill(0x5A);
        v[0xF9_C000..0x100_0000].fill(0xA5);
        v
    }

    fn check_covers(image: &[u8], steps: &[Step]) {
        let mut at = 0;
        for s in steps {
            assert_ne!(s.len(), 0);
            assert_eq!(s.addr(), at, "gap or overlap: {steps:?}");
            assert!(s.addr().is_multiple_of(SECTOR), "{s:?}");
            assert!(
                s.end() == image.len() || s.end().is_multiple_of(SECTOR),
                "{s:?}"
            );
            match s {
                Step::Erase { len, .. } => {
                    assert!(*len <= MAX_ERASE && len.is_multiple_of(SECTOR));
                    assert!(image[s.addr()..s.end()].iter().all(|b| *b == 0xFF));
                }
                Step::Write { len, .. } => assert!(*len <= CHUNK),
            }
            at = s.end();
        }
        assert_eq!(at, image.len());
    }

    /// Applies the plan to a flash holding `old` and returns the result.
    fn apply(image: &[u8], steps: &[Step], old: u8) -> Vec<u8> {
        let mut flash = vec![old; image.len()];
        for s in steps {
            match s {
                Step::Erase { .. } => flash[s.addr()..s.end()].fill(0xFF),
                Step::Write { .. } => {
                    flash[s.addr()..s.end()].copy_from_slice(&image[s.addr()..s.end()]);
                }
            }
        }
        flash
    }

    #[test]
    fn a_16_mb_image_is_written_in_chunks_and_its_erased_runs_are_erased() {
        let image = image16();
        let steps = plan(&image);
        check_covers(&image, &steps);
        assert_eq!(apply(&image, &steps, 0x00), image);
        // The head is data: 2 MiB in 512 KiB chunks.
        assert_eq!(
            steps[0],
            Step::Write {
                addr: 0,
                len: CHUNK
            }
        );
        // The hole after it is erased, and the erased run before 0x7E0000 and after 0x7E8000
        // is never written.
        let written: usize = steps
            .iter()
            .filter(|s| matches!(s, Step::Write { .. }))
            .map(Step::len)
            .sum();
        assert_eq!(written, 0x20_0000 + 0x8000 + 0x6_4000);
        assert!(steps.iter().any(|s| matches!(
            s,
            Step::Erase {
                addr: 0x7E_8000,
                ..
            }
        )));
        // No write is longer than a chunk, none is all 0xFF over a long stretch.
        for s in &steps {
            if let Step::Write { .. } = s {
                let d = &image[s.addr()..s.end()];
                assert!(
                    d.chunks(SECTOR * MIN_BLANK_SECTORS)
                        .all(|c| c.iter().any(|b| *b != 0xFF))
                );
            }
        }
    }

    #[test]
    fn the_plan_reproduces_the_image_over_any_old_content() {
        let image = image16();
        let steps = plan(&image);
        for old in [0x00, 0x77, 0xFF] {
            assert!(apply(&image, &steps, old) == image);
        }
    }

    #[test]
    fn empty_and_all_blank_images() {
        assert!(plan(&[]).is_empty());
        let blank = vec![0xFFu8; 3 * MAX_ERASE];
        let steps = plan(&blank);
        assert_eq!(steps.len(), 3);
        assert!(
            steps
                .iter()
                .all(|s| matches!(s, Step::Erase { len: MAX_ERASE, .. }))
        );
        check_covers(&blank, &steps);
    }

    #[test]
    fn a_short_blank_run_stays_inside_the_data() {
        let mut image = vec![0x11u8; 0x10_0000];
        // Three erased sectors, one fewer than the threshold: written.
        image[0x4000..0x4000 + 3 * SECTOR].fill(0xFF);
        let steps = plan(&image);
        assert!(steps.iter().all(|s| matches!(s, Step::Write { .. })));
        check_covers(&image, &steps);
        // Four erased sectors: erased, and the data around them is written.
        image[0x4000..0x4000 + 4 * SECTOR].fill(0xFF);
        let steps = plan(&image);
        check_covers(&image, &steps);
        assert!(steps.contains(&Step::Erase {
            addr: 0x4000,
            len: 4 * SECTOR
        }));
        assert_eq!(
            steps[0],
            Step::Write {
                addr: 0,
                len: 0x4000
            }
        );
        assert_eq!(apply(&image, &steps, 0x00), image);
    }

    #[test]
    fn a_partial_last_sector_is_written_not_erased() {
        let mut image = vec![0xFFu8; 8 * SECTOR + 100];
        image[0] = 1;
        let steps = plan(&image);
        check_covers(&image, &steps);
        let last = steps.last().unwrap();
        assert!(matches!(last, Step::Write { .. }));
        assert_eq!(last.end(), image.len());
        assert_eq!(apply(&image, &steps, 0x33), image);
    }

    #[test]
    fn data_is_cut_at_the_chunk_size_on_a_sector() {
        let image = vec![0x42u8; CHUNK * 2 + SECTOR];
        let steps = plan(&image);
        assert_eq!(
            steps,
            [
                Step::Write {
                    addr: 0,
                    len: CHUNK
                },
                Step::Write {
                    addr: CHUNK,
                    len: CHUNK
                },
                Step::Write {
                    addr: 2 * CHUNK,
                    len: SECTOR
                },
            ]
        );
    }

    #[test]
    fn a_difference_is_named_by_its_sector() {
        let a = vec![7u8; 4 * SECTOR];
        let mut b = a.clone();
        assert_eq!(first_difference(&a, &b), None);
        b[2 * SECTOR + 17] ^= 1;
        assert_eq!(first_difference(&a, &b), Some(2 * SECTOR));
        assert_eq!(first_difference(&a, &a[..SECTOR + 5]), Some(SECTOR));
    }
}
