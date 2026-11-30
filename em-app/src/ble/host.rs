//! The TrouBLE side of the BLE link: GATT server, advertising, connection handling, pairing
//! and bond persistence. Spike S1's logic, moved here (it is verified on hardware, not on the
//! host; the rules it applies are in [`super::bonds`] and tested there).
//!
//! Security rules:
//!
//! - every NUS attribute (RX value, TX CCCD) requires an authenticated link; an unpaired phone
//!   gets ATT "insufficient authentication" and pairs;
//! - with `ble-dfu`, the buttonless DFU attributes need the same, and only a write of 0x01 to
//!   the control point on an authenticated link asks for the reboot into the bootloader's BLE
//!   DFU mode (the bootloader itself then accepts an image from anyone in range);
//! - no SMP Security Request is ever sent (reactive pairing);
//! - IO capability DisplayOnly with a fixed passkey, bonding on, LE Secure Connections only
//!   (TrouBLE is built without `legacy-pairing`, so legacy pairing does not exist);
//! - advertising uses the identity address; connection parameters are left alone until the app's initial sync is done, then
//!   requested once (15-45 ms, latency 4, supervision 5 s; ZephCore `zephcore_ble_conn_params_ready`);
//! - a connection that does not get encrypted within 15 s is dropped;
//! - the passkey and frame contents are never logged.

use core::future::pending;

use bt_hci::cmd::le::{LeConnUpdate, LeReadLocalSupportedFeatures};
use bt_hci::controller::{ControllerCmdAsync, ControllerCmdSync};
use embassy_futures::select::{Either, Either3, Either4, select, select3, select4};
use embassy_time::{Duration, Instant, Timer};
use trouble_host::prelude::*;

use super::bonds::{
    BondRecord, BondStore, BondStoreError, BondTable, Commit, STACK_BOND_CAPACITY, TableError,
    commit_pairing, factory_reset, restore_table, tidy_table,
};
use super::{
    BleParams, BleShared, CONN_INTERVAL_MAX_UNITS, CONN_INTERVAL_MIN_UNITS, CONN_LATENCY,
    CONN_SUPERVISION_MS, DISCONNECT_GRACE_MS, NotifyVerdict, PairBackoff, SECURITY_TIMEOUT_MS,
    WriteVerdict, notify_verdict,
};
#[cfg(feature = "ble-dfu")]
use super::{DFU_JUMP_DELAY_MS, DfuControl, dfu_control_verdict};
use crate::storage::device::BlockDevice;

/// The GATT server types. The `gatt_server` / `gatt_service` macros generate undocumented
/// public items, hence the lint allowance for this module only.
#[allow(missing_docs)]
mod gatt {
    use embermesh::link::Frame;
    use trouble_host::prelude::*;

    /// The GATT server: GAP, GATT, the authenticated NUS service and, with `ble-dfu`, the
    /// buttonless DFU service. Services get their handles in this order, so the DFU service comes
    /// last: a phone bonded to an image without it keeps every GAP, GATT and NUS handle.
    #[gatt_server]
    pub struct NusServer {
        /// Nordic UART Service.
        pub nus: NusService,
        /// Legacy buttonless DFU service.
        #[cfg(feature = "ble-dfu")]
        pub dfu: DfuService,
    }

    /// Nordic UART Service, characteristic order as ZephCore (TX, then RX).
    #[gatt_service(uuid = "6e400001-b5a3-f393-e0a9-e50e24dcca9e")]
    pub struct NusService {
        /// TX: notify only; subscribing needs an authenticated link.
        #[characteristic(
            uuid = "6e400003-b5a3-f393-e0a9-e50e24dcca9e",
            notify,
            permissions(authenticated)
        )]
        pub tx: Frame,
        /// RX: write and write-without-response; one write is one frame.
        #[characteristic(
            uuid = "6e400002-b5a3-f393-e0a9-e50e24dcca9e",
            write,
            write_without_response,
            permissions(authenticated)
        )]
        pub rx: Frame,
    }

    /// A DFU control point or packet value: the longest write that fits the default ATT MTU.
    #[cfg(feature = "ble-dfu")]
    pub type DfuBytes = heapless::Vec<u8, 20>;

    /// Legacy Nordic/Adafruit buttonless DFU service, as ZephCore's: a bonded phone writes 0x01
    /// to the control point and the node reboots into the bootloader's BLE DFU mode. All three
    /// characteristics are present because the DFU apps (iOS in particular) look for them; the
    /// packet characteristic does nothing here, the image goes to the bootloader. Every
    /// attribute needs an authenticated link.
    #[cfg(feature = "ble-dfu")]
    #[gatt_service(uuid = "00001530-1212-efde-1523-785feabcd123")]
    pub struct DfuService {
        /// DFU Control Point: write and notify.
        #[characteristic(
            uuid = "00001531-1212-efde-1523-785feabcd123",
            write,
            notify,
            permissions(authenticated)
        )]
        pub control: DfuBytes,
        /// DFU Packet: write without response, ignored in application mode.
        #[characteristic(
            uuid = "00001532-1212-efde-1523-785feabcd123",
            write_without_response,
            permissions(authenticated)
        )]
        pub packet: DfuBytes,
        /// DFU Revision: 0x0001 (application mode, buttonless jump supported).
        #[characteristic(
            uuid = "00001534-1212-efde-1523-785feabcd123",
            read,
            value = super::super::DFU_REVISION,
            permissions(authenticated)
        )]
        pub revision: [u8; 2],
    }
}
#[cfg(feature = "ble-dfu")]
pub use gatt::DfuService;
pub use gatt::{NusServer, NusService};

/// NUS service UUID, little-endian, for the advertising data.
const NUS_UUID_LE: [u8; 16] = [
    0x9E, 0xCA, 0xDC, 0x24, 0x0E, 0xE5, 0xA9, 0xE0, 0x93, 0xF3, 0xA3, 0xB5, 0x01, 0x00, 0x40, 0x6E,
];
/// Advertised TX power in dBm (ZephCore `BLE_TX_POWER`; the firmware sets the controller to
/// match).
pub const TX_POWER_DBM: i8 = 8;
/// Fast advertising for this long after boot and after each disconnect (ZephCore).
const FAST_ADV_WINDOW: Duration = Duration::from_secs(60);
const FAST_ADV_INTERVAL: Duration = Duration::from_millis(20);
/// ZephCore `CONFIG_ZEPHCORE_BLE_ADV_SLOW_INTERVAL` 338 x 0.625 ms.
const SLOW_ADV_INTERVAL: Duration = Duration::from_micros(211_250);

/// Security level as stored (0 none, 1 encrypted, 2 encrypted and authenticated).
const fn level_code(level: SecurityLevel) -> u8 {
    match level {
        SecurityLevel::NoEncryption => 0,
        SecurityLevel::Encrypted => 1,
        SecurityLevel::EncryptedAuthenticated => 2,
    }
}

const fn level_from_code(code: u8) -> SecurityLevel {
    match code {
        2 => SecurityLevel::EncryptedAuthenticated,
        1 => SecurityLevel::Encrypted,
        _ => SecurityLevel::NoEncryption,
    }
}

/// Converts TrouBLE's bond to the stored record.
fn to_record(bond: &BondInformation) -> BondRecord {
    let mut addr = [0; 6];
    addr.copy_from_slice(bond.identity.addr.addr.raw());
    BondRecord {
        addr_kind: bond.identity.addr.kind.as_raw(),
        addr,
        irk: bond.identity.irk.map(IdentityResolvingKey::to_le_bytes),
        ltk: bond.ltk.to_le_bytes(),
        security_level: level_code(bond.security_level),
        bonded: bond.is_bonded,
    }
}

/// Converts a stored record back to TrouBLE's bond.
fn from_record(rec: &BondRecord) -> BondInformation {
    let identity = Identity {
        addr: Address {
            kind: AddrKind::new(rec.addr_kind),
            addr: BdAddr::new(rec.addr),
        },
        irk: rec.irk.and_then(IdentityResolvingKey::from_le_bytes),
    };
    BondInformation::new(
        identity,
        LongTermKey::from_le_bytes(rec.ltk),
        level_from_code(rec.security_level),
        rec.bonded,
    )
}

/// The stack's bond table as [`BondTable`].
struct StackTable<'a, 'd, C: Controller>(&'a Stack<'d, C, DefaultPacketPool>);

impl<C: Controller> BondTable for StackTable<'_, '_, C> {
    fn records(&self, out: &mut heapless::Vec<BondRecord, STACK_BOND_CAPACITY>) {
        self.0.with_bond_information(|list| {
            for b in list.iter().take(STACK_BOND_CAPACITY) {
                // `take` keeps it within capacity.
                let _ = out.push(to_record(b));
            }
        });
    }

    /// Empties the table from the front: `remove_bond_information` removes the first bond that
    /// matches, and the first entry always matches itself (a stub's identity could resolve to
    /// another bond's IRK).
    fn clear(&mut self) -> Result<(), TableError> {
        for _ in 0..=STACK_BOND_CAPACITY {
            let Some(first) = self
                .0
                .with_bond_information(|list| list.first().map(|b| b.identity))
            else {
                return Ok(());
            };
            if self.0.remove_bond_information(first).is_err() {
                return Err(TableError);
            }
        }
        if self.0.with_bond_information(|list| list.is_empty()) {
            Ok(())
        } else {
            Err(TableError)
        }
    }

    fn add(&mut self, rec: &BondRecord) -> Result<(), TableError> {
        self.0
            .add_bond_information(from_record(rec))
            .map_err(|_| TableError)
    }
}

/// Factory reset hook (unlike ZephCore, bonds are erased too): removes every bond from the stack and erases the store.
/// [`ble_run`] does this itself when [`BleShared::request_factory_reset`] is called; this is
/// for a caller that holds the stack and the store while `ble_run` is not running.
///
/// # Errors
///
/// [`BondStoreError::Device`] if the erase failed.
pub fn clear_stack_bonds<C: Controller, D: BlockDevice>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    bonds: &mut BondStore<D>,
) -> Result<(), BondStoreError> {
    factory_reset(&mut StackTable(stack), bonds)
}

/// Runs the TrouBLE host runner. A runner error is reported and the host stays down: restarting
/// would reset the controller and hide the failure. Never returns.
pub async fn ble_host_run<C: Controller>(runner: &mut Runner<'_, C, DefaultPacketPool>) -> ! {
    let result = runner.run().await;
    log::error!("BLE host runner stopped: {result:?}; BLE is down until reboot");
    pending().await
}

/// Builds the advertising and scan response payloads (ZephCore layout: flags, TX power, complete
/// 128-bit NUS UUID; scan response: complete name).
fn adv_payloads(name: &[u8]) -> Result<([u8; 31], usize, [u8; 31], usize), Error> {
    let mut adv = [0; 31];
    let adv_len = AdStructure::encode_slice(
        &[
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::TxPowerLevel(TX_POWER_DBM),
            AdStructure::CompleteServiceUuids128(&[NUS_UUID_LE]),
        ],
        &mut adv,
    )?;
    let mut scan = [0; 31];
    let scan_len = AdStructure::encode_slice(&[AdStructure::CompleteLocalName(name)], &mut scan)?;
    Ok((adv, adv_len, scan, scan_len))
}

/// Advertises until a central connects: fast for [`FAST_ADV_WINDOW`], then slow. A name change
/// restarts advertising with the new scan response (the GAP name in the GATT server stays as the
/// firmware built it until reboot).
async fn advertise_until_connected<'v, C: Controller>(
    peripheral: &mut Peripheral<'v, C, DefaultPacketPool>,
    shared: &BleShared,
) -> Result<Connection<'v, DefaultPacketPool>, BleHostError<C::Error>> {
    let fast_until = Instant::now() + FAST_ADV_WINDOW;
    loop {
        // Reset before reading: a change after this point restarts the loop.
        shared.name_changed.reset();
        let name = shared.name();
        let (adv, adv_len, scan, scan_len) = adv_payloads(name.as_bytes())?;
        let fast = Instant::now() < fast_until;
        let interval = if fast {
            FAST_ADV_INTERVAL
        } else {
            SLOW_ADV_INTERVAL
        };
        let params = AdvertisementParameters {
            interval_min: interval,
            interval_max: interval,
            ..Default::default()
        };
        let advertiser = peripheral
            .advertise(
                &params,
                Advertisement::ConnectableScannableUndirected {
                    adv_data: &adv[..adv_len],
                    scan_data: &scan[..scan_len],
                },
            )
            .await?;
        if fast {
            log::info!("advertising \"{name}\": 20 ms fast window 60 s");
            match select3(
                advertiser.accept(),
                Timer::at(fast_until),
                shared.name_changed.wait(),
            )
            .await
            {
                Either3::First(conn) => return Ok(conn?),
                Either3::Second(()) => {
                    log::info!("fast advertising window over, switching to 211.25 ms");
                }
                Either3::Third(()) => log::info!("name changed, restarting advertising"),
            }
        } else {
            log::info!("advertising \"{name}\": 211.25 ms interval");
            match select(advertiser.accept(), shared.name_changed.wait()).await {
                Either::First(conn) => return Ok(conn?),
                Either::Second(()) => log::info!("name changed, restarting advertising"),
            }
        }
    }
}

/// Why [`serve`] returned.
enum End {
    /// The link ended.
    Link,
    /// A factory reset was requested; the connection has been asked to close.
    FactoryReset,
}

/// Advertises, pairs (LESC, static passkey), bridges NUS frames to `shared` and persists
/// bonds. Never returns.
///
/// Before it starts, the stored bonds are loaded into the stack. The stack must hold at least
/// [`STACK_BOND_CAPACITY`] bonds, so a pairing (and a possible stub) never meets a full table
/// before eviction.
pub async fn ble_run<C: ConnUpdateController>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    server: &NusServer<'_>,
    shared: &'static BleShared,
    bonds: &mut BondStore<impl BlockDevice>,
    params: &BleParams,
) -> ! {
    stack.set_io_capabilities(IoCapabilities::DisplayOnly);
    stack.set_passkey(Some(params.passkey));
    shared.set_name(params.name);
    let restored = restore_table(&mut StackTable(stack), bonds);
    log::info!("{restored} bond(s) restored");

    let mut peripheral = stack.peripheral();
    let mut backoff = PairBackoff::new();
    loop {
        shared.publish_link(false);
        if !shared.is_enabled() {
            log::info!("BLE off: not advertising");
            if let Either::Second(()) =
                select(shared.wait_enabled(), shared.factory_reset.wait()).await
            {
                reset_bonds(stack, bonds);
            }
            continue;
        }
        if let Some(ms) = backoff.take_pause() {
            // No connectable advertising after a failed pairing. A factory reset still
            // gets through.
            log::warn!("pairing backoff: not advertising for {} s", ms / 1000);
            if let Either::Second(()) = select(
                Timer::after_millis(u64::from(ms)),
                shared.factory_reset.wait(),
            )
            .await
            {
                reset_bonds(stack, bonds);
                continue;
            }
        }
        let conn = match select3(
            advertise_until_connected(&mut peripheral, shared),
            shared.factory_reset.wait(),
            shared.wait_disabled(),
        )
        .await
        {
            Either3::First(Ok(conn)) => conn,
            Either3::First(Err(e)) => {
                log::error!("advertising failed: {e:?}; retrying in 1 s");
                Timer::after_secs(1).await;
                continue;
            }
            Either3::Second(()) => {
                reset_bonds(stack, bonds);
                continue;
            }
            // Switched off while advertising: the loop top waits for it to come back.
            Either3::Third(()) => continue,
        };
        let peer = conn.peer_address();
        log::info!(
            "connected: peer {:?}, {}",
            peer.addr,
            if conn.is_bonded_peer() {
                "known bond (phone should start encryption)"
            } else {
                "no stored bond for this address"
            }
        );
        // Never evict on connect: eviction waits for a completed authenticated pairing.
        if let Err(e) = conn.set_bondable(true) {
            log::warn!("set_bondable failed: {e:?}");
        }
        shared.disconnect.reset();
        shared.tx.clear();
        shared.rx.clear();
        let end = match conn.with_attribute_server(server) {
            Ok(gatt) => serve(stack, server, shared, bonds, params, &mut backoff, &gatt).await,
            // Dropping the connection handle releases (disconnects) the link.
            Err(e) => {
                log::error!("attaching GATT server failed: {e:?}; dropping the connection");
                End::Link
            }
        };
        shared.publish_link(false);
        if matches!(end, End::FactoryReset) {
            reset_bonds(stack, bonds);
        }
    }
}

fn reset_bonds<C: Controller>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    bonds: &mut BondStore<impl BlockDevice>,
) {
    match clear_stack_bonds(stack, bonds) {
        Ok(()) => log::info!("factory reset: bonds cleared and erased"),
        Err(e) => log::error!("factory reset: bond erase failed: {e}"),
    }
}

/// Handles one connection until it ends.
async fn serve<C: ConnUpdateController>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    server: &NusServer<'_>,
    shared: &'static BleShared,
    bonds: &mut BondStore<impl BlockDevice>,
    params: &BleParams,
    backoff: &mut PairBackoff,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
) -> End {
    // A connection that is not authenticated holds the only slot: drop it after 15 s.
    let mut deadline = Some(Instant::now() + Duration::from_millis(SECURITY_TIMEOUT_MS));
    // Set once the link was told to close because it is not authenticated: if no Disconnected
    // event follows by then, the link is abandoned.
    let mut grace: Option<Instant> = None;
    // One backoff step per connection, however many failures it shows.
    let mut failed = false;
    // Pairing really started (the passkey was displayed): only then is a failure penalised.
    let mut pairing_started = false;
    // The link was ever encrypted (a bonded reconnect): never penalised.
    let mut was_encrypted = false;
    let end = loop {
        let up = shared.link_up.load(core::sync::atomic::Ordering::Acquire);
        // `true` when the grace after a disconnect request ran out.
        let timeout = async {
            match (grace, deadline) {
                (Some(g), _) => {
                    Timer::at(g).await;
                    true
                }
                (None, Some(d)) => {
                    Timer::at(d).await;
                    false
                }
                (None, None) => pending().await,
            }
        };
        let outgoing = async {
            if up {
                shared.tx.receive().await
            } else {
                pending().await
            }
        };
        let event = select3(
            conn.next(),
            select4(
                shared.disconnect.wait(),
                shared.factory_reset.wait(),
                timeout,
                shared.conn_params.wait(),
            ),
            outgoing,
        )
        .await;
        match event {
            Either3::First(event) => match event {
                GattConnectionEvent::Disconnected { reason } => {
                    log::info!("disconnected: reason {reason:?}");
                    shared.pairing_ended();
                    break End::Link;
                }
                GattConnectionEvent::PassKeyDisplay(key) => {
                    // The value is never logged.
                    log::info!("pairing: passkey entry, this device displays the static passkey");
                    if key.value() != params.passkey {
                        log::error!("pairing: displayed passkey differs from the configured one");
                    }
                    // Give the person time to type it; a stalled pairing still ends here.
                    // Only the first display moves the deadline: a second one on the same link
                    // must not re-arm the long window.
                    if !pairing_started && deadline.is_some() {
                        deadline = Some(
                            Instant::now() + Duration::from_millis(backoff.passkey_window_ms()),
                        );
                    }
                    pairing_started = true;
                    // The UI shows the PIN while this lasts.
                    shared.pairing_started(
                        u32::try_from(backoff.passkey_window_ms()).unwrap_or(u32::MAX),
                    );
                }
                GattConnectionEvent::PassKeyConfirm(_) => {
                    // Numeric comparison cannot be chosen with DisplayOnly; refuse it.
                    log::error!("pairing: unexpected numeric comparison; cancelling");
                    let _ = conn.pass_key_cancel();
                }
                GattConnectionEvent::PassKeyInput => {
                    log::error!("pairing: unexpected passkey input request; cancelling");
                    let _ = conn.pass_key_cancel();
                }
                GattConnectionEvent::OobRequest => {
                    log::error!("pairing: unexpected OOB request; cancelling");
                    let _ = conn.pass_key_cancel();
                }
                GattConnectionEvent::PairingComplete {
                    security_level,
                    bond,
                } => {
                    shared.pairing_ended();
                    on_pairing_complete(stack, bonds, conn, security_level, bond)
                }
                GattConnectionEvent::PairingFailed(err) => {
                    shared.pairing_ended();
                    log::error!("pairing failed: {err:?}; disconnecting (as ZephCore/upstream)");
                    if !failed && !was_encrypted {
                        failed = true;
                        backoff.on_failure();
                    }
                    conn.raw().disconnect();
                    grace
                        .get_or_insert(Instant::now() + Duration::from_millis(DISCONNECT_GRACE_MS));
                }
                GattConnectionEvent::Encrypted {
                    security_level,
                    bond,
                } => {
                    log::info!(
                        "link encrypted: level {security_level:?} via {}",
                        if bond.is_some() {
                            "stored bond (no pairing needed)"
                        } else {
                            "fresh pairing"
                        }
                    );
                    if security_level != SecurityLevel::EncryptedAuthenticated {
                        log::warn!("link is encrypted but not authenticated: NUS stays locked");
                    }
                }
                GattConnectionEvent::BondLost => {
                    log::warn!("peer re-paired although we hold a bond for it");
                }
                GattConnectionEvent::Gatt { event } => {
                    let enter_dfu = handle_gatt(server, shared, conn, event).await;
                    // Let the write response go out and the DFU app arm its disconnect and
                    // rescan, then ask the mesh task for the reboot. Connection events wait
                    // in the stack meanwhile; the request survives the phone disconnecting.
                    #[cfg(feature = "ble-dfu")]
                    if enter_dfu {
                        Timer::after_millis(DFU_JUMP_DELAY_MS).await;
                        log::info!("buttonless DFU: requesting the reboot to BLE OTA DFU");
                        shared.request_dfu();
                    }
                    #[cfg(not(feature = "ble-dfu"))]
                    let _ = enter_dfu;
                }
                _ => {}
            },
            Either3::Second(Either4::First(())) => {
                log::info!("disconnect requested");
                conn.raw().disconnect();
            }
            Either3::Second(Either4::Second(())) => {
                log::info!("factory reset requested: disconnecting");
                conn.raw().disconnect();
                break End::FactoryReset;
            }
            Either3::Second(Either4::Third(true)) => {
                log::warn!("no disconnect event after the request; abandoning the link");
                break End::Link;
            }
            Either3::Second(Either4::Third(false)) => {
                log::warn!("security timeout: not authenticated, disconnecting");
                // An idle link that never started pairing is just dropped, no backoff.
                if !failed && pairing_started && !was_encrypted {
                    failed = true;
                    backoff.on_failure();
                }
                conn.raw().disconnect();
                deadline = None;
                grace = Some(Instant::now() + Duration::from_millis(DISCONNECT_GRACE_MS));
            }
            Either3::Second(Either4::Fourth(())) => {
                if shared.take_conn_params_request() {
                    request_conn_params(stack, conn).await;
                }
            }
            Either3::Third(frame) => send_frame(server, conn, &frame).await,
        }
        let level = conn.raw().security_level();
        if matches!(
            level,
            Ok(SecurityLevel::Encrypted | SecurityLevel::EncryptedAuthenticated)
        ) {
            was_encrypted = true;
        }
        match level {
            Ok(SecurityLevel::EncryptedAuthenticated) => {
                if deadline.take().is_some() {
                    backoff.on_success();
                }
            }
            // Encrypted but not authenticated: NUS stays locked, so the link is useless; close
            // it rather than let it sit until the deadline.
            Ok(SecurityLevel::Encrypted) if grace.is_none() => {
                log::warn!("link encrypted below authenticated: disconnecting");
                conn.raw().disconnect();
                deadline = None;
                grace = Some(Instant::now() + Duration::from_millis(DISCONNECT_GRACE_MS));
            }
            _ => {}
        }
        refresh_link(server, shared, conn);
    };
    shared.publish_link(false);
    end
}

/// What the post-sync connection-parameter request needs of the controller beyond TrouBLE's
/// own [`Controller`] bound.
pub trait ConnUpdateController:
    Controller + ControllerCmdAsync<LeConnUpdate> + ControllerCmdSync<LeReadLocalSupportedFeatures>
{
}

impl<C> ConnUpdateController for C where
    C: Controller
        + ControllerCmdAsync<LeConnUpdate>
        + ControllerCmdSync<LeReadLocalSupportedFeatures>
{
}

/// Asks the phone for the relaxed post-sync connection parameters. The phone may refuse or pick
/// other values; a failure only costs power, so it is logged and forgotten.
async fn request_conn_params<C: ConnUpdateController>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
) {
    let unit = Duration::from_micros(1_250);
    let params = RequestedConnParams {
        min_connection_interval: unit * u32::from(CONN_INTERVAL_MIN_UNITS),
        max_connection_interval: unit * u32::from(CONN_INTERVAL_MAX_UNITS),
        max_latency: CONN_LATENCY,
        min_event_length: Duration::from_secs(0),
        max_event_length: Duration::from_secs(0),
        supervision_timeout: Duration::from_millis(u64::from(CONN_SUPERVISION_MS)),
    };
    match conn.raw().update_connection_params(stack, &params).await {
        Ok(()) => log::info!("post-sync conn params requested: 15-45 ms, latency 4"),
        Err(e) => log::warn!("post-sync conn param update failed: {e:?}"),
    }
}

/// Connected means encrypted and authenticated with the TX CCCD on.
fn refresh_link(
    server: &NusServer<'_>,
    shared: &BleShared,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
) {
    let authenticated = conn.raw().security_level() == Ok(SecurityLevel::EncryptedAuthenticated);
    shared.publish_link(authenticated && server.nus.tx.should_notify(conn));
}

fn on_pairing_complete<C: Controller>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    bonds: &mut BondStore<impl BlockDevice>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    level: SecurityLevel,
    bond: Option<BondInformation>,
) {
    let mut table = StackTable(stack);
    if level != SecurityLevel::EncryptedAuthenticated {
        log::error!(
            "pairing rejected: level {level:?} is not authenticated; dropping keys and disconnecting"
        );
        if let Some(b) = bond {
            let _ = stack.remove_bond_information(b.identity);
        }
        if tidy_table(&mut table).is_err() {
            log::error!("bond table: cleaning up after the refused pairing failed");
        }
        conn.raw().disconnect();
        return;
    }
    log::info!("pairing ok: LE Secure Connections, authenticated");
    let Some(bond) = bond else {
        log::warn!("pairing finished without bonding (phone did not request it): nothing stored");
        return;
    };
    let new_peer = to_record(&bond);
    if super::bond_list::is_stub(&new_peer) {
        log::warn!(
            "bonding: phone used a private address and sent no identity: the key cannot be found again, not stored"
        );
    }
    // Sanitize, evict the oldest other than the new peer, rebuild the table, save, and let the
    // RAM images drop (each record zeroizes itself).
    match commit_pairing(&mut table, bonds, &new_peer) {
        Commit::Saved {
            stored,
            evicted,
            dropped,
        } => log::info!(
            "bonds saved: {stored} stored, {evicted} evicted, {} stub(s) and {} duplicate(s) dropped",
            dropped.stubs,
            dropped.duplicates
        ),
        Commit::RebuildFailed => {
            log::error!("bond table rebuild failed: bonds not persisted");
        }
        Commit::SaveFailed(e) => log::error!("bond save failed: {e}"),
    }
}

/// Answers one GATT request. Returns true when it was an accepted buttonless DFU command: the
/// caller then requests the reboot after [`DFU_JUMP_DELAY_MS`].
async fn handle_gatt(
    server: &NusServer<'_>,
    shared: &BleShared,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    event: GattEvent<'_, '_, DefaultPacketPool>,
) -> bool {
    let rx_handle = server.nus.rx.handle;
    let tx_cccd = server.nus.tx.cccd_handle;
    let mut enter_dfu = false;
    let reply = match event {
        GattEvent::NotAllowed(e) => {
            log::warn!(
                "ATT request to handle {} refused (link level {:?}): phone must pair",
                e.handle(),
                conn.raw().security_level()
            );
            e.accept()
        }
        GattEvent::Write(e) if e.handle() == rx_handle => {
            let verdict = e.with_data(|offset, data| shared.accept_write(offset, data));
            match verdict {
                WriteVerdict::Accepted => e.accept(),
                WriteVerdict::InvalidLength => {
                    log::warn!("NUS RX rejected: empty, at an offset or too long");
                    e.reject(AttErrorCode::INVALID_ATTRIBUTE_VALUE_LENGTH)
                }
                WriteVerdict::QueueFull => {
                    log::warn!("NUS RX rejected: receive queue full");
                    e.reject(AttErrorCode::INSUFFICIENT_RESOURCES)
                }
            }
        }
        GattEvent::Write(e) if Some(e.handle()) == tx_cccd => {
            e.with_data(|_, d| {
                log::info!(
                    "NUS TX notifications {}",
                    if d.first().is_some_and(|b| b & 1 != 0) {
                        "on"
                    } else {
                        "off"
                    }
                );
            });
            e.accept()
        }
        // The stack already refuses an unauthenticated link (the attribute permission); the
        // level is checked again here because this write reboots the node.
        #[cfg(feature = "ble-dfu")]
        GattEvent::Write(e) if e.handle() == server.dfu.control.handle => {
            let authenticated =
                conn.raw().security_level() == Ok(SecurityLevel::EncryptedAuthenticated);
            match e.with_data(|offset, data| dfu_control_verdict(authenticated, offset, data)) {
                DfuControl::Enter => {
                    log::info!("buttonless DFU requested: rebooting to BLE OTA DFU");
                    enter_dfu = true;
                    e.accept()
                }
                DfuControl::Ignore => e.accept(),
                DfuControl::NotAuthenticated => {
                    log::warn!("buttonless DFU refused: link not authenticated");
                    e.reject(AttErrorCode::INSUFFICIENT_AUTHENTICATION)
                }
            }
        }
        other => other.accept(),
    };
    match reply {
        Ok(r) => r.send().await,
        Err(e) => {
            log::warn!("GATT response failed: {e:?}");
            // No reboot unless the phone got its answer.
            enter_dfu = false;
        }
    }
    enter_dfu
}

/// Sends one frame as one notification, only on an authenticated, subscribed link and when it
/// fits the MTU (so TrouBLE never needs to start encryption itself).
async fn send_frame(
    server: &NusServer<'_>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    frame: &[u8],
) {
    let verdict = notify_verdict(
        conn.raw().security_level() == Ok(SecurityLevel::EncryptedAuthenticated),
        server.nus.tx.should_notify(conn),
        conn.raw().att_mtu(),
        frame.len(),
    );
    match verdict {
        NotifyVerdict::Send => {
            if let Err(e) = server.nus.tx.notify_raw(conn, frame, false).await {
                log::warn!("NUS TX failed: {e:?}");
            }
        }
        NotifyVerdict::NotAuthenticated => log::warn!("NUS TX dropped: link not authenticated"),
        NotifyVerdict::NotSubscribed => log::warn!("NUS TX dropped: notifications not enabled"),
        NotifyVerdict::TooBig => log::warn!(
            "NUS TX dropped: {} bytes exceed ATT MTU {} - 3",
            frame.len(),
            conn.raw().att_mtu()
        ),
    }
}

/// The attribute table as a phone sees it. Bonded phones cache the handles, so a change here
/// strands them until they rediscover: these tests pin every handle.
#[cfg(test)]
mod tests {
    use std::format;
    use std::string::String;
    use std::vec::Vec;

    use super::*;

    fn server() -> NusServer<'static> {
        NusServer::new_with_config(GapConfig::Peripheral(PeripheralConfig {
            name: "MeshCore-test",
            appearance: &appearance::UNKNOWN,
        }))
        .expect("the test name fits the GAP name limit")
    }

    /// A UUID as text: four hex digits for a 16-bit one, the usual dashed form for a 128-bit one.
    fn uuid_text(raw: &[u8]) -> String {
        if raw.len() == 2 {
            return format!("{:04x}", u16::from_le_bytes([raw[0], raw[1]]));
        }
        let hex: String = raw.iter().rev().map(|b| format!("{b:02x}")).collect();
        format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        )
    }

    /// Every attribute: handle, type UUID and, for a service declaration, the service UUID.
    fn dump(s: &NusServer<'_>) -> Vec<(u16, String)> {
        let table = s.table();
        (1..=u16::try_from(table.len()).expect("small table"))
            .map(|h| {
                let ty = uuid_text(table.uuid(h).expect("handle in range").as_raw());
                let text = if ty == "2800" {
                    let mut buf = [0u8; 16];
                    let n = table.read(h, 0, &mut buf).expect("service value");
                    format!("2800 {}", uuid_text(&buf[..n]))
                } else {
                    ty
                };
                (h, text)
            })
            .collect()
    }

    /// GAP, GATT and NUS, as every image has them: these handles must never move.
    const BASE: [(u16, &str); 12] = [
        (1, "2800 1800"),
        (2, "2803"),
        (3, "2a00"),
        (4, "2803"),
        (5, "2a01"),
        (6, "2800 1801"),
        (7, "2800 6e400001-b5a3-f393-e0a9-e50e24dcca9e"),
        (8, "2803"),
        (9, "6e400003-b5a3-f393-e0a9-e50e24dcca9e"),
        (10, "2902"),
        (11, "2803"),
        (12, "6e400002-b5a3-f393-e0a9-e50e24dcca9e"),
    ];

    /// The buttonless DFU service, after NUS.
    #[cfg(feature = "ble-dfu")]
    const DFU: [(u16, &str); 8] = [
        (13, "2800 00001530-1212-efde-1523-785feabcd123"),
        (14, "2803"),
        (15, "00001531-1212-efde-1523-785feabcd123"),
        (16, "2902"),
        (17, "2803"),
        (18, "00001532-1212-efde-1523-785feabcd123"),
        (19, "2803"),
        (20, "00001534-1212-efde-1523-785feabcd123"),
    ];

    fn owned(rows: &[(u16, &str)]) -> Vec<(u16, String)> {
        rows.iter().map(|&(h, t)| (h, t.into())).collect()
    }

    /// One server per test binary: crates.io TrouBLE 0.8 keeps the GAP name in a one-shot
    /// `StaticCell` (the vendored copy the firmware uses does not), so every check runs here.
    #[test]
    fn attribute_table() {
        let s = server();
        keeps_the_nus_handles(&s);
        #[cfg(feature = "ble-dfu")]
        {
            dfu_service_comes_last(&s);
            dfu_attributes_need_an_authenticated_link(&s);
            dfu_revision_reads_0x0001(&s);
        }
    }

    fn keeps_the_nus_handles(s: &NusServer<'_>) {
        let table = dump(s);
        assert_eq!(table[..BASE.len()], owned(&BASE)[..]);
        assert_eq!(s.nus.tx.handle, 9);
        assert_eq!(s.nus.rx.handle, 12);
        #[cfg(not(feature = "ble-dfu"))]
        assert_eq!(table.len(), BASE.len());
    }

    #[cfg(feature = "ble-dfu")]
    fn dfu_service_comes_last(s: &NusServer<'_>) {
        let mut expected = owned(&BASE);
        expected.extend(owned(&DFU));
        assert_eq!(dump(s), expected);
        assert_eq!(s.dfu.control.handle, 15);
        assert_eq!(s.dfu.packet.handle, 18);
        assert_eq!(s.dfu.revision.handle, 20);
    }

    #[cfg(feature = "ble-dfu")]
    fn dfu_attributes_need_an_authenticated_link(s: &NusServer<'_>) {
        use trouble_host::attribute::PermissionLevel::{AuthenticationRequired, NotAllowed};
        let perm = |h: u16| {
            let p = s.table().permissions(h).expect("handle in range");
            (p.read, p.write)
        };
        assert_eq!(
            perm(s.dfu.control.handle),
            (NotAllowed, AuthenticationRequired)
        );
        assert_eq!(
            perm(s.dfu.packet.handle),
            (NotAllowed, AuthenticationRequired)
        );
        assert_eq!(
            perm(s.dfu.revision.handle),
            (AuthenticationRequired, NotAllowed)
        );
        // The control point's CCCD (handle 16) as the NUS TX one (handle 10).
        assert_eq!(perm(16), perm(10));
        // NUS, for comparison: the same rule.
        assert_eq!(perm(s.nus.rx.handle), (NotAllowed, AuthenticationRequired));
    }

    #[cfg(feature = "ble-dfu")]
    fn dfu_revision_reads_0x0001(s: &NusServer<'_>) {
        let mut buf = [0u8; 4];
        let n = s
            .table()
            .read(s.dfu.revision.handle, 0, &mut buf)
            .expect("revision value");
        assert_eq!(buf[..n], super::super::DFU_REVISION);
    }
}
