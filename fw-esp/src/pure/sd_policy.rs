//! The T-Deck storage task's pure parts: the rollback-counter table kept in the node's internal
//! flash (`/sd_ctr`), and the timing rules for journal flushes, manifest checkpoints and counter
//! writes.
//!
//! `/sd_ctr` is an EmberMesh-only file. It maps a card folder's id (16 bytes, from the folder's
//! plaintext header) to the highest manifest counter the node has seen committed on that card. A
//! card whose manifest is older than its entry was rolled back (an older copy put back); the store
//! then waits for the user. Layout: `"EMC1" | count u8 | count * (card_id[16] | counter u64 LE)`,
//! the most recently used entry last. A damaged file reads as an empty table.

use heapless::Vec;

/// The file in the node's internal flash.
pub const PATH: &str = "/sd_ctr";
/// The file's first four bytes.
pub const MAGIC: [u8; 4] = *b"EMC1";
/// Cards remembered; the least recently used one goes when a new card comes.
pub const ENTRIES: usize = 8;
/// Bytes of one entry.
pub const ENTRY_LEN: usize = 24;
/// Bytes of a full file.
pub const FILE_MAX: usize = 5 + ENTRIES * ENTRY_LEN;

/// Journal records written in one flush (one store step).
pub const FLUSH_RECORDS: usize = 8;
/// The oldest waiting record is written at the latest this long after it was queued, ms.
pub const FLUSH_AGE_MS: u32 = 2_000;
/// Waiting records are written once the UI has had no input for this long, ms.
pub const FLUSH_UI_IDLE_MS: u32 = 300;
/// While new records come in, the manifest is committed this often, ms.
pub const CHECKPOINT_MS: u32 = 5 * 60_000;
/// `/sd_ctr` is written at most this often, ms (each write masks interrupts for tens of ms).
pub const CTR_WRITE_MS: u32 = 10 * 60_000;

/// One card's counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The card folder's id.
    pub card_id: [u8; 16],
    /// The highest committed manifest counter seen on it.
    pub counter: u64,
}

/// The table of `/sd_ctr`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CtrTable {
    entries: Vec<Entry, ENTRIES>,
}

impl CtrTable {
    /// An empty table.
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Reads a file's bytes; anything malformed gives an empty table.
    pub fn parse(b: &[u8]) -> Self {
        let mut t = Self::new();
        if b.len() < 5 || b[..4] != MAGIC {
            return t;
        }
        let n = usize::from(b[4]);
        if n > ENTRIES || b.len() != 5 + n * ENTRY_LEN {
            return t;
        }
        for e in b[5..].chunks_exact(ENTRY_LEN) {
            let mut card_id = [0u8; 16];
            card_id.copy_from_slice(&e[..16]);
            let mut c = [0u8; 8];
            c.copy_from_slice(&e[16..]);
            // Cannot fail: n <= ENTRIES.
            let _ = t.entries.push(Entry {
                card_id,
                counter: u64::from_le_bytes(c),
            });
        }
        t
    }

    /// Writes the file into `out`; returns its length.
    pub fn encode(&self, out: &mut [u8; FILE_MAX]) -> usize {
        out[..4].copy_from_slice(&MAGIC);
        out[4] = self.entries.len() as u8;
        let mut at = 5;
        for e in &self.entries {
            out[at..at + 16].copy_from_slice(&e.card_id);
            out[at + 16..at + ENTRY_LEN].copy_from_slice(&e.counter.to_le_bytes());
            at += ENTRY_LEN;
        }
        at
    }

    /// The counter recorded for `card_id` (0 when unknown).
    pub fn get(&self, card_id: &[u8; 16]) -> u64 {
        self.entries
            .iter()
            .find(|e| &e.card_id == card_id)
            .map_or(0, |e| e.counter)
    }

    /// Records `counter` for `card_id`. A counter never goes down here (only
    /// [`set`](Self::set) lowers one, after the user accepted an older card). Returns whether
    /// the table changed.
    pub fn note(&mut self, card_id: &[u8; 16], counter: u64) -> bool {
        if self.get(card_id) >= counter && self.entries.iter().any(|e| &e.card_id == card_id) {
            return false;
        }
        self.set(card_id, counter);
        true
    }

    /// Sets `card_id`'s counter (also lower than before) and makes it the most recently used
    /// entry; the least recently used entry goes when the table is full.
    pub fn set(&mut self, card_id: &[u8; 16], counter: u64) {
        if let Some(i) = self.entries.iter().position(|e| &e.card_id == card_id) {
            self.entries.remove(i);
        } else if self.entries.is_full() {
            self.entries.remove(0);
        }
        // Cannot fail: there is room now.
        let _ = self.entries.push(Entry {
            card_id: *card_id,
            counter,
        });
    }

    /// Entries in the table.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the table is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Milliseconds from `a` to `b` on the 64-bit millisecond clock (it never wraps): 0 when `b` is
/// before `a` (a time stored by another task after `b` was read), [`u32::MAX`] when more than
/// 49 days passed.
pub fn since(a: u64, b: u64) -> u32 {
    u32::try_from(b.saturating_sub(a)).unwrap_or(u32::MAX)
}

/// Whether waiting journal records should be written now: a full batch, the oldest waiting
/// [`FLUSH_AGE_MS`], or the UI idle for [`FLUSH_UI_IDLE_MS`].
pub fn flush_due(waiting: usize, oldest_age_ms: u32, ui_idle_ms: u32) -> bool {
    waiting >= FLUSH_RECORDS
        || (waiting > 0 && (oldest_age_ms >= FLUSH_AGE_MS || ui_idle_ms >= FLUSH_UI_IDLE_MS))
}

/// Whether the manifest should be committed: records were appended since the last commit and
/// [`CHECKPOINT_MS`] passed since it.
pub fn checkpoint_due(appended: bool, last_ms: u64, now_ms: u64) -> bool {
    appended && since(last_ms, now_ms) >= CHECKPOINT_MS
}

/// Whether `/sd_ctr` may be written: the table changed since the last write, and the last write
/// (if any this boot) is [`CTR_WRITE_MS`] ago.
pub fn ctr_write_due(changed: bool, last_write_ms: Option<u64>, now_ms: u64) -> bool {
    changed && last_write_ms.is_none_or(|t| since(t, now_ms) >= CTR_WRITE_MS)
}

/// Bytes to whole MB (10^6, as card makers count), saturating.
pub fn mb(bytes: u64) -> u32 {
    u32::try_from(bytes / 1_000_000).unwrap_or(u32::MAX)
}

/// Progress in percent of `done` out of an `estimate`, held at 99 until the job ends.
pub fn pct(done: u64, estimate: u64) -> u8 {
    if estimate == 0 {
        return 0;
    }
    (done.saturating_mul(100) / estimate).min(99) as u8
}

/// The display counts as busy for this long after its last strip, ms: the frames of a scroll or a
/// redraw come closer together than this.
pub const DISPLAY_QUIET_MS: u32 = 100;
/// While the display is busy, background card work pauses at least this long between steps, ms.
pub const COUNT_PACE_MS: u32 = 25;

/// The shortest pause between two steps of background card work, us.
pub const STEP_PAUSE_MIN_US: u32 = 1_000;
/// The longest pause after a step of background card work, us: one slow step (a card that
/// programs for its full 500 ms) does not hold up the next pass for as long again.
pub const STEP_PAUSE_MAX_US: u32 = 250_000;

/// How long the storage task sleeps after a step of background card work (the free-space count,
/// a snapshot, a segment preallocation) that took `step_us`: about as long as the step, so the
/// work takes at most about half of the main executor's time. A yield is not enough: the
/// executor then never goes idle, so the threads below it get no time at all, and every other
/// task on it waits for a step each time it yields.
///
/// While the display draws (its last strip less than [`DISPLAY_QUIET_MS`] ago) the pause is at
/// least [`COUNT_PACE_MS`]: the display task yields between the strips of a frame, and a step in
/// each gap made a full frame take about 0.6 s instead of 0.07 s.
pub fn step_pause_us(step_us: u64, since_display_ms: u32) -> u32 {
    let pause = u32::try_from(step_us)
        .unwrap_or(u32::MAX)
        .clamp(STEP_PAUSE_MIN_US, STEP_PAUSE_MAX_US);
    if since_display_ms < DISPLAY_QUIET_MS {
        pause.max(COUNT_PACE_MS * 1000)
    } else {
        pause
    }
}

/// Whether something waits for the free-space count to end: a command of the user, or journal
/// records that cannot be written before it (`in_place` false: the next one needs new clusters,
/// and an allocation starts the count over).
pub fn count_awaited(command_waits: bool, records: usize, in_place: bool) -> bool {
    command_waits || (records > 0 && !in_place)
}

/// How long the storage task sleeps after a step of the free-space count, us. Normally
/// [`step_pause_us`]. While something waits for the count to end (`awaited`, see
/// [`count_awaited`]), the count goes as fast as it can: [`COUNT_PACE_MS`] while the display
/// draws, else 0 (a yield).
pub fn count_pause_us(step_us: u64, since_display_ms: u32, awaited: bool) -> u32 {
    if !awaited {
        step_pause_us(step_us, since_display_ms)
    } else if since_display_ms < DISPLAY_QUIET_MS {
        COUNT_PACE_MS * 1000
    } else {
        0
    }
}

/// Writes the waiting records in order, dropping each from `pending` as soon as `write` reports
/// it on the card (`true`). `write` returning `false` (not now) or an error ends it; that record
/// and the ones behind it stay, in order. So after an error, when the reopened store recovers
/// the slots already written, none of those is written a second time.
pub fn write_waiting<T, E, const N: usize>(
    pending: &mut Vec<T, N>,
    mut write: impl FnMut(&T) -> Result<bool, E>,
) -> Result<(), E> {
    while let Some(r) = pending.first() {
        if !write(r)? {
            break;
        }
        pending.remove(0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_records_are_written_once_and_in_order() {
        // The card takes `room` records in place, then needs the count to end; it fails at the
        // attempts in `fail_at`.
        for room in 0..=12 {
            for fail_at in 0..=12 {
                let mut bridge = 0..12u32;
                let mut pending: Vec<u32, 4> = Vec::new();
                let mut card = std::vec::Vec::new();
                let (mut tries, mut errors) = (0, 0);
                let mut counted = false;
                for round in 0..20 {
                    while !pending.is_full()
                        && let Some(r) = bridge.next()
                    {
                        pending.push(r).unwrap();
                    }
                    counted |= round == 10;
                    let r = write_waiting(&mut pending, |&r| {
                        if !counted && card.len() >= room {
                            return Ok(false);
                        }
                        tries += 1;
                        if tries == fail_at {
                            return Err(());
                        }
                        card.push(r);
                        Ok(true)
                    });
                    errors += u32::from(r.is_err());
                    if round == 9 {
                        assert_eq!(card.len(), room, "the rest waits for the count");
                    }
                }
                assert_eq!(card, (0..12).collect::<std::vec::Vec<_>>());
                assert_eq!(errors, u32::from(fail_at > 0));
                assert!(pending.is_empty());
            }
        }
    }

    #[test]
    fn a_record_not_written_stays_with_the_ones_behind_it() {
        let mut pending: Vec<u32, 4> = Vec::from_slice(&[1, 2, 3, 4]).unwrap();
        assert_eq!(
            write_waiting(&mut pending, |&r| if r < 3 { Ok(true) } else { Err(r) }),
            Err(3)
        );
        assert_eq!(pending, [3, 4]);
        assert_eq!(write_waiting(&mut pending, |_| Ok::<_, ()>(false)), Ok(()));
        assert_eq!(pending, [3, 4]);
        let mut none: Vec<u32, 4> = Vec::new();
        let asked = write_waiting(&mut none, |_| -> Result<bool, ()> { panic!("no record") });
        assert_eq!(asked, Ok(()));
    }

    #[test]
    fn background_steps_pause_about_as_long_as_they_took() {
        let quiet = DISPLAY_QUIET_MS;
        assert_eq!(step_pause_us(0, quiet), STEP_PAUSE_MIN_US, "never a yield");
        assert_eq!(step_pause_us(999, quiet), STEP_PAUSE_MIN_US);
        assert_eq!(step_pause_us(1_001, quiet), 1_001);
        assert_eq!(step_pause_us(5_000, u32::MAX), 5_000);
        assert_eq!(step_pause_us(169_000, quiet), 169_000);
        assert_eq!(step_pause_us(250_001, quiet), STEP_PAUSE_MAX_US);
        assert_eq!(
            step_pause_us(u64::from(u32::MAX) + 1, quiet),
            STEP_PAUSE_MAX_US
        );
        assert_eq!(step_pause_us(u64::MAX, quiet), STEP_PAUSE_MAX_US);
    }

    #[test]
    fn background_steps_leave_more_room_while_the_display_draws() {
        let pace = COUNT_PACE_MS * 1000;
        assert_eq!(step_pause_us(0, 0), pace);
        assert_eq!(step_pause_us(5_000, DISPLAY_QUIET_MS - 1), pace);
        assert_eq!(step_pause_us(5_000, DISPLAY_QUIET_MS), 5_000);
        assert_eq!(step_pause_us(40_000, 0), 40_000, "a long step still counts");
        // A strip "in the future" reads as 0 ms ago, so busy.
        assert_eq!(step_pause_us(5_000, since(1000, 900)), pace);
        // The pace leaves the display most of the time: a step of a few ms per pace.
        const { assert!(COUNT_PACE_MS >= 20 && DISPLAY_QUIET_MS > COUNT_PACE_MS) };
    }

    #[test]
    fn the_count_is_awaited_by_commands_and_by_records_that_need_clusters() {
        assert!(!count_awaited(false, 0, true));
        assert!(!count_awaited(false, 0, false), "nothing waits");
        assert!(!count_awaited(false, 256, true), "written during the count");
        assert!(count_awaited(false, 1, false));
        assert!(count_awaited(true, 0, true));
    }

    #[test]
    fn the_count_hurries_only_while_awaited() {
        for step in [0, 4_000, 169_000, u64::MAX] {
            for shown in [0, DISPLAY_QUIET_MS - 1, DISPLAY_QUIET_MS, u32::MAX] {
                assert_eq!(
                    count_pause_us(step, shown, false),
                    step_pause_us(step, shown)
                );
            }
        }
        assert_eq!(count_pause_us(4_000, DISPLAY_QUIET_MS, true), 0, "a yield");
        assert_eq!(count_pause_us(u64::MAX, u32::MAX, true), 0);
        assert_eq!(
            count_pause_us(4_000, DISPLAY_QUIET_MS - 1, true),
            COUNT_PACE_MS * 1000,
            "the display still comes first"
        );
    }

    fn id(n: u8) -> [u8; 16] {
        [n; 16]
    }

    #[test]
    fn table_roundtrips() {
        let mut t = CtrTable::new();
        assert!(t.is_empty());
        let mut out = [0u8; FILE_MAX];
        let n = t.encode(&mut out);
        assert_eq!(n, 5);
        assert_eq!(CtrTable::parse(&out[..n]), t);
        t.set(&id(1), 7);
        t.set(&id(2), u64::MAX);
        let n = t.encode(&mut out);
        assert_eq!(n, 5 + 2 * ENTRY_LEN);
        let back = CtrTable::parse(&out[..n]);
        assert_eq!(back, t);
        assert_eq!(back.get(&id(1)), 7);
        assert_eq!(back.get(&id(2)), u64::MAX);
        assert_eq!(back.get(&id(3)), 0, "unknown card");
    }

    #[test]
    fn damaged_files_read_as_empty() {
        let mut t = CtrTable::new();
        t.set(&id(1), 7);
        let mut out = [0u8; FILE_MAX];
        let n = t.encode(&mut out);
        let good = &out[..n];
        assert_eq!(CtrTable::parse(&[]), CtrTable::new());
        assert_eq!(CtrTable::parse(&good[..4]), CtrTable::new());
        assert_eq!(CtrTable::parse(&good[..n - 1]), CtrTable::new(), "short");
        let mut long = good.to_vec();
        long.push(0);
        assert_eq!(CtrTable::parse(&long), CtrTable::new(), "long");
        let mut bad = good.to_vec();
        bad[0] = b'X';
        assert_eq!(CtrTable::parse(&bad), CtrTable::new(), "magic");
        let mut many = [0u8; 5 + 9 * ENTRY_LEN];
        many[..4].copy_from_slice(&MAGIC);
        many[4] = 9;
        assert_eq!(CtrTable::parse(&many), CtrTable::new(), "too many entries");
    }

    #[test]
    fn note_only_raises_and_set_can_lower() {
        let mut t = CtrTable::new();
        assert!(t.note(&id(1), 0), "a new card is recorded, even at 0");
        assert!(!t.note(&id(1), 0));
        assert!(t.note(&id(1), 5));
        assert!(!t.note(&id(1), 4), "never lowered by note");
        assert_eq!(t.get(&id(1)), 5);
        t.set(&id(1), 2);
        assert_eq!(t.get(&id(1)), 2, "an accepted rollback lowers it");
    }

    #[test]
    fn least_recently_used_card_goes() {
        let mut t = CtrTable::new();
        for n in 0..ENTRIES as u8 {
            t.note(&id(n), u64::from(n) + 1);
        }
        assert_eq!(t.len(), ENTRIES);
        // Card 0 used again: card 1 is now the oldest.
        t.note(&id(0), 50);
        t.note(&id(100), 1);
        assert_eq!(t.len(), ENTRIES);
        assert_eq!(t.get(&id(0)), 50);
        assert_eq!(t.get(&id(1)), 0, "evicted");
        assert_eq!(t.get(&id(100)), 1);
        let mut out = [0u8; FILE_MAX];
        let n = t.encode(&mut out);
        assert_eq!(n, FILE_MAX);
        assert_eq!(CtrTable::parse(&out[..n]), t);
    }

    #[test]
    fn flush_rules() {
        assert!(!flush_due(0, 99_999, 99_999), "nothing waits");
        assert!(flush_due(8, 0, 0), "a full batch");
        assert!(flush_due(9, 0, 0));
        assert!(!flush_due(7, 1_999, 299));
        assert!(flush_due(1, 2_000, 0), "the oldest waited 2 s");
        assert!(flush_due(1, 0, 300), "the UI is idle");
    }

    #[test]
    fn checkpoint_and_counter_write_rules() {
        let ck = u64::from(CHECKPOINT_MS);
        let cw = u64::from(CTR_WRITE_MS);
        assert!(!checkpoint_due(false, 0, ck * 3));
        assert!(!checkpoint_due(true, 1000, 1000 + ck - 1));
        assert!(checkpoint_due(true, 1000, 1000 + ck));
        // Past the 32-bit clock's wrap (49.7 days).
        let wrap = u64::from(u32::MAX);
        assert!(checkpoint_due(true, wrap - 10, wrap + ck));
        assert!(!checkpoint_due(true, wrap - 10, wrap + 1));
        assert!(ctr_write_due(true, None, 0), "the first write of a boot");
        assert!(!ctr_write_due(false, None, 0));
        assert!(!ctr_write_due(true, Some(5), 5 + cw - 1));
        assert!(ctr_write_due(true, Some(5), 5 + cw));
        assert_eq!(since(10, 5), 0, "a time in the future");
        assert_eq!(since(5, 5), 0);
        assert_eq!(since(5, 10), 5);
    }

    #[test]
    fn a_stamp_older_than_24_8_days_still_reads_as_old() {
        // The old 32-bit `since` read anything over 2^31 ms (24.8 days) as "in the future", so
        // 0: an idle UI read as busy and a due checkpoint as not due, for another 24.8 days.
        let sign = 1u64 << 31;
        assert_eq!(since(1000, 1000 + sign + 5), (sign + 5) as u32);
        assert!(checkpoint_due(true, 1000, 1000 + sign + 5));
        assert!(ctr_write_due(true, Some(1000), 1000 + sign + 5));
        assert!(flush_due(1, since(1000, 1000 + sign), 0));
        assert_eq!(
            step_pause_us(5_000, since(1000, 1000 + sign)),
            5_000,
            "the display is quiet"
        );
        // Past 49.7 days the count saturates instead of wrapping to a small number.
        assert_eq!(since(0, 1u64 << 32), u32::MAX);
        assert_eq!(since(7, u64::MAX), u32::MAX);
        assert!(checkpoint_due(true, 0, 1u64 << 40));
    }

    #[test]
    fn sizes_and_progress() {
        assert_eq!(mb(0), 0);
        assert_eq!(mb(31_914_983_424), 31_914);
        assert_eq!(mb(u64::MAX), u32::MAX);
        assert_eq!(pct(0, 0), 0);
        assert_eq!(pct(50, 100), 50);
        assert_eq!(pct(100, 100), 99, "held below 100 until the end");
        assert_eq!(pct(500, 100), 99);
    }
}
