//! The generic settings of the Settings pages ([`SettingId`]), between em-ui and the role
//! ([`UiRole::ui_pref_get`] / [`UiRole::ui_pref_set`] / [`UiRole::ui_pref_list`]).
//!
//! The bridge keeps a copy of every setting, read from the role at each status refresh (once a
//! second, and at once after a change), so the UI reads them under the bridge's short lock. A
//! change from the screen is checked against its descriptor, waits in a single slot (shared with
//! the older name/radio/TX commands: one change at a time), runs on the mesh task at the next
//! exchange, and its result waits for [`UiNode::take_setting_result`].
//!
//! For the settings that apply after a restart, the value in effect is what the role says runs
//! (the radio and the TX power) or else the value the bridge first read after boot; a saved value
//! that differs is reported as pending.
//!
//! The brightness preview lives outside the lock in an atomic, so the display task reads it
//! without waiting.

use core::sync::atomic::Ordering;

use em_ui::model::{
    DisplayPrefs, IntSpec, KeyPrefix, RadioParams, Reason, SetError, SetOutcome, SettingDesc,
    SettingId, SettingKind, SettingResult, SettingState, SettingValue,
};
use embermesh::role::Sys;
use embermesh::ui_tap::{UiPref, UiPrefRead, UiPrefReply, UiPrefVal, UiRole};

use super::{State, UiBridge, bump, convert};

/// Settings the bridge keeps (one slot per [`SettingId`]).
pub(super) const SETTINGS: usize = SettingId::ALL.len();

/// The bridge's copy of one setting.
#[derive(Clone, Debug)]
pub(super) struct Slot {
    /// The role has it (it answered a read).
    pub(super) known: bool,
    /// The role can change it now.
    pub(super) supported: bool,
    /// In effect.
    pub(super) value: SettingValue,
    /// Saved for the next restart, when it differs.
    pub(super) pending: Option<SettingValue>,
    /// The first value read after boot (restart settings the role cannot report as running).
    boot: Option<SettingValue>,
}

impl Slot {
    pub(super) const fn new() -> Self {
        Slot {
            known: false,
            supported: false,
            value: SettingValue::Action,
            pending: None,
            boot: None,
        }
    }
}

/// A change waiting for the mesh task.
#[derive(Clone, Debug)]
pub(super) enum Job {
    /// Set a value or run an action.
    Set(SettingId, SettingValue),
    /// Add to (`true`) or remove from a list.
    List(SettingId, KeyPrefix, bool),
}

/// The role's name for a setting; `None` for one that is not the role's. The bridge never knows such a
/// setting, so the UI never gets it from here.
pub(super) fn pref_of(id: SettingId) -> Option<UiPref> {
    use SettingId as S;
    Some(match id {
        // The platform keeps it, outside the prefs.
        S::AppVolume => return None,
        S::Name => UiPref::Name,
        S::BatteryAlert => UiPref::BatteryAlert,
        S::Radio => UiPref::Radio,
        S::TxPower => UiPref::TxPower,
        S::AirtimeFactor => UiPref::AirtimeFactor,
        S::PathHashMode => UiPref::PathHashMode,
        S::MultiAcks => UiPref::MultiAcks,
        S::RxGainBoost => UiPref::RxGainBoost,
        S::FemRxGain => UiPref::FemRxGain,
        S::RxDutyCycle => UiPref::RxDutyCycle,
        S::CadAuto => UiPref::CadAuto,
        S::CadOffset => UiPref::CadOffset,
        S::CadProbeInterval => UiPref::CadProbeInterval,
        S::CadBusyCap => UiPref::CadBusyCap,
        S::ClientRepeat => UiPref::ClientRepeat,
        S::Bluetooth => UiPref::Bluetooth,
        S::BleName => UiPref::BleName,
        S::BlePin => UiPref::BlePin,
        S::ManualAdd => UiPref::ManualAdd,
        S::AutoAddTypes => UiPref::AutoAddTypes,
        S::OverwriteOldest => UiPref::OverwriteOldest,
        S::AutoAddMaxHops => UiPref::AutoAddMaxHops,
        S::FindAllow => UiPref::FindAllow,
        S::ContactNotices => UiPref::ContactNotices,
        S::FloodRetries => UiPref::FloodRetries,
        S::FloodRetryWait => UiPref::FloodRetryWait,
        S::DefaultFloodScope => UiPref::DefaultFloodScope,
        S::DataMessages => UiPref::DataMessages,
        S::MeshTimeSync => UiPref::MeshTimeSync,
        S::TimeZoneName => UiPref::TimeZoneName,
        S::TimeZone => UiPref::TimeZone,
        S::AdvertLocation => UiPref::AdvertLocation,
        S::FixedLat => UiPref::FixedLat,
        S::FixedLon => UiPref::FixedLon,
        S::SetLocationFromGps => UiPref::SetLocationFromGps,
        S::TelemetryBase => UiPref::TelemetryBase,
        S::TelemetryLocation => UiPref::TelemetryLocation,
        S::TelemetryEnvironment => UiPref::TelemetryEnvironment,
        S::Gps => UiPref::Gps,
        S::GpsInterval => UiPref::GpsInterval,
        S::GpsFirstFix => UiPref::GpsFirstFix,
        S::GpsStandby => UiPref::GpsStandby,
        S::ScreenTimeout => UiPref::ScreenTimeout,
        S::Brightness => UiPref::Brightness,
        S::WakeOnMessage => UiPref::WakeOnMessage,
        S::ContactOverflow => UiPref::ContactOverflow,
        S::Restart => UiPref::Restart,
        S::PowerOff => UiPref::PowerOff,
        S::FactoryReset => UiPref::FactoryReset,
    })
}

/// The role's value as the UI's.
pub(super) fn to_ui(v: &UiPrefVal) -> SettingValue {
    match v {
        UiPrefVal::Action => SettingValue::Action,
        UiPrefVal::Bool(b) => SettingValue::Bool(*b),
        UiPrefVal::Int(x) => SettingValue::Int(*x),
        UiPrefVal::Bits(b) => SettingValue::Bits(*b),
        UiPrefVal::Text(t) => SettingValue::Text(convert::name(t)),
        UiPrefVal::Pin(p) => SettingValue::Pin(*p),
        UiPrefVal::Radio {
            freq_khz,
            bw_hz,
            sf,
            cr,
        } => SettingValue::Radio(RadioParams {
            freq_khz: *freq_khz,
            bw_hz: *bw_hz,
            sf: *sf,
            cr: *cr,
        }),
        UiPrefVal::Keys(k) => SettingValue::List(k.iter().copied().collect()),
    }
}

/// The UI's value as the role's.
pub(super) fn to_role(v: &SettingValue) -> UiPrefVal {
    match v {
        SettingValue::Action => UiPrefVal::Action,
        SettingValue::Bool(b) => UiPrefVal::Bool(*b),
        SettingValue::Int(x) => UiPrefVal::Int(*x),
        SettingValue::Bits(b) => UiPrefVal::Bits(*b),
        SettingValue::Text(t) => {
            let mut b = heapless::Vec::new();
            // A `Name` holds at most 32 bytes, the capacity here.
            let _ = b.extend_from_slice(t.as_bytes());
            UiPrefVal::Text(b)
        }
        SettingValue::Pin(p) => UiPrefVal::Pin(*p),
        SettingValue::Radio(r) => UiPrefVal::Radio {
            freq_khz: r.freq_khz,
            bw_hz: r.bw_hz,
            sf: r.sf,
            cr: r.cr,
        },
        SettingValue::List(k) => UiPrefVal::Keys(k.iter().copied().collect()),
    }
}

/// The role's reply as the UI's result.
pub(super) fn outcome(r: &UiPrefReply) -> Result<SetOutcome, SetError> {
    match r {
        UiPrefReply::Saved => Ok(SetOutcome::Applied),
        UiPrefReply::RestartNeeded => Ok(SetOutcome::RestartPending),
        UiPrefReply::Restarting => Ok(SetOutcome::Restarting),
        UiPrefReply::PoweringOff => Ok(SetOutcome::PoweringOff),
        // Control bytes of a CLI reply become spaces.
        UiPrefReply::Refused(m) => Err(SetError::Refused(Reason::from_bytes_lossy(m.as_bytes()))),
        UiPrefReply::Unsupported => Err(SetError::Unavailable),
    }
}

/// Why an unsupported row is greyed.
fn reason_for(id: SettingId) -> &'static str {
    use SettingId as S;
    match id {
        S::Gps | S::GpsInterval | S::GpsFirstFix | S::GpsStandby | S::SetLocationFromGps => {
            "No GPS found"
        }
        S::FemRxGain => "No switchable FEM on this board",
        S::RxGainBoost => "Not supported by this radio",
        _ => "Not available on this node",
    }
}

impl State {
    /// The descriptor of `id` as this node offers it.
    pub(super) fn setting_desc(&self, id: SettingId) -> SettingDesc {
        let slot = &self.settings[id as usize];
        let mut d = id.base_desc();
        d.supported = slot.supported;
        if !slot.supported {
            d.reason = reason_for(id);
        }
        if let (SettingId::TxPower, SettingKind::Int(spec), Some(l)) = (id, d.kind, self.limits) {
            d.kind = SettingKind::Int(IntSpec {
                min: i32::from(l.tx_min_dbm),
                max: i32::from(l.tx_max_dbm),
                ..spec
            });
        }
        d
    }

    /// `id` as the UI reads it.
    pub(super) fn setting_state(&self, id: SettingId) -> Option<SettingState> {
        let slot = self.settings.get(id as usize).filter(|s| s.known)?;
        Some(SettingState {
            desc: self.setting_desc(id),
            value: slot.value.clone(),
            pending: slot.pending.clone(),
        })
    }

    /// Stores what the role read for `id`; moves the settings counter when anything changed.
    fn store_setting(&mut self, id: SettingId, r: Option<&UiPrefRead>) {
        let restart = id.base_desc().restart;
        let Some(slot) = self.settings.get_mut(id as usize) else {
            return;
        };
        let Some(r) = r else {
            if slot.known {
                *slot = Slot::new();
                bump(&mut self.settings_rev);
            }
            return;
        };
        let saved = to_ui(&r.value);
        let (value, pending) = match (&r.applied, restart) {
            (Some(run), _) => (to_ui(run), Some(saved)),
            (None, true) if matches!(id, SettingId::Radio | SettingId::TxPower) => (saved, None),
            (None, true) => {
                let boot = slot.boot.get_or_insert_with(|| saved.clone()).clone();
                if boot == saved {
                    (saved, None)
                } else {
                    (boot, Some(saved))
                }
            }
            (None, false) => (saved, None),
        };
        if !slot.known
            || slot.supported != r.supported
            || slot.value != value
            || slot.pending != pending
        {
            slot.known = true;
            slot.supported = r.supported;
            slot.value = value;
            slot.pending = pending;
            bump(&mut self.settings_rev);
        }
    }

    /// The display prefs from the stored settings (the defaults until they were read).
    pub(super) fn display_prefs(&self) -> DisplayPrefs {
        let mut d = DisplayPrefs::default();
        let int = |id: SettingId| match self.settings.get(id as usize) {
            Some(Slot {
                known: true,
                value: SettingValue::Int(x),
                ..
            }) => Some(*x),
            _ => None,
        };
        if let Some(s) = int(SettingId::ScreenTimeout).and_then(|x| u16::try_from(x).ok()) {
            d.screen_off_s = s.clamp(5, 300);
        }
        if let Some(b) = int(SettingId::Brightness).and_then(|x| u8::try_from(x).ok()) {
            d.brightness_pct = b.clamp(10, 100);
        }
        if let Some(Slot {
            known: true,
            value: SettingValue::Bool(w),
            ..
        }) = self.settings.get(SettingId::WakeOnMessage as usize)
        {
            d.wake_on_message = *w;
        }
        d
    }

    /// Whether any saved value waits for a restart.
    pub(super) fn restart_pending(&self) -> bool {
        self.settings.iter().any(|s| s.known && s.pending.is_some())
    }

    /// Queues `job` after checking it; `Busy` while another change waits.
    pub(super) fn queue_setting(&mut self, job: Job) -> Result<(), SetError> {
        if self.setting.is_some() || self.pref_job.is_some() {
            return Err(SetError::Busy);
        }
        let id = match &job {
            Job::Set(id, _) | Job::List(id, _, _) => *id,
        };
        if !self.settings.get(id as usize).is_some_and(|s| s.known) {
            return Err(SetError::Unavailable);
        }
        let desc = self.setting_desc(id);
        match &job {
            Job::Set(_, v) => {
                if matches!(desc.kind, SettingKind::List { .. }) {
                    // Lists change one entry at a time.
                    return Err(SetError::Unavailable);
                }
                desc.check(v)?;
            }
            Job::List(_, _, add) => {
                if !desc.supported || desc.read_only {
                    return Err(SetError::Unavailable);
                }
                let SettingKind::List { max } = desc.kind else {
                    return Err(SetError::Unavailable);
                };
                if let (true, SettingValue::List(l)) = (*add, &self.settings[id as usize].value)
                    && l.len() >= usize::from(max)
                {
                    return Err(SetError::Invalid(Reason::from_str_lossy("List full")));
                }
            }
        }
        self.pref_job = Some(job);
        Ok(())
    }
}

impl UiBridge {
    /// Runs the waiting settings change on the role (outside the lock). Returns whether one ran.
    pub(super) fn run_pref_job(&self, role: &mut dyn UiRole, sys: &mut Sys<'_>) -> bool {
        let Some(job) = self.with(|s| s.pref_job.take()).flatten() else {
            return false;
        };
        let (id, reply) = match &job {
            Job::Set(id, v) => (
                *id,
                pref_of(*id).map(|p| role.ui_pref_set(p, &to_role(v), sys)),
            ),
            Job::List(id, key, add) => (
                *id,
                pref_of(*id).map(|p| role.ui_pref_list(p, key, *add, sys)),
            ),
        };
        // The bridge offers no setting that the role does not have, so none was queued either.
        let result = reply.map_or(Err(SetError::Unavailable), |r| outcome(&r));
        self.with(|s| {
            s.pref_result = Some(SettingResult { id, result });
            bump(&mut s.settings_rev);
            // Read the new values at once, not at the next periodic refresh.
            s.last_status_ms = None;
        });
        true
    }

    /// Reads every setting from the role (each outside the lock, stored under a short one).
    pub(super) fn refresh_settings(&self, role: &mut dyn UiRole, sys: &mut Sys<'_>) {
        for &id in SettingId::ALL {
            let Some(pref) = pref_of(id) else {
                continue;
            };
            let r = role.ui_pref_get(pref, sys);
            if self.with(|s| s.store_setting(id, r.as_ref())).is_none() {
                return;
            }
        }
    }

    /// The backlight level the display should show now, %: the brightness preview while the
    /// editor is open, else the saved brightness (100 until the settings were read).
    pub fn backlight_pct(&self) -> u8 {
        match self.preview.load(Ordering::Relaxed) {
            0 => self.display_prefs().brightness_pct,
            p => p,
        }
    }

    /// The display prefs the UI applies (the defaults until the settings were read).
    pub fn display_prefs(&self) -> DisplayPrefs {
        self.with(|s| s.display_prefs()).unwrap_or_default()
    }

    /// Sets (`Some`, clamped to 10-100 %) or ends the brightness preview.
    pub(super) fn set_preview(&self, pct: Option<u8>) {
        let v = pct.map_or(0, |p| p.clamp(10, 100));
        self.preview.store(v, Ordering::Relaxed);
    }
}

impl super::UiHandle {
    /// Checks and queues a generic settings change, and wakes the mesh task for it.
    pub(super) fn queue_pref(&self, job: Job) -> Result<(), SetError> {
        let r = self
            .0
            .with(|s| s.queue_setting(job))
            .unwrap_or(Err(SetError::Unavailable));
        if r.is_ok() {
            self.0.mesh.raise(embermesh::role::MeshEvent::TIMER);
        }
        r
    }
}

/// Text for a [`SettingValue::Text`] of the role's bytes (used by tests).
#[cfg(test)]
pub(super) fn text(s: &str) -> SettingValue {
    SettingValue::Text(em_ui::model::Name::try_from(s).expect("fits"))
}
