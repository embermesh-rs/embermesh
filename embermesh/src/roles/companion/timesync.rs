//! Mesh time sync in the companion (ZephCore `CompanionMesh::timeSyncTick`, decisions 73, 82).
//!
//! The sync itself lives in the handler, which feeds it from the advert hook (every verified
//! advert except share rebroadcasts, as `CompanionMesh::onAdvertTimeSample`). This file holds the
//! role side: the tick, which steps the wall clock with
//! [`TimeSource::MeshConsensus`](meshcore::time::TimeSource), and the deadline. The companion
//! is forward-only, so a backward correction is reported by `get meshtimesync` and never
//! applied, and no companion bookkeeping shifts on a step.

use meshcore::radio::Radio;
use meshcore::time::TimeSource;

use super::CompanionRole;
use crate::role::Sys;

impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// Notes the time for the handler's advert hook: the uptime for the sync's samples and the
    /// wall clock for a blob put's timestamp. Run at the start of every step.
    pub(super) fn note_step_time(&mut self, sys: &mut Sys<'_>) {
        let now_ms = sys.env.ms.millis();
        let secs = sys.env.rtc.now();
        let h = self.h();
        h.now_ms = now_ms;
        h.now_secs = secs;
        // Keeps the uptime counted even while the sync is off or quiet.
        h.timesync.touch(now_ms);
    }

    /// `timeSyncTick`: evaluates the sync when it is due and steps the clock.
    pub(super) fn time_sync_tick(&mut self, sys: &mut Sys<'_>) {
        if self.h().prefs.meshtimesync == 0 {
            return;
        }
        let now_ms = sys.env.ms.millis();
        let wall = sys.env.rtc.now();
        if let Some(t) = self.h().timesync.run_tick(now_ms, wall).new_time {
            // Mesh consensus may step either way; the forward-only policy was applied above.
            // A refusal leaves the clock alone, which the next evaluation sees again.
            if sys.env.rtc.set(t, TimeSource::MeshConsensus).is_ok() {
                let at = sys.env.rtc.now();
                self.h().note_time_source(crate::ui::TimeTag::Mesh, at);
            }
        }
    }

    /// When the sync next needs a step (only while it is enabled).
    pub(super) fn time_sync_deadline(&self, now_ms: u32) -> Option<u32> {
        let h = self.zc.inner().handler();
        (h.prefs.meshtimesync != 0)
            .then(|| now_ms.wrapping_add(h.timesync.ms_until_next_eval(now_ms)))
    }
}
