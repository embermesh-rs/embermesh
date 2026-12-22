//! The KISS modem role: a bare radio plus the KISS state machine (ZephCore `app/KissModem`,
//! `src/main_kiss_modem.cpp`). No mesh, no CLI.
//!
//! **Identity.** The modem has its own identity in
//! `/kiss/_main.id`, not the server identity in `/repeater/`: a repeater or room server
//! reflashed as a KISS modem must not hand its key to the USB host. [`BootInPlace`] loads it,
//! generating and saving one on the first KISS boot. On a storage failure it falls back to an
//! in-RAM identity (degraded mode): when only the save failed, one retry is requested
//! through [`Effects::save`] (`IDENTITY`), which [`Persist::save`] performs; when the load
//! itself failed the stored file is left alone (it may still be good). Prefs are RAM-only
//! defaults ([`NodePrefs::new`]) until the host sends SET_RADIO. There is no "format a volume
//! without role data" step: a volume that holds data is never formatted.

pub mod modem;

#[cfg(test)]
mod tests;

use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::radio::Radio;
use meshcore::rng::CryptoRng;

pub use self::modem::{KissIo, KissModem};
use crate::datastore::{IdentityLoad, KissStore, PrefsLoad, PrefsSource};
use crate::effects::{Effects, ModemConfig, RebootKind, SaveMask};
use crate::prefs::NodePrefs;
use crate::role::{
    BootCfg, BootInPlace, BootReport, IdentitySource, MeshEvent, Persist, Role, RoleInfo, RoleKind,
    SaveFailed, Sys,
};
use crate::roles::radio_glue::boot_radio_policy;
use crate::roles::server::boot::generate_identity;
use crate::storage::{Storage, StoreError};
use crate::tx_guard::TxGate;

/// The KISS modem role.
#[derive(Debug)]
pub struct KissRole<R: Radio> {
    radio: R,
    /// The modem's own identity (`/kiss/_main.id`); blank until boot.
    id: LocalIdentity,
    prefs: NodePrefs,
    modem: KissModem,
    /// The identity is not on flash (the save failed); `Persist::save` retries it.
    id_unsaved: bool,
    /// Ask the platform once for an `IDENTITY` save.
    id_save_requested: bool,
}

impl<R: Radio> KissRole<R> {
    /// A role of which every byte is zero, `const` so a platform can place
    /// it in `.bss`. Does not touch `radio`.
    pub const fn blank(radio: R) -> Self {
        Self {
            radio,
            id: LocalIdentity::BLANK,
            prefs: NodePrefs::BLANK,
            modem: KissModem::new(),
            id_unsaved: false,
            id_save_requested: false,
        }
    }

    /// The modem's public identity (`/kiss/_main.id`).
    pub fn identity(&self) -> &Identity {
        self.id.identity()
    }

    /// The modem state machine (for tests and platform glue).
    pub fn modem(&self) -> &KissModem {
        &self.modem
    }
}

/// The identity and whether it still needs saving.
struct BootIdentity {
    id: LocalIdentity,
    source: IdentitySource,
    unsaved: bool,
}

/// Loads `/kiss/_main.id`, or generates and saves one; falls back to a RAM identity.
///
/// # Errors
///
/// [`StoreError::Io`] only if the random source is stuck (no usable key in 100 tries).
async fn boot_kiss_identity<S: Storage>(
    store: &mut KissStore<&mut S>,
    id_rng: &mut dyn CryptoRng,
) -> Result<BootIdentity, StoreError> {
    let generate = |rng: &mut dyn CryptoRng| generate_identity(rng).ok_or(StoreError::Io);
    let (id, source) = match store.load_identity().await {
        Ok(IdentityLoad::Loaded(id)) => {
            return Ok(BootIdentity {
                id,
                source: IdentitySource::Loaded,
                unsaved: false,
            });
        }
        Ok(IdentityLoad::Recovered(id)) => {
            return Ok(BootIdentity {
                id,
                source: IdentitySource::Recovered,
                unsaved: false,
            });
        }
        Ok(IdentityLoad::Missing) => (generate(&mut *id_rng)?, IdentitySource::Generated),
        Ok(IdentityLoad::Incoherent { parked }) => (
            generate(&mut *id_rng)?,
            IdentitySource::ReplacedIncoherent { parked },
        ),
        // Degraded: the volume cannot be read. Run on a RAM identity and leave the file alone.
        Err(_) => {
            return Ok(BootIdentity {
                id: generate(&mut *id_rng)?,
                source: IdentitySource::Generated,
                unsaved: false,
            });
        }
    };
    let unsaved = store.save_identity(&id).await.is_err();
    Ok(BootIdentity {
        id,
        source,
        unsaved,
    })
}

impl<R: Radio, S: Storage> BootInPlace<S> for KissRole<R> {
    /// Identity from `/kiss/_main.id`, prefs = [`NodePrefs::new`] (RAM only).
    async fn boot_in_place(
        &mut self,
        storage: &mut S,
        cfg: &BootCfg,
        sys: &mut Sys<'_>,
        id_rng: &mut dyn CryptoRng,
    ) -> Result<BootReport, StoreError> {
        let mut store = KissStore::new(&mut *storage);
        let boot = boot_kiss_identity(&mut store, &mut *id_rng).await?;
        self.id = boot.id;
        self.id_unsaved = boot.unsaved;
        self.id_save_requested = boot.unsaved;

        self.prefs = NodePrefs::new(&cfg.build);
        sys.radio.set_modem(ModemConfig {
            freq_mhz: self.prefs.freq,
            bw_khz: self.prefs.bw,
            sf: self.prefs.sf,
            cr: self.prefs.cr,
        });
        sys.radio.set_tx_power(self.prefs.tx_power_dbm);
        // The prefs are RAM-only, so the radio runs the build default at every boot: no
        // transmit until the host sends SET_RADIO. No console warning: the console carries the
        // KISS byte stream.
        sys.radio.set_tx_gate(TxGate::Unconfigured);
        sys.radio.set_rx_boosted_gain(self.prefs.rx_boost != 0);
        // RAM defaults: the radio's CAD read-back is not saved, and RX is always continuous (A1).
        boot_radio_policy(&mut self.prefs, RoleKind::KissModem, &mut *sys.radio);

        self.modem
            .init_defaults(cfg.build.bw_max_khz, cfg.build.radio_bandwidths);
        Ok(BootReport {
            identity: boot.source,
            prefs: PrefsLoad {
                source: PrefsSource::Defaults,
                fault: None,
                persisted: true,
                radio_refused: false,
            },
        })
    }
}

/// An RSSI in dBm as the KISS metadata byte.
fn rssi_byte(dbm: i16) -> i8 {
    i8::try_from(dbm.clamp(i16::from(i8::MIN), i16::from(i8::MAX))).unwrap_or(i8::MIN)
}

impl<R: Radio> Role for KissRole<R> {
    /// ZephCore's main loop body: `loop()` twice (it takes one TX state step per call, the second
    /// takes the step the first made due), radio RX while the host output is not backed up, then
    /// radio maintenance.
    fn on_event(&mut self, _ev: MeshEvent, sys: &mut Sys<'_>) -> Effects {
        let now = sys.env.ms.millis();
        let Self {
            radio,
            id,
            prefs,
            modem,
            ..
        } = self;
        let mut io = KissIo {
            radio,
            host: &mut *sys.console,
            ctl: &mut *sys.radio,
            board: &mut *sys.board,
            rng: &mut *sys.env.rng,
            id,
            prefs,
            now_ms: now,
        };
        modem.service(&mut io);
        modem.service(&mut io);

        let mut buf = [0u8; MAX_TRANS_UNIT];
        while !modem.host_output_backed_up() {
            let Some(meta) = io.radio.recv_raw(&mut buf) else {
                break;
            };
            let n = usize::from(meta.len).min(buf.len());
            if n > 0 {
                modem.on_packet_received(meta.snr_q4, rssi_byte(meta.rssi_dbm), &buf[..n], &mut io);
            }
        }

        io.radio.trigger_noise_floor_calibrate(0);
        if io.radio.ms_until_maintenance(now) == Some(0) {
            io.radio.maintenance(now);
        }

        let save = if core::mem::take(&mut self.id_save_requested) {
            SaveMask::IDENTITY
        } else {
            SaveMask::NONE
        };
        Effects {
            save,
            reboot: self.modem.take_reboot().then_some(RebootKind::Normal),
            ..Effects::NONE
        }
    }

    /// The soonest of the TX state machine and radio maintenance. While host output is backed up
    /// it also polls every 10 ms, in case the drain wake-up (`LINK_RX`) was missed.
    fn next_deadline(&self, now_ms: u32) -> Option<u32> {
        let mut best: Option<u32> = None;
        let mut consider = |ms: u32| {
            let t = now_ms.wrapping_add(ms);
            best = Some(match best {
                Some(b) if (b.wrapping_sub(now_ms) as i32) <= (t.wrapping_sub(now_ms) as i32) => b,
                _ => t,
            });
        };
        if let Some(ms) = self.modem.ms_until_next_tx(now_ms, &self.radio) {
            consider(ms);
        }
        if let Some(ms) = self.radio.ms_until_maintenance(now_ms) {
            consider(ms);
        }
        if let Some(ms) = self.modem.ms_until_agc_reset(now_ms) {
            consider(ms);
        }
        if self.modem.host_output_backed_up() {
            consider(10);
        }
        if self.modem.input_may_remain() {
            consider(0);
        }
        best
    }
}

/// Writes the identity file when the boot could not (the only store this role owns).
impl<R: Radio, S: Storage> Persist<S> for KissRole<R> {
    async fn save(&mut self, mask: SaveMask, storage: &mut S) -> Result<(), SaveFailed> {
        if mask.contains(SaveMask::IDENTITY) && self.id_unsaved {
            KissStore::new(&mut *storage)
                .save_identity(&self.id)
                .await
                .map_err(|error| SaveFailed {
                    failed: SaveMask::IDENTITY,
                    error,
                })?;
            self.id_unsaved = false;
        }
        Ok(())
    }
}

impl<R: Radio> RoleInfo for KissRole<R> {
    const KIND: RoleKind = RoleKind::KissModem;
    fn identity(&self) -> &Identity {
        self.id.identity()
    }
    fn prefs(&self) -> &NodePrefs {
        &self.prefs
    }
}
