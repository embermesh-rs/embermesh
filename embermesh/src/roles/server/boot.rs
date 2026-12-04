//! Server identity and prefs boot, shared by the repeater, room server, sensor and (identity
//! only) KISS modem.

use core::fmt::Write as _;

use heapless::String;
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::rng::CryptoRng;

use crate::datastore::{IdentityLoad, PrefsLoad, ServerStore};
use crate::effects::ModemConfig;
use crate::link::Console;
use crate::prefs::json::ServerJsonOpts;
use crate::prefs::{NodePrefs, cstr_bytes, set_cstr};
use crate::radio_ctl::RadioCtl;
use crate::role::IdentitySource;
use crate::storage::{Storage, StoreError};
use crate::tx_guard::{TxGate, TxGuard};

/// Attempts to find a public key without a reserved first byte (ZephCore gives up after 100).
pub(crate) const IDENTITY_ATTEMPTS: u32 = 100;

/// A new identity that does not start with a reserved hash byte (0x00 or 0xFF). `None` after
/// [`IDENTITY_ATTEMPTS`] tries, which means the random source is stuck.
pub(crate) fn generate_identity(rng: &mut dyn CryptoRng) -> Option<LocalIdentity> {
    generate_with(rng, &mut LocalIdentity::generate, &mut 0)
}

/// [`generate_identity`] with the key maker injected and the number of tries reported.
pub(crate) fn generate_with(
    rng: &mut dyn CryptoRng,
    make: &mut dyn FnMut(&mut dyn CryptoRng) -> LocalIdentity,
    tries: &mut u32,
) -> Option<LocalIdentity> {
    while *tries < IDENTITY_ATTEMPTS {
        *tries += 1;
        let id = make(rng);
        if !matches!(id.identity().pub_key[0], 0x00 | 0xFF) {
            return Some(id);
        }
    }
    None
}

/// Loads the server identity, or generates and saves one (100 tries; [`StoreError::Io`] if the
/// random source is stuck).
///
/// # Errors
///
/// A [`StoreError`] on a device error, or on a stuck random source.
pub(crate) async fn boot_server_identity<S: Storage, J: ServerJsonOpts>(
    store: &mut ServerStore<&mut S, J>,
    id_rng: &mut dyn CryptoRng,
) -> Result<(LocalIdentity, IdentitySource), StoreError> {
    Ok(match store.load_identity().await? {
        IdentityLoad::Loaded(id) => (id, IdentitySource::Loaded),
        IdentityLoad::Recovered(id) => (id, IdentitySource::Recovered),
        IdentityLoad::Missing => {
            let id = generate_identity(&mut *id_rng).ok_or(StoreError::Io)?;
            store.save_identity(&id).await?;
            (id, IdentitySource::Generated)
        }
        IdentityLoad::Incoherent { parked } => {
            let id = generate_identity(&mut *id_rng).ok_or(StoreError::Io)?;
            store.save_identity(&id).await?;
            (id, IdentitySource::ReplacedIncoherent { parked })
        }
    })
}

/// The admin password a build ships with (`CONFIG_ZEPHCORE_ADMIN_PASSWORD`'s default).
pub(crate) const DEFAULT_ADMIN_PASSWORD: &[u8] = b"password";

/// Whether the admin password is still the shipped default.
pub(crate) fn admin_password_is_default(prefs: &NodePrefs) -> bool {
    cstr_bytes(&prefs.password) == DEFAULT_ADMIN_PASSWORD
}

/// Tells the console that the admin password is still the default (anyone in radio range who
/// knows the default can log in as admin). Says nothing otherwise, and never prints the
/// password.
pub(crate) fn warn_default_password(prefs: &NodePrefs, console: &mut dyn Console) {
    if admin_password_is_default(prefs) {
        console.write(
            b"WARNING: the admin password is the default; change it with: password <new>\r\n",
        );
    }
}

/// Resolves the transmit guard after the prefs loaded (see [`crate::tx_guard`]) and, on a node
/// that is not configured, prints the boot warning.
pub(crate) async fn boot_tx_guard<S: Storage, J: ServerJsonOpts>(
    store: &mut ServerStore<&mut S, J>,
    load: &PrefsLoad,
    guard: &mut TxGuard,
    console: &mut dyn Console,
) {
    let configured = store.radio_configured(load).await;
    guard.boot(configured);
    if !configured {
        console.write(TxGate::BOOT_WARNING.as_bytes());
    }
}

/// Publishes the gate for a server role: its saved preset against what the radio runs.
/// `temp_running` is a `tempradio` preset that has been applied and not yet reverted.
pub(crate) fn publish_tx_gate(
    guard: &TxGuard,
    prefs: &NodePrefs,
    temp_running: bool,
    radio: &mut dyn RadioCtl,
) {
    let saved = ModemConfig {
        freq_mhz: prefs.freq,
        bw_khz: prefs.bw,
        sf: prefs.sf,
        cr: prefs.cr,
    };
    let active = radio.modem().map(|(c, _)| c);
    radio.set_tx_gate(guard.gate(&saved, active, temp_running));
}

/// Removes the `radio_unset` marker after the prefs holding the new preset were saved.
pub(crate) async fn clear_stale_marker<S: Storage, J: ServerJsonOpts>(
    store: &mut ServerStore<&mut S, J>,
    guard: &mut TxGuard,
) {
    if guard.marker_stale() && store.clear_radio_unset().await.is_ok() {
        guard.marker_removed();
    }
}

/// Loads `prefs.json` into `prefs` (which holds the role's defaults) and applies the default-name
/// rule: a name that is empty, `Repeater` or `name_prefix` becomes `<name_prefix>-XXXXXXXX` from
/// the first four bytes of the public key (ZephCore uses the hardware device id).
///
/// # Errors
///
/// A [`StoreError`] on a device error.
pub(crate) async fn boot_server_prefs<S: Storage, J: ServerJsonOpts>(
    store: &mut ServerStore<&mut S, J>,
    prefs: &mut NodePrefs,
    name_prefix: &str,
    id: &Identity,
) -> Result<PrefsLoad, StoreError> {
    let load = store.load_prefs(prefs).await?;
    let name = cstr_bytes(&prefs.node_name);
    if name.is_empty() || name == b"Repeater" || name == name_prefix.as_bytes() {
        let k = &id.pub_key;
        let mut n = String::<32>::new();
        // Fits: a short prefix, a dash and 8 hex digits.
        let _ = write!(
            n,
            "{name_prefix}-{:02X}{:02X}{:02X}{:02X}",
            k[0], k[1], k[2], k[3]
        );
        set_cstr(&mut prefs.node_name, &n);
    }
    Ok(load)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::BuildDefaults;
    use crate::testkit::BufConsole;

    #[test]
    fn warns_only_while_the_admin_password_is_the_default() {
        let mut prefs = NodePrefs::repeater(&BuildDefaults::default());
        let mut c = BufConsole::<256>::new();
        warn_default_password(&prefs, &mut c);
        assert_eq!(
            c.output_str(),
            "WARNING: the admin password is the default; change it with: password <new>\r\n"
        );
        // A changed password (even one that merely starts with the default) is quiet, and the
        // message never carries a password.
        for pw in ["hunter2", "password1", "", "Password"] {
            set_cstr(&mut prefs.password, pw);
            let mut c = BufConsole::<256>::new();
            warn_default_password(&prefs, &mut c);
            assert_eq!(c.output_str(), "", "{pw:?}");
        }
    }
}
