//! The T-Deck storage task's pure parts: the rollback-counter table kept in the node's internal
//! flash (`/sd_ctr`), and the timing rules for journal flushes, manifest checkpoints, counter
//! writes, and a card that takes no writes.
//!
//! `/sd_ctr` is an EmberMesh-only file. It maps a card folder's id (16 bytes, from the folder's
//! plaintext header) to the highest manifest counter the node has seen committed on that card. A
//! card whose manifest is older than its entry was rolled back (an older copy put back); the store
//! then waits for the user. Layout: `"EMC1" | count u8 | count * (card_id[16] | counter u64 LE)`,
//! the most recently used entry last. A damaged file reads as an empty table.

use em_ui::model::{StorageState, StorageStatus};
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

/// The pauses before the next try after a write to the card failed, ms: each failure closes the
/// store, and to open and count it again takes many reads. The last one stays.
pub const WRITE_RETRY_MS: [u32; 4] = [2_000, 10_000, 60_000, 5 * 60_000];

/// While writes pause, the card is asked this often whether it still answers, ms.
pub const LOOK_MS: u32 = 5_000;

/// What the storage task writes on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    /// Journal records.
    Record,
    /// Everything that ends in a commit of the manifest.
    Index,
}

/// When the storage task may write again after a write failed. It outlives the openings of the
/// store. Until then the store is open for reading and the records wait in memory. The saves of
/// apps do not ask here: an app stops after a few failures of its own.
#[derive(Debug, Default)]
pub struct WriteRetry {
    /// What failed last, how often in a row, and when it may be tried again.
    failed: Option<(Write, usize, u64)>,
    /// The card of the last opening.
    card: Option<[u8; 16]>,
    /// When the card was last asked, or failed.
    looked: u64,
}

impl WriteRetry {
    /// No write has failed.
    pub const fn new() -> Self {
        Self {
            failed: None,
            card: None,
            looked: 0,
        }
    }

    /// The store on this card is open. Another card starts afresh.
    pub fn opened(&mut self, card: [u8; 16]) {
        if self.card.replace(card) != Some(card) {
            self.failed = None;
        }
    }

    /// The card failed when it was started or read. `silent`: nothing answered. Then it was taken
    /// out, or put in again, or it is another one, and what comes next starts afresh. Any other
    /// error, such as a card still busy with the write that failed, is of the same card, and the
    /// pauses go on.
    pub fn card_failed(&mut self, silent: bool) {
        if silent {
            self.failed = None;
        }
    }

    /// Whether to ask the card now if it still answers. Nothing else would, during a pause.
    /// `true` once every [`LOOK_MS`].
    pub fn look(&mut self, now_ms: u64) -> bool {
        let due = self.wait_ms(now_ms) > 0 && since(self.looked, now_ms) >= LOOK_MS;
        if due {
            self.looked = now_ms;
        }
        due
    }

    /// How long nothing is to be done during a pause, ms: until its end or the next look.
    pub fn idle_ms(&self, now_ms: u64) -> u32 {
        let look = LOOK_MS.saturating_sub(since(self.looked, now_ms));
        self.wait_ms(now_ms).min(look)
    }

    /// A write failed, and none like it has worked since.
    pub fn is_failing(&self) -> bool {
        self.failed.is_some()
    }

    /// How long no write may be tried, ms.
    pub fn wait_ms(&self, now_ms: u64) -> u32 {
        self.failed.map_or(0, |(_, _, at)| since(now_ms, at))
    }

    /// Whether to write now. `app_waits`: a write for an app waits. After a failure it goes first:
    /// another one would close the store before the app's turn, every time.
    pub fn may_write(&self, app_waits: bool, now_ms: u64) -> bool {
        self.wait_ms(now_ms) == 0 && !(self.is_failing() && app_waits)
    }

    /// A write failed.
    pub fn failed(&mut self, what: Write, now_ms: u64) {
        let n = self.failed.map_or(0, |(_, n, _)| n);
        let pause = WRITE_RETRY_MS[n.min(WRITE_RETRY_MS.len() - 1)];
        let at = now_ms.saturating_add(u64::from(pause));
        self.failed = Some((what, n.saturating_add(1), at));
        self.looked = now_ms;
    }

    /// A write worked. It ends the pauses if it is of the kind that failed: on a card with one bad
    /// block in the manifest, records can be written and commits still fail.
    pub fn worked(&mut self, what: Write) {
        self.failed.take_if(|f| f.0 == what);
    }
}

/// How many opens of the card try to read the message history after a start.
const HISTORY_TRIES: u8 = 3;

/// Whether to read the message history when the card is opened. It is read once after a start. A
/// card error ends the session, so the next open tries again, but not for ever: at a spot that
/// can never be read the store would not get ready.
#[derive(Debug)]
pub struct HistoryLoad {
    tries_left: u8,
}

impl HistoryLoad {
    /// Not read yet.
    pub const fn new() -> Self {
        Self {
            tries_left: HISTORY_TRIES,
        }
    }

    /// Whether to read it now.
    pub fn is_due(&self) -> bool {
        self.tries_left > 0
    }

    /// The read ended, or there is no memory for it: not again until a restart.
    pub fn done(&mut self) {
        self.tries_left = 0;
    }

    /// The card failed on the way. `true` when that was the last try: what was read is used then.
    pub fn failed(&mut self) -> bool {
        self.tries_left = self.tries_left.saturating_sub(1);
        self.tries_left == 0
    }
}

impl Default for HistoryLoad {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether the card is full, as the user is told: once, until there is more room than there was
/// when a write did not fit. A small write can come and go meanwhile.
#[derive(Debug, Default)]
pub struct FullCard {
    /// The most bytes that were free when a write did not fit.
    free: Option<u64>,
}

impl FullCard {
    /// Nothing found the card full.
    pub const fn new() -> Self {
        Self { free: None }
    }

    /// A write did not fit while `free` bytes were free.
    pub fn found(&mut self, free: u64) {
        self.free = Some(self.free.map_or(free, |f| f.max(free)));
    }

    /// The card has `free` bytes free. `true` when that ends the full card: what was skipped may be
    /// written now.
    pub fn made_room(&mut self, free: u64) -> bool {
        self.free.take_if(|f| free > *f).is_some()
    }

    /// Whether the card is full.
    pub fn is_full(&self) -> bool {
        self.free.is_some()
    }
}

/// Notes a complete backup in the status, to be shown before anything else is written: what fails
/// after that is no failure of the backup. `clock`: the time, if the node has one.
pub fn backup_done(st: &mut StorageStatus, clock: Option<u32>) {
    st.backups = st.backups.saturating_add(1);
    st.last_backup = clock.filter(|&t| t != 0).or(st.last_backup);
}

/// The status after the card failed: without its figures, but with the count of the backups. The UI
/// may not have seen it go up yet, and must not take a complete backup for a failed one.
/// `failing`: writes failed, and none has worked since.
pub fn lost_status(st: &StorageStatus, failing: bool) -> StorageStatus {
    StorageStatus {
        state: if failing {
            StorageState::NotWritable
        } else {
            StorageState::Lost
        },
        backups: st.backups,
        ..StorageStatus::default()
    }
}

/// What a card that does not start is, if the state before was `was`: `true` for one that may come
/// back, which is looked for often and for which messages wait. A session that ended because the
/// node has another identity (`again`) has had a card, whatever its state said last.
pub fn card_may_return(was: StorageState, again: bool) -> bool {
    again || matches!(was, StorageState::Lost | StorageState::NotWritable)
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
/// [`count_awaited`]), the count hurries: [`COUNT_PACE_MS`] while the display draws, else a
/// quarter of the step. Never only a yield: the count of a large card takes 10 s, and the threads
/// below the main executor would stand still for as long.
pub fn count_pause_us(step_us: u64, since_display_ms: u32, awaited: bool) -> u32 {
    if !awaited {
        step_pause_us(step_us, since_display_ms)
    } else if since_display_ms < DISPLAY_QUIET_MS {
        COUNT_PACE_MS * 1000
    } else {
        step_pause_us(step_us / 4, since_display_ms)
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
    fn the_pauses_after_failed_writes_grow_and_start_over() {
        let mut r = WriteRetry::new();
        assert!(!r.is_failing() && r.may_write(true, 0) && r.wait_ms(0) == 0);
        let mut now = 5_000;
        for pause in [2_000, 10_000, 60_000, 300_000, 300_000, 300_000] {
            r.failed(Write::Record, now);
            assert_eq!(r.wait_ms(now), pause);
            now += u64::from(pause) - 1;
            assert!(!r.may_write(false, now));
            now += 1;
            assert!(r.is_failing() && r.may_write(false, now));
            assert!(!r.may_write(true, now), "the app goes first");
        }
        r.worked(Write::Index);
        assert!(r.is_failing(), "not what failed");
        r.worked(Write::Record);
        assert!(!r.is_failing() && r.may_write(true, now));
        r.failed(Write::Index, now);
        assert_eq!(r.wait_ms(now), WRITE_RETRY_MS[0]);
        r.worked(Write::Record);
        assert!(r.is_failing());
        r.worked(Write::Index);
        assert!(!r.is_failing());
    }

    #[test]
    fn a_failed_history_load_is_tried_on_the_next_two_opens() {
        let mut h = HistoryLoad::new();
        for last in [false, false, true] {
            assert!(h.is_due());
            assert_eq!(h.failed(), last);
        }
        // Given up: the next open gets the store ready without it.
        assert!(!h.is_due());
        assert!(h.failed() && !h.is_due());
        // A read that worked is not repeated, also after a failure before it.
        let mut h = HistoryLoad::new();
        assert!(!h.failed());
        h.done();
        assert!(!h.is_due());
    }

    #[test]
    fn a_full_card_stays_full_until_there_is_more_room() {
        let mut f = FullCard::new();
        assert!(!f.is_full() && !f.made_room(0));
        f.found(4_096);
        // A channels snapshot takes a cluster and gives one back; the contacts still do not fit.
        for free in [4_096, 3_584, 4_096] {
            assert!(!f.made_room(free) && f.is_full(), "{free}");
        }
        // Records fill the rest, and do not fit then: no more room by that.
        f.found(0);
        assert!(!f.made_room(4_096) && f.is_full());
        // The user deletes something.
        assert!(f.made_room(4_097) && !f.is_full());
        assert!(!f.made_room(1 << 30), "said once");
    }

    /// The write of the index right after a backup fails, and the card is lost before the UI looks.
    #[test]
    fn a_complete_backup_still_counts_on_a_card_that_is_lost_right_after_it() {
        let writing = StorageStatus {
            backups: 2,
            last_backup: Some(100),
            free_mb: 5,
            full: true,
            ..StorageStatus::default()
        };
        let mut st = writing;
        backup_done(&mut st, Some(200));
        assert_eq!((st.backups, st.last_backup), (3, Some(200)));
        for (failing, state) in [
            (false, StorageState::Lost),
            (true, StorageState::NotWritable),
        ] {
            let want = StorageStatus {
                state,
                backups: 3,
                ..StorageStatus::default()
            };
            assert_eq!(lost_status(&st, failing), want);
            // One that was not complete does not count.
            assert_eq!(lost_status(&writing, failing).backups, 2);
        }
        // Without a clock the time of the one before stays.
        for clock in [None, Some(0)] {
            let mut st = writing;
            backup_done(&mut st, clock);
            assert_eq!((st.backups, st.last_backup), (3, Some(100)));
        }
    }

    #[test]
    fn another_card_starts_afresh() {
        let mut r = WriteRetry::new();
        r.opened([1; 16]);
        r.failed(Write::Record, 0);
        r.opened([1; 16]);
        assert!(r.is_failing(), "the same card");
        r.opened([2; 16]);
        assert!(!r.is_failing());
        r.failed(Write::Index, 0);
        r.card_failed(false);
        assert!(r.is_failing(), "busy, not gone");
        r.card_failed(true);
        assert!(!r.is_failing());
    }

    #[test]
    fn the_card_is_asked_now_and_then_during_a_pause() {
        let mut r = WriteRetry::new();
        assert!(!r.look(1_000_000), "no pause");
        for _ in 0..3 {
            r.failed(Write::Record, 1_000_000);
        }
        assert!(!r.look(1_004_999));
        assert_eq!(r.idle_ms(1_004_000), 1_000);
        assert!(r.look(1_005_000) && !r.look(1_005_001));
        assert_eq!(r.idle_ms(1_005_000), LOOK_MS);
        assert_eq!(r.idle_ms(1_059_000), 0, "overdue");
        assert!(r.look(1_059_000));
        assert_eq!(r.idle_ms(1_059_500), 500, "the pause ends first");
        assert!(!r.look(1_066_000), "the pause is over");
    }

    /// The storage task's loop as far as writes go, on a clock and a card of the test.
    struct Sim {
        now: u64,
        retry: WriteRetry,
        records_fail: bool,
        commits_fail: bool,
        /// Records that wait, and the ones on the card.
        waiting: Vec<u32, 8>,
        card: std::vec::Vec<u32>,
        appended: bool,
        /// When the store failed under a write of the task, and how often under a save of the app.
        failed_at: std::vec::Vec<u64>,
        app_losses: u32,
        /// An app has something to save, until it was lost twice.
        app: bool,
        /// The card was put in again: it answers to nothing until the store is opened again.
        reseated: bool,
        /// The card stays busy after a failed write, and the read after it times out.
        busy: bool,
        /// Passes with the store open.
        open_passes: u32,
    }

    impl Sim {
        fn new(record: bool, appended: bool, app: bool) -> Self {
            Self {
                now: 1_000_000,
                retry: WriteRetry::new(),
                records_fail: true,
                commits_fail: true,
                waiting: record.then_some(1).into_iter().collect(),
                card: std::vec![],
                appended,
                failed_at: std::vec![],
                app_losses: 0,
                app,
                reseated: false,
                busy: false,
                open_passes: 0,
            }
        }

        fn flush(&mut self) -> Result<(), ()> {
            let r = write_waiting(&mut self.waiting, |&r| {
                if self.records_fail {
                    return Err(());
                }
                self.card.push(r);
                self.appended = true;
                self.retry.worked(Write::Record);
                Ok(true)
            });
            if r.is_err() {
                self.retry.failed(Write::Record, self.now);
                self.failed_at.push(self.now);
            }
            r
        }

        /// One opening of the store, until it fails or `end`.
        fn session(&mut self, count_ms: u64, end: u64) -> Result<(), ()> {
            let counted = self.now + count_ms;
            while self.now < end {
                self.now += 100;
                self.open_passes += 1;
                let app_waits = self.app && self.app_losses < 2;
                if self.retry.look(self.now) && self.reseated {
                    return Err(());
                }
                if self.now < counted {
                    if !self.retry.is_failing() {
                        self.flush()?;
                    }
                    continue;
                }
                let write = self.retry.may_write(app_waits, self.now);
                if write {
                    self.flush()?;
                }
                // The last commit is long ago.
                if write && checkpoint_due(self.appended, 0, self.now) {
                    if self.commits_fail {
                        self.retry.failed(Write::Index, self.now);
                        self.failed_at.push(self.now);
                        return Err(());
                    }
                    self.appended = false;
                    self.retry.worked(Write::Index);
                }
                if app_waits {
                    if self.records_fail {
                        self.app_losses += 1;
                        return Err(());
                    }
                    self.app = false;
                }
            }
            Ok(())
        }

        fn run(&mut self, count_ms: u64, ms: u64) {
            let end = self.now + ms;
            while self.now < end {
                // A lost card is looked for after 2 s.
                if self.session(count_ms, end).is_err() {
                    // The task reads a block to learn why.
                    if self.reseated || self.busy {
                        self.retry.card_failed(self.reseated);
                    }
                    self.now += 2_000;
                    self.reseated = false;
                }
            }
        }
    }

    #[test]
    fn a_card_that_takes_no_writes_is_opened_again_ever_more_rarely() {
        for n in 0..8 {
            let (record, appended, app) = (n & 1 > 0, n & 2 > 0, n & 4 > 0);
            for count_ms in [0, 1_500, 26_000, 100_000, 400_000] {
                let what = std::format!("{record} {appended} {app} {count_ms}");
                let mut s = Sim::new(record, appended, app);
                s.run(count_ms, 3_600_000);
                assert!(s.failed_at.len() <= 4 + 12, "{what}: {:?}", s.failed_at);
                assert_eq!(s.app_losses, if app { 2 } else { 0 }, "{what}");
                assert!(s.open_passes > 10_000, "{what}: open for reading");
                assert_eq!(s.waiting.len(), usize::from(record), "{what}");
                assert_eq!(s.retry.is_failing(), record || appended, "{what}");
                // The card works again.
                (s.records_fail, s.commits_fail) = (false, false);
                s.waiting.push(2).unwrap();
                s.run(count_ms, 720_000);
                let all: &[u32] = if record { &[1, 2] } else { &[2] };
                assert_eq!(s.card, all, "{what}");
                assert!(!s.appended && !s.retry.is_failing(), "{what}");
            }
        }
    }

    #[test]
    fn a_good_card_put_in_during_a_pause_is_used_soon() {
        let mut s = Sim::new(true, false, false);
        s.run(1_500, 400_000);
        assert!(s.retry.wait_ms(s.now) > 120_000, "a long pause");
        (s.records_fail, s.commits_fail, s.reseated) = (false, false, true);
        s.run(1_500, 10_000);
        assert_eq!(s.card, [1]);
        assert!(!s.retry.is_failing());
    }

    #[test]
    fn the_pauses_grow_for_a_card_that_stays_busy() {
        let mut s = Sim::new(true, false, false);
        s.busy = true;
        s.run(1_500, 3_600_000);
        assert!(s.failed_at.len() <= 4 + 12, "{:?}", s.failed_at);
        assert!(s.retry.is_failing());
        // Pulled and put in again.
        (s.busy, s.records_fail, s.commits_fail) = (false, false, false);
        s.reseated = true;
        s.run(1_500, 10_000);
        assert_eq!(s.card, [1]);
        assert!(!s.retry.is_failing());
    }

    #[test]
    fn a_write_to_a_card_put_in_again_does_not_count() {
        let mut s = Sim::new(true, false, false);
        s.run(1_500, 400_000);
        // It is put in just before the next try, which fails on it before anything looked.
        s.now += u64::from(s.retry.wait_ms(s.now));
        s.reseated = true;
        let tries = s.failed_at.len();
        s.run(0, 100);
        assert_eq!(s.failed_at.len(), tries + 1);
        assert!(!s.retry.is_failing());
        (s.records_fail, s.commits_fail) = (false, false);
        s.run(1_500, 5_000);
        assert_eq!(s.card, [1]);
    }

    #[test]
    fn records_that_can_be_written_do_not_hurry_a_commit_that_cannot() {
        let mut s = Sim::new(true, true, false);
        s.records_fail = false;
        for n in 2..=120 {
            s.run(1_500, 30_000);
            let _ = s.waiting.push(n);
        }
        assert!(s.failed_at.len() <= 4 + 12, "{:?}", s.failed_at);
        assert!(s.card.len() > 60 && s.card.is_sorted());
    }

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
        assert_eq!(count_pause_us(8_000, DISPLAY_QUIET_MS, true), 2_000);
        assert_eq!(
            count_pause_us(0, u32::MAX, true),
            STEP_PAUSE_MIN_US,
            "never a yield"
        );
        assert_eq!(count_pause_us(u64::MAX, u32::MAX, true), STEP_PAUSE_MAX_US);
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
    fn messages_for_a_new_identity_wait_for_a_card_that_is_out() {
        for was in [
            StorageState::Ready,
            StorageState::NeedsConsent,
            StorageState::Starting,
            StorageState::Lost,
        ] {
            assert!(card_may_return(was, true), "{was:?}");
        }
        for was in [StorageState::Lost, StorageState::NotWritable] {
            assert!(card_may_return(was, false), "{was:?}");
        }
        for was in [StorageState::NoCard, StorageState::Starting] {
            assert!(!card_may_return(was, false), "{was:?}");
        }
        // Both states that such a card gets keep them.
        for failing in [false, true] {
            let st = lost_status(&StorageStatus::default(), failing);
            assert!(card_may_return(st.state, false));
        }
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
