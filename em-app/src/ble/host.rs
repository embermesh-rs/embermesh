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
//! - with `ble-ota`, every attribute of the update service needs the same; its CTRL and DATA
//!   writes go to the firmware's port, which checks the bond and the rest itself;
//! - no SMP Security Request is ever sent (reactive pairing);
//! - IO capability DisplayOnly with a fixed passkey, bonding on, LE Secure Connections only
//!   (TrouBLE is built without `legacy-pairing`, so legacy pairing does not exist);
//! - advertising uses the identity address; connection parameters are left alone until the app's initial sync is done, then
//!   requested once (15-45 ms, latency 4, supervision 5 s; ZephCore `zephcore_ble_conn_params_ready`).
//!   A burst of app writes asks for 15-30 ms, latency 0 (see [`super::ConnPace`]), and 15 s without writes
//!   goes back to the relaxed ones. With `ble-ota`, a settled link whose supervision timeout is below
//!   2 s is asked for the relaxed ones once (see [`super::TimeoutAsk`]);
//! - a connection that does not get encrypted within 15 s is dropped;
//! - the passkey and frame contents are never logged.
//!
//! The attribute table is ZephCore's, handle for handle (see [`new_server`]), so a phone keeps
//! its cached handles across ZephCore and EmberMesh. A bonded phone that subscribed to Service
//! Changed and last saw another table (another layout, or a bond from an image before this one)
//! gets a Service Changed indication for the whole range 1 s after its link is encrypted, as
//! ZephCore's per-peer layout version does; the subscription and the table it saw are stored
//! with its bond.

use core::future::pending;

use bt_hci::cmd::le::{LeConnUpdate, LeReadLocalSupportedFeatures};
use bt_hci::controller::{ControllerCmdAsync, ControllerCmdSync};
use embassy_futures::select::{Either, Either3, Either5, select, select3, select5};
use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use trouble_host::prelude::*;

use super::bonds::{
    BondRecord, BondStore, BondStoreError, BondTable, Commit, GattSave, PeerGatt, PeerId, PeerLink,
    STACK_BOND_CAPACITY, TableError, commit_pairing, factory_reset, reload_table, restore_table,
};
use super::{
    BleParams, BleShared, CONN_INTERVAL_MAX_UNITS, CONN_INTERVAL_MIN_UNITS, CONN_LATENCY,
    CONN_SUPERVISION_MS, ConnPace, DISCONNECT_GRACE_MS, DeviceInformation, FAST_INTERVAL_MAX_UNITS,
    FAST_INTERVAL_MIN_UNITS, FAST_LATENCY, NameWrite, NotifyVerdict, PPCP_LATENCY,
    PPCP_MAX_INTERVAL_UNITS, PPCP_MIN_INTERVAL_UNITS, PPCP_TIMEOUT_UNITS, PaceRequest, PairBackoff,
    SC_CONFIRM_TIMEOUT_MS, SC_INDICATE_DELAY_MS, SC_RANGE_ALL, SECURITY_TIMEOUT_MS, ScAttempts,
    WriteVerdict, cccd_indicates, gap_name_write_verdict, notify_verdict, reconnect_plan,
    service_changed_due, table_tag,
};
#[cfg(feature = "ble-dfu")]
use super::{DFU_JUMP_DELAY_MS, DfuControl, dfu_control_verdict};
#[cfg(feature = "ble-ota")]
use super::{
    SHORT_SUPERVISION_MS, TimeoutAsk,
    bonds::{MAX_BONDS, StoredBond},
    ota_port::{BondEvent, OTA_NOTIFY, OtaLink, ota_port, trusted_now},
    ota_proto::{INFO_LEN, STATUS_LEN},
};
use crate::storage::device::BlockDevice;

/// The GATT server types. The `gatt_server` / `gatt_service` macros generate undocumented
/// public items, hence the lint allowance for this module only.
#[allow(missing_docs)]
mod gatt {
    use embermesh::link::Frame;
    use trouble_host::prelude::*;

    // ZephCore's handles assume a peripheral-only GAP service: TrouBLE with `central` and
    // `security` adds Central Address Resolution between Appearance and PPCP, moving every
    // handle after 9.
    const _: () = assert!(
        trouble_host::gap::GAP_SERVICE_ATTRIBUTE_COUNT == 11,
        "trouble-host built with `central`: the GAP service would not match ZephCore's handles"
    );

    /// Attributes of the Device Information Service: the service and four read-only strings.
    pub const DIS_ATTRIBUTE_COUNT: usize = 1 + 4 * 2;

    /// The attribute table's size: GATT and GAP (the most the GAP builder adds), DIS, NUS and,
    /// with `ble-dfu`, DFU.
    #[cfg(not(feature = "ble-ota"))]
    pub const ATTRIBUTE_TABLE_SIZE: usize = trouble_host::gap::GAP_SERVICE_ATTRIBUTE_COUNT
        + DIS_ATTRIBUTE_COUNT
        + NusService::ATTRIBUTE_COUNT
        + DFU_ATTRIBUTE_COUNT;
    /// The attribute table's size: GATT and GAP (the most the GAP builder adds), DIS, NUS, with
    /// `ble-dfu` DFU, and the update service.
    #[cfg(feature = "ble-ota")]
    pub const ATTRIBUTE_TABLE_SIZE: usize = trouble_host::gap::GAP_SERVICE_ATTRIBUTE_COUNT
        + DIS_ATTRIBUTE_COUNT
        + NusService::ATTRIBUTE_COUNT
        + DFU_ATTRIBUTE_COUNT
        + OtaService::ATTRIBUTE_COUNT;

    #[cfg(feature = "ble-dfu")]
    const DFU_ATTRIBUTE_COUNT: usize = DfuService::ATTRIBUTE_COUNT;
    #[cfg(not(feature = "ble-dfu"))]
    const DFU_ATTRIBUTE_COUNT: usize = 0;

    /// The GATT server: GATT (Service Changed), GAP, Device Information (added by
    /// [`super::new_server`] before these), the authenticated NUS service and, with `ble-dfu`,
    /// the buttonless DFU service. Services get their handles in this order, ZephCore's, so the
    /// DFU service comes last: a phone bonded to an image without it keeps every other handle.
    #[gatt_server(attribute_table_size = ATTRIBUTE_TABLE_SIZE)]
    pub struct NusServer {
        /// Nordic UART Service.
        pub nus: NusService,
        /// Legacy buttonless DFU service.
        #[cfg(feature = "ble-dfu")]
        pub dfu: DfuService,
        /// The Bluetooth update service, last: handles 27 to 36 (35 to 44 with DFU).
        #[cfg(feature = "ble-ota")]
        pub ota: OtaService,
    }

    /// The Bluetooth update service (see [`crate::ble::ota_proto`]). Every attribute, the
    /// STATUS CCCD included, needs an authenticated link. CTRL and DATA writes go to the port
    /// and are never stored; INFO and STATUS are set from the port just before each read.
    #[cfg(feature = "ble-ota")]
    #[gatt_service(uuid = "e1f40001-6d2b-4c51-8f0e-3a9b7c5d2e10")]
    pub struct OtaService {
        /// INFO: read.
        #[characteristic(
            uuid = "e1f40002-6d2b-4c51-8f0e-3a9b7c5d2e10",
            read,
            value = [0; crate::ble::ota_proto::INFO_LEN],
            permissions(authenticated)
        )]
        pub info: [u8; crate::ble::ota_proto::INFO_LEN],
        /// CTRL: write with response.
        #[characteristic(
            uuid = "e1f40003-6d2b-4c51-8f0e-3a9b7c5d2e10",
            write,
            permissions(authenticated)
        )]
        pub ctrl: u8,
        /// DATA: write without response.
        #[characteristic(
            uuid = "e1f40004-6d2b-4c51-8f0e-3a9b7c5d2e10",
            write_without_response,
            permissions(authenticated)
        )]
        pub data: u8,
        /// STATUS: read and notify.
        #[characteristic(
            uuid = "e1f40005-6d2b-4c51-8f0e-3a9b7c5d2e10",
            read,
            notify,
            value = [0; crate::ble::ota_proto::STATUS_LEN],
            permissions(authenticated)
        )]
        pub status: [u8; crate::ble::ota_proto::STATUS_LEN],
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
#[cfg(feature = "ble-ota")]
pub use gatt::OtaService;
pub use gatt::{NusServer, NusService};

/// Service Changed value handle: the GATT service comes first (ZephCore, Zephyr `_1_gatt_svc`).
const SC_VALUE_HANDLE: u16 = 3;
/// GAP Device Name value handle.
const DEVICE_NAME_VALUE_HANDLE: u16 = 7;

/// Builds the GATT server with ZephCore's attribute table (Zephyr's GATT and GAP services as
/// ZephCore configures them, then DIS, NUS and DFU):
///
/// | Handles | Service | Contents |
/// |---|---|---|
/// | 1-4 | GATT 0x1801 | Service Changed (indicate; CCCD open) |
/// | 5-11 | GAP 0x1800 | Device Name (read; write needs encryption), Appearance, PPCP |
/// | 12-20 | DIS 0x180A | Model Number, Manufacturer Name, Firmware Revision, Software Revision |
/// | 21-26 | NUS | TX (notify; CCCD needs authentication), RX (write, write without response; authenticated) |
/// | 27-34 | DFU 0x1530 (`ble-dfu`) | Control Point (write, notify), Packet (write without response), Revision (read); all authenticated |
/// | 27-36 | Update (`ble-ota`; 35-44 with DFU) | INFO (read), CTRL (write), DATA (write without response), STATUS (read, notify); all authenticated |
///
/// # Errors
///
/// The GAP builder's message when `name` is longer than it accepts.
pub fn new_server<'v>(
    name: &'v str,
    info: &DeviceInformation<'v>,
) -> Result<NusServer<'v>, &'static str> {
    let mut table = AttributeTable::new();
    add_base_services(&mut table, name, info)?;
    Ok(NusServer::new(table))
}

/// Adds the services before NUS: GATT, GAP and DIS.
fn add_base_services<'v, M: RawMutex, const MAX: usize>(
    table: &mut AttributeTable<'v, M, MAX>,
    name: &'v str,
    info: &DeviceInformation<'v>,
) -> Result<(), &'static str> {
    GapConfig::Peripheral(PeripheralConfig {
        name,
        appearance: &appearance::UNKNOWN,
        service_changed: true,
        // Zephyr `CONFIG_BT_DEVICE_NAME_GATT_WRITABLE_ENCRYPT`, which ZephCore's builds have.
        device_name_write: Some(PermissionLevel::EncryptionRequired),
        preferred_connection_parameters: Some(PreferredConnectionParameters {
            min_interval: PPCP_MIN_INTERVAL_UNITS,
            max_interval: PPCP_MAX_INTERVAL_UNITS,
            latency: PPCP_LATENCY,
            timeout: PPCP_TIMEOUT_UNITS,
        }),
    })
    .build(table)?;
    let mut dis = table.add_service(Service::new(service::DEVICE_INFORMATION));
    dis.add_characteristic_ro(characteristic::MODEL_NUMBER_STRING, info.model);
    dis.add_characteristic_ro(characteristic::MANUFACTURER_NAME_STRING, info.manufacturer);
    dis.add_characteristic_ro(
        characteristic::FIRMWARE_REVISION_STRING,
        info.firmware_revision,
    );
    dis.add_characteristic_ro(
        characteristic::SOFTWARE_REVISION_STRING,
        info.software_revision,
    );
    dis.build();
    Ok(())
}

/// A CCCD as an attribute handle, to read or restore a peer's value through the connection.
struct Cccd(u16);

impl AttributeHandle for Cccd {
    type Value = [u8; 2];

    fn handle(&self) -> u16 {
        self.0
    }
}

/// The Service Changed characteristic and the table's tag, found once per [`ble_run`].
struct ServiceChanged {
    /// The characteristic (its CCCD is `cccd`).
    chr: Characteristic<[u8; 4]>,
    /// Its CCCD handle.
    cccd: u16,
    /// [`table_tag`] of this server's table.
    tag: u32,
}

impl ServiceChanged {
    fn find(server: &NusServer<'_>) -> Option<Self> {
        let chr = server
            .table()
            .find_characteristic_by_value_handle::<[u8; 4]>(SC_VALUE_HANDLE)
            .ok()?;
        let cccd = chr.cccd_handle?;
        Some(Self {
            chr,
            cccd,
            tag: table_tag(server.table().hash()),
        })
    }

    /// The peer's CCCD on this link has indications on.
    fn subscribed(&self, conn: &GattConnection<'_, '_, DefaultPacketPool>) -> bool {
        conn.get(&Cccd(self.cccd)).is_ok_and(cccd_indicates)
    }
}

/// A bond's identity address, to find its stored record.
fn identity_of(bond: &BondInformation) -> PeerId {
    let mut addr = [0; 6];
    addr.copy_from_slice(bond.identity.addr.addr.raw());
    PeerId {
        addr_kind: bond.identity.addr.kind.as_raw(),
        addr,
    }
}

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
        // Not part of the stack's bond; filled from the store or by the caller.
        gatt: PeerGatt::default(),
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

/// Advertising interval while a central is connected (the update service's coexistence: a web
/// page on the same phone can find the device in its chooser).
#[cfg(feature = "ble-ota")]
const CONNECTED_ADV_INTERVAL: Duration = Duration::from_secs(1);

/// The advertisement while a central is connected: the same payloads, never connectable, so no
/// second central can connect.
#[cfg(feature = "ble-ota")]
const fn connected_advertisement<'a>(adv: &'a [u8], scan: &'a [u8]) -> Advertisement<'a> {
    Advertisement::NonconnectableScannableUndirected {
        adv_data: adv,
        scan_data: scan,
    }
}

/// Starts the non-connectable advertising that runs while a central is connected; it stops when
/// the returned advertiser is dropped (the link ends). `None` when the controller refuses it:
/// the device is then not visible while connected, nothing else changes.
#[cfg(feature = "ble-ota")]
async fn advertise_while_connected<'d, C: Controller>(
    peripheral: &mut Peripheral<'d, C, DefaultPacketPool>,
    shared: &BleShared,
) -> Option<Advertiser<'d, C, DefaultPacketPool>> {
    let name = shared.name();
    let (adv, adv_len, scan, scan_len) = adv_payloads(name.as_bytes()).ok()?;
    let params = AdvertisementParameters {
        interval_min: CONNECTED_ADV_INTERVAL,
        interval_max: CONNECTED_ADV_INTERVAL,
        ..Default::default()
    };
    match peripheral
        .advertise(
            &params,
            connected_advertisement(&adv[..adv_len], &scan[..scan_len]),
        )
        .await
    {
        Ok(a) => Some(a),
        Err(e) => {
            log::warn!("non-connectable advertising while connected failed: {e:?}");
            None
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
    // A phone that offers no MITM-capable method (Just Works) is refused at the Pairing Request:
    // it would otherwise run, and replace a bond, before the level check in `on_pairing_complete`.
    stack.set_require_mitm(true);
    shared.set_name(params.name);
    let restored = restore_table(&mut StackTable(stack), bonds);
    log::info!("{restored} bond(s) restored");
    #[cfg(feature = "ble-ota")]
    ota_stored(bonds);
    // Each connection's number for the update port.
    #[cfg(feature = "ble-ota")]
    let mut conn_seq: u32 = 0;
    let sc = ServiceChanged::find(server);
    match &sc {
        Some(sc) => log::info!("GATT table tag {:08x}", sc.tag),
        None => log::error!("Service Changed characteristic not found: no table change notices"),
    }

    let mut peripheral = stack.peripheral();
    let mut backoff = PairBackoff::new();
    let mut sc_attempts = ScAttempts::new();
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
        #[cfg(not(feature = "ble-ota"))]
        log::info!(
            "connected: peer {:?}, {}",
            peer.addr,
            if conn.is_bonded_peer() {
                "known bond (phone should start encryption)"
            } else {
                "no stored bond for this address"
            }
        );
        // The address kind and its last two octets only, as the device shows a peer.
        #[cfg(feature = "ble-ota")]
        {
            let a = peer.addr.raw();
            log::info!(
                "connected: peer {:?} ..:{:02X}:{:02X}, {}",
                peer.kind,
                a.get(1).copied().unwrap_or(0),
                a.first().copied().unwrap_or(0),
                if conn.is_bonded_peer() {
                    "known bond (phone should start encryption)"
                } else {
                    "no stored bond for this address"
                }
            );
        }
        // Never evict on connect: eviction waits for a completed authenticated pairing.
        if let Err(e) = conn.set_bondable(true) {
            log::warn!("set_bondable failed: {e:?}");
        }
        shared.disconnect.reset();
        shared.tx.clear();
        shared.rx.clear();
        #[cfg(feature = "ble-ota")]
        let conn_id = {
            conn_seq = conn_seq.wrapping_add(1);
            conn_seq
        };
        let end = match conn.with_attribute_server(server) {
            Ok(gatt) => {
                let ctx = Ctx {
                    stack,
                    server,
                    shared,
                    params,
                    sc: sc.as_ref(),
                    #[cfg(feature = "ble-ota")]
                    conn_id,
                };
                let served = serve(&ctx, bonds, &mut backoff, &mut sc_attempts, &gatt);
                // Advertising while connected starts beside the served link, never before it:
                // a controller slow to take the command does not hold the link up. It stops
                // when the link ends (the advertiser is dropped with this future), before a
                // pairing backoff starts.
                #[cfg(feature = "ble-ota")]
                let served = async {
                    let visible = async {
                        let _visible = advertise_while_connected(&mut peripheral, shared).await;
                        core::future::pending::<core::convert::Infallible>().await
                    };
                    match select(served, visible).await {
                        Either::First(end) => end,
                        Either::Second(never) => match never {},
                    }
                };
                served.await
            }
            // Dropping the connection handle releases (disconnects) the link.
            Err(e) => {
                log::error!("attaching GATT server failed: {e:?}; dropping the connection");
                End::Link
            }
        };
        shared.publish_link(false);
        #[cfg(feature = "ble-ota")]
        {
            ota_snapshots_clear(server);
            if let Some(port) = ota_port() {
                port.link_down(conn_id);
            }
        }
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
    // Whether or not the erase worked, no bond is trusted for updates any more.
    #[cfg(feature = "ble-ota")]
    if let Some(port) = ota_port() {
        port.bond_event(BondEvent::FactoryReset);
    }
}

/// Reports the store's bonds to the update port (nothing when the store cannot be read).
#[cfg(feature = "ble-ota")]
fn ota_stored(bonds: &mut BondStore<impl BlockDevice>) {
    let Some(port) = ota_port() else {
        return;
    };
    let mut list = heapless::Vec::<StoredBond, MAX_BONDS>::new();
    if bonds.stored_bonds(&mut list).is_ok() {
        port.bond_event(BondEvent::Stored(&list));
    }
}

/// Reports a completed pairing of `id` to the update port: `saved` when its bond was saved and is
/// not a stub, `authenticated` when the link reached that level.
#[cfg(feature = "ble-ota")]
fn ota_paired(
    bonds: &mut BondStore<impl BlockDevice>,
    id: Option<PeerId>,
    authenticated: bool,
    saved: bool,
) {
    let Some(port) = ota_port() else {
        return;
    };
    let mut list = heapless::Vec::<StoredBond, MAX_BONDS>::new();
    let stored = bonds.stored_bonds(&mut list).ok().map(|()| list.as_slice());
    match (id, stored) {
        // `saved` already excludes a stub.
        (Some(id), stored) => port.bond_event(BondEvent::Paired {
            id,
            trusted_now: trusted_now(authenticated, saved, false, port.boot_passkey_default()),
            stored,
        }),
        // No bond came with it (nothing stored): the list still follows the store.
        (None, Some(stored)) => port.bond_event(BondEvent::Stored(stored)),
        (None, None) => {}
    }
}

/// What a connection's handler needs besides the connection, the bond store and the backoff.
struct Ctx<'a, 'd, 'v, C: Controller> {
    stack: &'a Stack<'d, C, DefaultPacketPool>,
    server: &'a NusServer<'v>,
    shared: &'static BleShared,
    params: &'a BleParams,
    /// `None` if the table has no Service Changed characteristic (a bug; logged at start).
    sc: Option<&'a ServiceChanged>,
    /// This connection's number for the update port.
    #[cfg(feature = "ble-ota")]
    conn_id: u32,
}

/// What woke the connection loop's timer.
enum Wake {
    /// The grace after a disconnect request ran out.
    Grace,
    /// The link did not get authenticated in time.
    Security,
    /// Time to send a due Service Changed indication.
    ServiceChanged,
}

/// Handles one connection until it ends.
async fn serve<C: ConnUpdateController>(
    ctx: &Ctx<'_, '_, '_, C>,
    bonds: &mut BondStore<impl BlockDevice>,
    backoff: &mut PairBackoff,
    sc_attempts: &mut ScAttempts,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
) -> End {
    let Ctx {
        stack,
        server,
        shared,
        params,
        sc,
        ..
    } = *ctx;
    // A connection that is not authenticated holds the only slot: drop it after 15 s.
    let mut deadline = Some(Instant::now() + Duration::from_millis(SECURITY_TIMEOUT_MS));
    // The bonded peer on this link, once known (a stored bond's reconnect, or a new pairing).
    let mut peer: Option<PeerLink> = None;
    // When a due Service Changed indication goes out.
    let mut sc_at: Option<Instant> = None;
    // Set once the link was told to close because it is not authenticated: if no Disconnected
    // event follows by then, the link is abandoned.
    let mut grace: Option<Instant> = None;
    // One backoff step per connection, however many failures it shows.
    let mut failed = false;
    // Pairing really started (the passkey was displayed): only then is a failure penalised.
    let mut pairing_started = false;
    // The link was ever encrypted (a bonded reconnect): never penalised.
    let mut was_encrypted = false;
    // Connection-parameter pacing for this link: every connection starts from `new()` (the
    // phone's parameters, no refusals) and the state is dropped with the link.
    let mut pace = ConnPace::new();
    // The one request for a longer supervision timeout, and whether a pairing is under way.
    #[cfg(feature = "ble-ota")]
    let (mut timeout_ask, mut pairing) = (TimeoutAsk::new(), false);
    let end = loop {
        let up = shared.link_up.load(core::sync::atomic::Ordering::Acquire);
        let timeout = async {
            if let Some(g) = grace {
                Timer::at(g).await;
                return Wake::Grace;
            }
            match (deadline, sc_at) {
                (Some(d), Some(s)) if s < d => {
                    Timer::at(s).await;
                    Wake::ServiceChanged
                }
                (Some(d), _) => {
                    Timer::at(d).await;
                    Wake::Security
                }
                (None, Some(s)) => {
                    Timer::at(s).await;
                    Wake::ServiceChanged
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
        // The update service's STATUS notifications go out with the frames.
        #[cfg(feature = "ble-ota")]
        let outgoing = select(outgoing, OTA_NOTIFY.wait());
        let pace_timer = async {
            let now = pace_now_ms();
            let due = pace.due_ms(now);
            #[cfg(feature = "ble-ota")]
            let due = due.into_iter().chain(timeout_ask.due_ms(now)).min();
            match due {
                Some(ms) => Timer::after_millis(u64::from(ms)).await,
                None => pending().await,
            }
        };
        let event = select3(
            conn.next(),
            select5(
                shared.disconnect.wait(),
                shared.factory_reset.wait(),
                timeout,
                shared.conn_params.wait(),
                pace_timer,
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
                    #[cfg(feature = "ble-ota")]
                    {
                        pairing = true;
                    }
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
                    // A new pairing has just discovered this table (ZephCore marks the peer
                    // current): no Service Changed for it.
                    let gatt = PeerGatt {
                        service_changed: sc.is_some_and(|sc| sc.subscribed(conn)),
                        table_tag: sc.map_or(0, |sc| sc.tag),
                    };
                    if security_level == SecurityLevel::EncryptedAuthenticated
                        && let Some(b) = &bond
                    {
                        // `on_pairing_complete` stores `gatt` with the new bond.
                        peer = Some(PeerLink::new(identity_of(b), gatt));
                        sc_at = None;
                    }
                    #[cfg(not(feature = "ble-ota"))]
                    on_pairing_complete(stack, bonds, conn, security_level, bond, gatt);
                    #[cfg(feature = "ble-ota")]
                    {
                        pairing = false;
                        let id = bond.as_ref().map(identity_of);
                        let authenticated = security_level == SecurityLevel::EncryptedAuthenticated;
                        let saved =
                            on_pairing_complete(stack, bonds, conn, security_level, bond, gatt);
                        ota_paired(bonds, id, authenticated, saved);
                    }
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
                    } else if let (Some(b), Some(sc)) = (&bond, sc) {
                        let (link, schedule) = bonded_reconnect(sc, bonds, conn, b);
                        peer = link;
                        if schedule {
                            sc_at =
                                Some(Instant::now() + Duration::from_millis(SC_INDICATE_DELAY_MS));
                        }
                    }
                }
                GattConnectionEvent::BondLost => {
                    log::warn!("peer re-paired although we hold a bond for it");
                }
                GattConnectionEvent::Gatt { event } => {
                    // The update service's requests go to its port; everything else on.
                    #[cfg(feature = "ble-ota")]
                    let event =
                        match ota_gatt(server, &ota_link(ctx, peer.as_ref(), conn), event).await {
                            OtaRoute::NotOurs(e) => e,
                            OtaRoute::Done { data } => {
                                // An image write counts as an app write for the pacing.
                                if data && let Some(req) = pace.on_write(pace_now_ms()) {
                                    request_pace(stack, conn, &mut pace, req).await;
                                }
                                // Its attributes need an authenticated link, so the link's level
                                // checks below have nothing to do for it.
                                continue;
                            }
                        };
                    let sc_cccd = sc.map(|sc| sc.cccd);
                    let (enter_dfu, sc_written, rx_written) =
                        handle_gatt(server, shared, conn, event, sc_cccd).await;
                    if rx_written && let Some(req) = pace.on_write(pace_now_ms()) {
                        request_pace(stack, conn, &mut pace, req).await;
                    }
                    // Before `peer` is set (the link not yet encrypted with a stored bond), a
                    // write is not the bonded phone's: `bonded_reconnect` replaces it.
                    if sc_written
                        && let (Some(sc), Some(p)) = (sc, peer.as_mut())
                        && sc_subscription_changed(sc, conn, p)
                    {
                        sc_at = Some(Instant::now() + Duration::from_millis(SC_INDICATE_DELAY_MS));
                    }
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
            Either3::Second(Either5::First(())) => {
                log::info!("disconnect requested");
                conn.raw().disconnect();
            }
            Either3::Second(Either5::Second(())) => {
                log::info!("factory reset requested: disconnecting");
                conn.raw().disconnect();
                break End::FactoryReset;
            }
            Either3::Second(Either5::Third(Wake::Grace)) => {
                log::warn!("no disconnect event after the request; abandoning the link");
                break End::Link;
            }
            Either3::Second(Either5::Third(Wake::ServiceChanged)) => {
                sc_at = None;
                if let (Some(sc), Some(p)) = (sc, peer.as_mut()) {
                    indicate_service_changed(sc, bonds, conn, p, sc_attempts).await;
                }
            }
            Either3::Second(Either5::Third(Wake::Security)) => {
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
            Either3::Second(Either5::Fourth(())) => {
                if shared.take_conn_params_request()
                    && let Some(req) = pace.on_sync_finished(pace_now_ms())
                {
                    request_pace(stack, conn, &mut pace, req).await;
                }
            }
            Either3::Second(Either5::Fifth(())) => {
                let now = pace_now_ms();
                let req = pace.poll(now);
                // Never two requests at once: one of the pacing's own goes first.
                #[cfg(feature = "ble-ota")]
                let req = match req {
                    None => {
                        // The central may have changed the timeout meanwhile.
                        if supervision_ms(conn) >= SHORT_SUPERVISION_MS {
                            timeout_ask.update(now, false, 0);
                        }
                        timeout_ask
                            .take(now)
                            .then(|| pace.on_short_timeout(now))
                            .flatten()
                    }
                    req => req,
                };
                if let Some(req) = req {
                    request_pace(stack, conn, &mut pace, req).await;
                }
            }
            #[cfg(not(feature = "ble-ota"))]
            Either3::Third(frame) => send_frame(server, conn, &frame).await,
            #[cfg(feature = "ble-ota")]
            Either3::Third(Either::First(frame)) => send_frame(server, conn, &frame).await,
            #[cfg(feature = "ble-ota")]
            Either3::Third(Either::Second(())) => {
                ota_notify(server, conn, &ota_link(ctx, peer.as_ref(), conn)).await;
            }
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
        #[cfg(feature = "ble-ota")]
        timeout_ask.update(
            pace_now_ms(),
            level == Ok(SecurityLevel::EncryptedAuthenticated)
                && !pairing
                && sc_at.is_none()
                && grace.is_none(),
            supervision_ms(conn),
        );
        refresh_link(server, shared, conn);
    };
    shared.publish_link(false);
    // A subscription change on this link is written once, now (a factory reset erases it all).
    if let (End::Link, Some(p)) = (&end, peer.as_mut()) {
        persist_peer(bonds, p, sc_attempts, "Service Changed subscription");
    }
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

/// The millisecond clock [`ConnPace`] runs on: `embassy_time` truncated to 32 bits (it only
/// ever takes differences).
fn pace_now_ms() -> u32 {
    Instant::now().as_millis() as u32
}

/// The link's current supervision timeout, as the controller last reported it.
#[cfg(feature = "ble-ota")]
fn supervision_ms(conn: &GattConnection<'_, '_, DefaultPacketPool>) -> u64 {
    conn.raw().params().supervision_timeout.as_millis()
}

/// Makes one pacing request and reports its outcome to `pace`.
async fn request_pace<C: ConnUpdateController>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    pace: &mut ConnPace,
    req: PaceRequest,
) {
    match request_conn_params(stack, conn, req).await {
        ParamsOutcome::Sent => pace.on_result(req, true),
        ParamsOutcome::Busy => pace.on_busy(req),
        ParamsOutcome::Failed => pace.on_result(req, false),
    }
}

/// How a connection-parameter request went, as far as the host can tell.
///
/// TrouBLE reports the status of the LE Connection Update command (or, on the L2CAP path, only
/// that the request was sent), not the phone's answer: a phone that rejects or ignores the
/// parameters is not seen here. So the refusal cap counts the failures the host does see, less
/// the passing ones: a link-layer procedure collision or a busy controller is retried instead.
enum ParamsOutcome {
    /// The request went out.
    Sent,
    /// Another procedure was in progress, or the controller was busy: try again later.
    Busy,
    /// Any other failure: counts as a refusal.
    Failed,
}

/// Whether a request failure is a passing one (see [`ParamsOutcome::Busy`]).
fn is_transient<E>(e: &BleHostError<E>) -> bool {
    use bt_hci::param::Error as Hci;
    match e {
        BleHostError::BleHost(trouble_host::Error::Busy) => true,
        BleHostError::BleHost(trouble_host::Error::Hci(h)) => matches!(
            *h,
            Hci::LMP_LL_COLLISION | Hci::DIFFERENT_TRANSACTION_COLLISION | Hci::CONTROLLER_BUSY
        ),
        _ => false,
    }
}

/// Asks the phone for the burst or the relaxed connection parameters. The phone may refuse or
/// pick other values; a failure only costs power, so it is logged.
async fn request_conn_params<C: ConnUpdateController>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    req: PaceRequest,
) -> ParamsOutcome {
    let unit = Duration::from_micros(1_250);
    let (min, max, latency) = match req {
        PaceRequest::Fast => (
            FAST_INTERVAL_MIN_UNITS,
            FAST_INTERVAL_MAX_UNITS,
            FAST_LATENCY,
        ),
        PaceRequest::Relaxed => (
            CONN_INTERVAL_MIN_UNITS,
            CONN_INTERVAL_MAX_UNITS,
            CONN_LATENCY,
        ),
    };
    let params = RequestedConnParams {
        min_connection_interval: unit * u32::from(min),
        max_connection_interval: unit * u32::from(max),
        max_latency: latency,
        min_event_length: Duration::from_secs(0),
        max_event_length: Duration::from_secs(0),
        supervision_timeout: Duration::from_millis(u64::from(CONN_SUPERVISION_MS)),
    };
    match conn.raw().update_connection_params(stack, &params).await {
        Ok(()) => {
            match req {
                PaceRequest::Fast => log::info!("conn params requested: fast, 15-30 ms, latency 0"),
                PaceRequest::Relaxed => {
                    log::info!("conn params requested: relaxed, 15-45 ms, latency 4");
                }
            }
            ParamsOutcome::Sent
        }
        Err(e) if is_transient(&e) => {
            log::info!("conn param update busy, retrying: {e:?}");
            ParamsOutcome::Busy
        }
        Err(e) => {
            log::warn!("conn param update failed: {e:?}");
            ParamsOutcome::Failed
        }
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

/// A stored bond reconnected and its link is encrypted: looks up its GATT state and sets the
/// Service Changed CCCD on this link to the stored subscription (the stack keeps CCCDs in RAM
/// only; a value written before encryption is not trusted). Returns the peer (`None` when the
/// store holds no bond for it) and whether a Service Changed is due.
#[inline(never)]
fn bonded_reconnect(
    sc: &ServiceChanged,
    bonds: &mut BondStore<impl BlockDevice>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    bond: &BondInformation,
) -> (Option<PeerLink>, bool) {
    let id = identity_of(bond);
    let stored = bonds.peer_gatt(id);
    let Some(plan) = reconnect_plan(stored, sc.tag, sc.subscribed(conn)) else {
        log::warn!("bonded reconnect: no stored bond for this peer");
        return (None, false);
    };
    let Some(stored) = stored else {
        return (None, false);
    };
    if let Some(value) = plan.cccd
        && let Err(e) = conn.set(&Cccd(sc.cccd), &value)
    {
        log::warn!("Service Changed subscription not restored: {e:?}");
    }
    log::info!(
        "bonded peer: Service Changed {}, table {}",
        if stored.service_changed {
            "subscribed"
        } else {
            "not subscribed"
        },
        if stored.table_tag == sc.tag {
            "current"
        } else {
            "stale"
        }
    );
    (Some(PeerLink::new(id, stored)), plan.schedule)
}

/// Takes the peer's Service Changed subscription from the CCCD it just wrote, in RAM (written to
/// the store when the link ends). Returns true when it is now subscribed and Service Changed is
/// due.
fn sc_subscription_changed(
    sc: &ServiceChanged,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    p: &mut PeerLink,
) -> bool {
    let subscribed = sc.subscribed(conn);
    p.live.service_changed = subscribed;
    service_changed_due(p.live, sc.tag, subscribed)
}

/// Writes the peer's live GATT state to the store if it changed and the peer's save budget for
/// this boot allows; `what` names it in the log.
#[inline(never)]
fn persist_peer(
    bonds: &mut BondStore<impl BlockDevice>,
    p: &mut PeerLink,
    budget: &mut ScAttempts,
    what: &str,
) {
    if !p.dirty() {
        return;
    }
    if !budget.may_save(p.id) {
        log::warn!("{what} kept in RAM only: save limit for this peer reached this boot");
        return;
    }
    match p.persist(bonds) {
        Ok(GattSave::Saved | GattSave::Unchanged) => {}
        Ok(GattSave::NoBond) => log::warn!("{what} not stored: no stored bond for this peer"),
        Err(e) => log::warn!("{what} not stored: {e}"),
    }
}

/// Sends Service Changed for the whole table if it is still due, waiting at most
/// [`SC_CONFIRM_TIMEOUT_MS`] for the confirmation (the connection is not served meanwhile). On
/// the confirmation, or after [`SC_MAX_ATTEMPTS`](super::SC_MAX_ATTEMPTS) unconfirmed tries to
/// this peer in this boot, stores that the peer has seen this table.
async fn indicate_service_changed(
    sc: &ServiceChanged,
    bonds: &mut BondStore<impl BlockDevice>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    p: &mut PeerLink,
    attempts: &mut ScAttempts,
) {
    if !service_changed_due(p.live, sc.tag, sc.subscribed(conn)) {
        if p.live.table_tag != sc.tag {
            log::info!("table changed, but the peer is not subscribed to Service Changed");
        }
        return;
    }
    let sent = with_timeout(
        Duration::from_millis(SC_CONFIRM_TIMEOUT_MS),
        sc.chr.indicate_raw_unencrypted(conn, &SC_RANGE_ALL),
    )
    .await;
    match sc_outcome(&sent) {
        ScOutcome::Confirmed => {
            attempts.confirmed(p.id);
            log::info!("Service Changed confirmed: peer has the current table");
        }
        ScOutcome::Lost => {
            log::warn!("Service Changed not sent or not confirmed ({sent:?}); due again");
            return;
        }
        ScOutcome::TimedOut => {
            // An ATT transaction that timed out ends the link (Core Vol 3 Part F 3.3.3): no
            // second indication may go out while this one is outstanding.
            conn.raw().disconnect();
            if !attempts.timed_out(p.id) {
                log::warn!("Service Changed not confirmed in time; disconnecting, due again");
                return;
            }
            log::warn!("Service Changed never confirmed; giving up on this peer for this table");
        }
    }
    p.live.table_tag = sc.tag;
    persist_peer(bonds, p, attempts, "Service Changed state");
}

/// How a Service Changed indication ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScOutcome {
    /// The peer confirmed it.
    Confirmed,
    /// No confirmation in time (ours or the stack's ATT timeout): counts toward giving up.
    TimedOut,
    /// Not sent or the link went away: due again, not counted.
    Lost,
}

fn sc_outcome<E>(sent: &Result<Result<(), Error>, E>) -> ScOutcome {
    match sent {
        Ok(Ok(())) => ScOutcome::Confirmed,
        Err(_) | Ok(Err(Error::Timeout)) => ScOutcome::TimedOut,
        Ok(Err(_)) => ScOutcome::Lost,
    }
}

/// What [`on_pairing_complete`] reports: with `ble-ota`, whether the new bond was saved and is
/// not a stub (the update service's trust needs it); nothing otherwise.
#[cfg(feature = "ble-ota")]
type PairSaved = bool;
#[cfg(not(feature = "ble-ota"))]
type PairSaved = ();
#[cfg(feature = "ble-ota")]
const NOT_SAVED: PairSaved = false;
#[cfg(not(feature = "ble-ota"))]
const NOT_SAVED: PairSaved = ();

/// [`PairSaved`] for a saved bond.
#[cfg(feature = "ble-ota")]
const fn bond_saved(stub: bool) -> PairSaved {
    !stub
}
#[cfg(not(feature = "ble-ota"))]
const fn bond_saved(_stub: bool) -> PairSaved {}

#[inline(never)]
fn on_pairing_complete<C: Controller>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    bonds: &mut BondStore<impl BlockDevice>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    level: SecurityLevel,
    bond: Option<BondInformation>,
    gatt: PeerGatt,
) -> PairSaved {
    let mut table = StackTable(stack);
    if level != SecurityLevel::EncryptedAuthenticated {
        log::error!(
            "pairing rejected: level {level:?} is not authenticated; dropping keys and disconnecting"
        );
        // The stack may already have replaced the peer's bond with this pairing's keys (or added
        // them): do not trust its table, put back what the flash store holds.
        if reload_table(&mut table, bonds).is_err() {
            log::error!("bond table: restoring the stored bonds after the refused pairing failed");
        }
        conn.raw().disconnect();
        return NOT_SAVED;
    }
    log::info!("pairing ok: LE Secure Connections, authenticated");
    let Some(bond) = bond else {
        log::warn!("pairing finished without bonding (phone did not request it): nothing stored");
        return NOT_SAVED;
    };
    let new_peer = BondRecord {
        gatt,
        ..to_record(&bond)
    };
    let stub = super::bond_list::is_stub(&new_peer);
    if stub {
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
        } => {
            log::info!(
                "bonds saved: {stored} stored, {evicted} evicted, {} stub(s) and {} duplicate(s) dropped",
                dropped.stubs,
                dropped.duplicates
            );
            bond_saved(stub)
        }
        Commit::RebuildFailed => {
            log::error!("bond table rebuild failed: bonds not persisted");
            NOT_SAVED
        }
        Commit::SaveFailed(e) => {
            log::error!("bond save failed: {e}");
            NOT_SAVED
        }
    }
}

/// Answers one GATT request. Returns whether it was an accepted buttonless DFU command (the
/// caller then requests the reboot after [`DFU_JUMP_DELAY_MS`]), and whether it was an answered
/// write to the Service Changed CCCD `sc_cccd`.
async fn handle_gatt(
    server: &NusServer<'_>,
    shared: &BleShared,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    event: GattEvent<'_, '_, DefaultPacketPool>,
    sc_cccd: Option<u16>,
) -> (bool, bool, bool) {
    let rx_handle = server.nus.rx.handle;
    let tx_cccd = server.nus.tx.cccd_handle;
    let mut enter_dfu = false;
    let mut rx_written = false;
    let sc_written = matches!(&event, GattEvent::Write(e) if Some(e.handle()) == sc_cccd);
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
                WriteVerdict::Accepted => {
                    rx_written = true;
                    e.accept()
                }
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
        // Encryption is checked by the attribute permission. The name is not applied.
        GattEvent::Write(e) if e.handle() == DEVICE_NAME_VALUE_HANDLE => {
            match e.with_data(|offset, data| gap_name_write_verdict(offset, data.len())) {
                NameWrite::Ignore => {
                    log::info!("GAP Device Name write answered, not applied");
                    e.accept_unprocessed()
                }
                NameWrite::InvalidOffset => e.reject(AttErrorCode::INVALID_OFFSET),
                NameWrite::InvalidLength => e.reject(AttErrorCode::INVALID_ATTRIBUTE_VALUE_LENGTH),
            }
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
            rx_written = false;
        }
    }
    (enter_dfu, sc_written, rx_written)
}

/// The update port's view of this link.
#[cfg(feature = "ble-ota")]
fn ota_link<C: Controller>(
    ctx: &Ctx<'_, '_, '_, C>,
    peer: Option<&PeerLink>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
) -> OtaLink {
    OtaLink {
        conn_id: ctx.conn_id,
        peer: peer.map(|p| p.id),
        authenticated: conn.raw().security_level() == Ok(SecurityLevel::EncryptedAuthenticated),
        att_mtu: conn.raw().att_mtu(),
    }
}

/// How [`ota_gatt`] took a request.
#[cfg(feature = "ble-ota")]
enum OtaRoute<'s, 'v> {
    /// Not the update service's value: the caller answers it.
    NotOurs(GattEvent<'s, 'v, DefaultPacketPool>),
    /// Answered; `data` when it was an image write.
    Done {
        /// An image (DATA) write.
        data: bool,
    },
}

/// The connection that took the INFO and STATUS values now stored (0: none). A Read Blob
/// continues only its own connection's value; any other read takes a new one.
#[cfg(feature = "ble-ota")]
static OTA_SNAP: [core::sync::atomic::AtomicU32; 2] = [
    core::sync::atomic::AtomicU32::new(0),
    core::sync::atomic::AtomicU32::new(0),
];
#[cfg(feature = "ble-ota")]
const SNAP_INFO: usize = 0;
#[cfg(feature = "ble-ota")]
const SNAP_STATUS: usize = 1;

/// Whether a read of value `which` takes a new snapshot for `conn_id`: a plain Read, or a Read
/// Blob of a value another connection took.
#[cfg(feature = "ble-ota")]
fn new_snapshot(which: usize, conn_id: u32, plain: bool) -> bool {
    use core::sync::atomic::Ordering;
    let owner = OTA_SNAP[which].load(Ordering::Relaxed);
    if plain || owner != conn_id || owner == 0 {
        OTA_SNAP[which].store(conn_id, Ordering::Relaxed);
        return true;
    }
    false
}

/// The link went: the stored INFO and STATUS values are wiped, and no later read continues
/// them.
#[cfg(feature = "ble-ota")]
fn ota_snapshots_clear(server: &NusServer<'_>) {
    for s in &OTA_SNAP {
        s.store(0, core::sync::atomic::Ordering::Relaxed);
    }
    if let Err(e) = server.set(&server.ota.info, &[0; INFO_LEN]) {
        log::warn!("update INFO not cleared: {e:?}");
    }
    if let Err(e) = server.set(&server.ota.status, &[0; STATUS_LEN]) {
        log::warn!("update STATUS not cleared: {e:?}");
    }
}

/// Whether a read is a plain Read (offset 0), not a Read Blob continuing one.
#[cfg(feature = "ble-ota")]
fn first_read(e: &ReadEvent<'_, '_, DefaultPacketPool>) -> bool {
    matches!(
        e.payload().incoming(),
        trouble_host::att::AttClient::Request(trouble_host::att::AttReq::Read { .. })
    )
}

/// Answers a request to the update service's values through the port. INFO and STATUS are set
/// from the port on a plain read; a Read Blob continues from that value, so a long read is one
/// snapshot, but only on the connection that took it (another gets a new one). CTRL and DATA are never stored. The stack has checked the attribute permissions
/// (authenticated); the port checks the rest.
#[cfg(feature = "ble-ota")]
async fn ota_gatt<'s, 'v>(
    server: &NusServer<'_>,
    link: &OtaLink,
    event: GattEvent<'s, 'v, DefaultPacketPool>,
) -> OtaRoute<'s, 'v> {
    let ota = &server.ota;
    let port = ota_port();
    let mut data = false;
    let reply = match event {
        GattEvent::Read(e) if e.handle() == ota.info.handle => {
            if new_snapshot(SNAP_INFO, link.conn_id, first_read(&e)) {
                let mut b = [0u8; INFO_LEN];
                if let Some(p) = port {
                    p.info(link, &mut b);
                }
                if let Err(err) = server.set(&ota.info, &b) {
                    log::warn!("update INFO not set: {err:?}");
                }
            }
            e.accept()
        }
        GattEvent::Read(e) if e.handle() == ota.status.handle => {
            if new_snapshot(SNAP_STATUS, link.conn_id, first_read(&e)) {
                let mut b = [0u8; STATUS_LEN];
                if let Some(p) = port {
                    p.state(link, &mut b);
                }
                if let Err(err) = server.set(&ota.status, &b) {
                    log::warn!("update STATUS not set: {err:?}");
                }
            }
            e.accept()
        }
        GattEvent::Write(e) if e.handle() == ota.ctrl.handle => {
            let verdict = e.with_data(|offset, d| match port {
                _ if offset != 0 => Err(super::ota_proto::CtrlError::BadLength),
                Some(p) => p.ctrl(link, d),
                None => Err(super::ota_proto::CtrlError::NotNow),
            });
            match verdict {
                Ok(()) => e.accept_unprocessed(),
                Err(c) => e.reject(AttErrorCode::new(c.att_code())),
            }
        }
        GattEvent::Write(e) if e.handle() == ota.data.handle => {
            e.with_data(|offset, d| {
                if offset == 0
                    && let Some(p) = port
                {
                    p.data(link, d);
                }
            });
            data = true;
            e.accept_unprocessed()
        }
        other => return OtaRoute::NotOurs(other),
    };
    match reply {
        Ok(r) => r.send().await,
        Err(e) => log::warn!("update service response failed: {e:?}"),
    }
    OtaRoute::Done { data }
}

/// STATUS notifications sent per wake-up; more wait for the next.
#[cfg(feature = "ble-ota")]
const OTA_NOTIFY_BURST: usize = 4;

/// Sends the due STATUS notifications on an authenticated link (the stack sends only to a
/// subscribed one). A link that may not have them drops them.
#[cfg(feature = "ble-ota")]
async fn ota_notify(
    server: &NusServer<'_>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    link: &OtaLink,
) {
    let Some(port) = ota_port() else {
        return;
    };
    let mut b = [0u8; STATUS_LEN];
    for _ in 0..OTA_NOTIFY_BURST {
        if !port.next_notify(link, &mut b) {
            return;
        }
        if !link.authenticated {
            continue;
        }
        if let Err(e) = server.ota.status.notify_raw(conn, &b, false).await {
            log::warn!("update STATUS notify failed: {e:?}");
        }
    }
    OTA_NOTIFY.signal(());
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
/// strands them until they rediscover: these tests pin every handle, property and permission to
/// ZephCore's table (read from its nRF52840 companion image's static service list).
#[cfg(test)]
mod tests {
    use std::format;
    use std::string::String;
    use std::vec::Vec;

    use trouble_host::attribute::PermissionLevel::{
        Allowed, AuthenticationRequired, EncryptionRequired, NotAllowed,
    };

    use super::*;

    const INFO: DeviceInformation<'static> = DeviceInformation::new("XIAO nRF52840");

    /// The longest advertised name ([`super::super::DEVICE_NAME_MAX`] bytes).
    const NAME: &str = "MeshCore-0123456789abcdefghi";

    fn server() -> NusServer<'static> {
        new_server(NAME, &INFO).expect("the longest advertised name fits the GAP name")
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

    fn read(s: &NusServer<'_>, h: u16) -> Vec<u8> {
        let mut buf = [0u8; 64];
        let n = s.table().read(h, 0, &mut buf).expect("readable attribute");
        buf[..n].to_vec()
    }

    /// Every attribute: handle, type UUID and, for a service declaration its UUID, for a
    /// characteristic declaration its properties, value handle and UUID.
    fn dump(s: &NusServer<'_>) -> Vec<(u16, String)> {
        let table = s.table();
        (1..=u16::try_from(table.len()).expect("small table"))
            .map(|h| {
                let ty = uuid_text(table.uuid(h).expect("handle in range").as_raw());
                let text = match ty.as_str() {
                    "2800" => format!("2800 {}", uuid_text(&read(s, h))),
                    "2803" => {
                        let v = read(s, h);
                        let value = u16::from_le_bytes([v[1], v[2]]);
                        format!("2803 {:02x} {value} {}", v[0], uuid_text(&v[3..]))
                    }
                    _ => ty,
                };
                (h, text)
            })
            .collect()
    }

    /// ZephCore's handles 1 to 26, in every companion image (ESP32-S3 included).
    const BASE: [(u16, &str); 26] = [
        (1, "2800 1801"),
        (2, "2803 20 3 2a05"),
        (3, "2a05"),
        (4, "2902"),
        (5, "2800 1800"),
        (6, "2803 0a 7 2a00"),
        (7, "2a00"),
        (8, "2803 02 9 2a01"),
        (9, "2a01"),
        (10, "2803 02 11 2a04"),
        (11, "2a04"),
        (12, "2800 180a"),
        (13, "2803 02 14 2a24"),
        (14, "2a24"),
        (15, "2803 02 16 2a29"),
        (16, "2a29"),
        (17, "2803 02 18 2a26"),
        (18, "2a26"),
        (19, "2803 02 20 2a28"),
        (20, "2a28"),
        (21, "2800 6e400001-b5a3-f393-e0a9-e50e24dcca9e"),
        (22, "2803 10 23 6e400003-b5a3-f393-e0a9-e50e24dcca9e"),
        (23, "6e400003-b5a3-f393-e0a9-e50e24dcca9e"),
        (24, "2902"),
        (25, "2803 0c 26 6e400002-b5a3-f393-e0a9-e50e24dcca9e"),
        (26, "6e400002-b5a3-f393-e0a9-e50e24dcca9e"),
    ];

    /// The buttonless DFU service after NUS, handles 27 to 34 (ZephCore's nRF52 images).
    #[cfg(feature = "ble-dfu")]
    const DFU: [(u16, &str); 8] = [
        (27, "2800 00001530-1212-efde-1523-785feabcd123"),
        (28, "2803 18 29 00001531-1212-efde-1523-785feabcd123"),
        (29, "00001531-1212-efde-1523-785feabcd123"),
        (30, "2902"),
        (31, "2803 04 32 00001532-1212-efde-1523-785feabcd123"),
        (32, "00001532-1212-efde-1523-785feabcd123"),
        (33, "2803 02 34 00001534-1212-efde-1523-785feabcd123"),
        (34, "00001534-1212-efde-1523-785feabcd123"),
    ];

    /// The update service after NUS (and DFU): its first handle is `at`.
    #[cfg(feature = "ble-ota")]
    fn ota_rows(at: u16) -> Vec<(u16, String)> {
        const ID: &str = "6d2b-4c51-8f0e-3a9b7c5d2e10";
        [
            format!("2800 e1f40001-{ID}"),
            format!("2803 02 {} e1f40002-{ID}", at + 2),
            format!("e1f40002-{ID}"),
            format!("2803 08 {} e1f40003-{ID}", at + 4),
            format!("e1f40003-{ID}"),
            format!("2803 04 {} e1f40004-{ID}", at + 6),
            format!("e1f40004-{ID}"),
            format!("2803 12 {} e1f40005-{ID}", at + 8),
            format!("e1f40005-{ID}"),
            "2902".into(),
        ]
        .into_iter()
        .zip(at..)
        .map(|(t, h)| (h, t))
        .collect()
    }

    /// Where the update service starts: right after NUS, or after DFU when that is built in.
    #[cfg(feature = "ble-ota")]
    const OTA_AT: u16 = if cfg!(feature = "ble-dfu") { 35 } else { 27 };

    fn owned(rows: &[(u16, &str)]) -> Vec<(u16, String)> {
        rows.iter().map(|&(h, t)| (h, t.into())).collect()
    }

    fn perm(s: &NusServer<'_>, h: u16) -> (PermissionLevel, PermissionLevel) {
        let p = s.table().permissions(h).expect("handle in range");
        (p.read, p.write)
    }

    /// One server per test binary: the NUS and DFU values live in `StaticCell`s the
    /// `gatt_server` macro generates, which a second server would find full.
    #[test]
    fn attribute_table() {
        let s = server();
        matches_zephcore(&s);
        permissions_match_zephcore(&s);
        values_match_zephcore(&s);
        service_changed_is_found(&s);
        #[cfg(feature = "ble-dfu")]
        dfu_revision_reads_0x0001(&s);
        #[cfg(feature = "ble-ota")]
        update_service_is_last_and_authenticated(&s);
    }

    /// Handles 1 to 26 never move: the update service comes after everything a phone has
    /// cached, at 27 to 36 on the T-Deck (35 to 44 with DFU), and every one of its values, the
    /// STATUS CCCD included, needs an authenticated link.
    #[cfg(feature = "ble-ota")]
    fn update_service_is_last_and_authenticated(s: &NusServer<'_>) {
        let all = dump(s);
        assert_eq!(all[..26], owned(&BASE)[..]);
        let at = usize::from(OTA_AT) - 1;
        assert_eq!(all[at..], ota_rows(OTA_AT)[..]);
        assert_eq!(all.len(), at + 10);
        let o = &s.ota;
        assert_eq!(
            (o.info.handle, o.ctrl.handle, o.data.handle, o.status.handle),
            (OTA_AT + 2, OTA_AT + 4, OTA_AT + 6, OTA_AT + 8)
        );
        assert_eq!(o.status.cccd_handle, Some(OTA_AT + 9));
        let auth = AuthenticationRequired;
        assert_eq!(perm(s, OTA_AT + 2), (auth, NotAllowed), "INFO");
        assert_eq!(perm(s, OTA_AT + 4), (NotAllowed, auth), "CTRL");
        assert_eq!(perm(s, OTA_AT + 6), (NotAllowed, auth), "DATA");
        assert_eq!(perm(s, OTA_AT + 8), (auth, NotAllowed), "STATUS");
        assert_eq!(perm(s, OTA_AT + 9), (auth, auth), "STATUS CCCD");
        for h in [OTA_AT, OTA_AT + 1, OTA_AT + 3, OTA_AT + 5, OTA_AT + 7] {
            assert_eq!(perm(s, h), (Allowed, NotAllowed), "declaration {h}");
        }
        // Nothing to read before the port sets it.
        assert_eq!(read_long(s, o.info.handle), [0; INFO_LEN]);
        assert_eq!(read(s, o.status.handle), [0; STATUS_LEN]);
    }

    #[cfg(feature = "ble-ota")]
    fn read_long(s: &NusServer<'_>, h: u16) -> Vec<u8> {
        let mut buf = [0u8; 128];
        let n = s.table().read(h, 0, &mut buf).expect("readable attribute");
        buf[..n].to_vec()
    }

    /// A Read Blob continues only the value its own connection took; another connection's
    /// blob gets a new snapshot, and nothing continues across a cleared link.
    #[cfg(feature = "ble-ota")]
    #[test]
    fn a_read_blob_never_continues_another_links_snapshot() {
        use core::sync::atomic::Ordering;
        // The only test of this static: no other test runs it at the same time.
        assert!(new_snapshot(SNAP_STATUS, 7, true), "a plain read takes one");
        assert!(
            !new_snapshot(SNAP_STATUS, 7, false),
            "its blob continues it"
        );
        assert!(
            new_snapshot(SNAP_STATUS, 8, false),
            "another link's blob takes its own"
        );
        assert!(!new_snapshot(SNAP_STATUS, 8, false));
        assert!(new_snapshot(SNAP_STATUS, 7, false), "and back");
        // INFO is kept apart.
        assert!(new_snapshot(SNAP_INFO, 7, false), "nothing taken yet");
        assert!(!new_snapshot(SNAP_INFO, 7, false));
        // After the link went (what `ota_snapshots_clear` does to the owners).
        for s in &OTA_SNAP {
            s.store(0, Ordering::Relaxed);
        }
        assert!(new_snapshot(SNAP_INFO, 7, false));
        assert!(new_snapshot(SNAP_STATUS, 7, false));
    }

    /// While connected the device advertises, but never connectably: no second central.
    #[cfg(feature = "ble-ota")]
    #[test]
    fn the_connected_advertisement_is_not_connectable() {
        let (adv, adv_len, scan, scan_len) = adv_payloads(NAME.as_bytes()).expect("fits");
        let a = connected_advertisement(&adv[..adv_len], &scan[..scan_len]);
        assert!(matches!(
            a,
            Advertisement::NonconnectableScannableUndirected { adv_data, scan_data }
                if adv_data == &adv[..adv_len] && scan_data == &scan[..scan_len]
        ));
        assert_eq!(CONNECTED_ADV_INTERVAL, Duration::from_secs(1));
    }

    fn matches_zephcore(s: &NusServer<'_>) {
        #[cfg(feature = "ble-dfu")]
        let expected = [owned(&BASE), owned(&DFU)].concat();
        #[cfg(not(feature = "ble-dfu"))]
        let expected = owned(&BASE);
        #[cfg(feature = "ble-ota")]
        let expected = [expected, ota_rows(OTA_AT)].concat();
        assert_eq!(dump(s), expected);
        assert_eq!(s.table().len(), gatt::ATTRIBUTE_TABLE_SIZE);
        assert_eq!(s.nus.tx.handle, 23);
        assert_eq!(s.nus.tx.cccd_handle, Some(24));
        assert_eq!(s.nus.rx.handle, 26);
        #[cfg(feature = "ble-dfu")]
        {
            assert_eq!(s.dfu.control.handle, 29);
            assert_eq!(s.dfu.packet.handle, 32);
            assert_eq!(s.dfu.revision.handle, 34);
        }
    }

    /// Zephyr permission bits in ZephCore's image, as TrouBLE levels: none = not allowed, READ /
    /// WRITE = allowed, *_ENCRYPT = encryption, *_AUTHEN = authentication.
    fn permissions_match_zephcore(s: &NusServer<'_>) {
        // Service Changed: value 0x0000, CCCD 0x0003.
        assert_eq!(perm(s, 3), (NotAllowed, NotAllowed));
        assert_eq!(perm(s, 4), (Allowed, Allowed));
        // Device Name 0x0009 (READ | WRITE_ENCRYPT); Appearance, PPCP 0x0001.
        assert_eq!(
            perm(s, DEVICE_NAME_VALUE_HANDLE),
            (Allowed, EncryptionRequired)
        );
        assert_eq!(perm(s, 9), (Allowed, NotAllowed));
        assert_eq!(perm(s, 11), (Allowed, NotAllowed));
        // DIS strings 0x0001.
        for h in [14, 16, 18, 20] {
            assert_eq!(perm(s, h), (Allowed, NotAllowed), "handle {h}");
        }
        // NUS: TX value 0x0000 (notify only), its CCCD 0x0030 (READ_AUTHEN | WRITE_AUTHEN), RX
        // 0x0020 (WRITE_AUTHEN).
        assert_eq!(perm(s, 23), (NotAllowed, NotAllowed));
        assert_eq!(
            perm(s, 24),
            (AuthenticationRequired, AuthenticationRequired)
        );
        assert_eq!(perm(s, 26), (NotAllowed, AuthenticationRequired));
        // Every declaration is readable by anyone and never writable.
        for h in [1, 2, 5, 6, 8, 10, 12, 13, 15, 17, 19, 21, 22, 25] {
            assert_eq!(perm(s, h), (Allowed, NotAllowed), "handle {h}");
        }
        #[cfg(feature = "ble-dfu")]
        {
            // Control Point 0x0020, CCCD 0x0030, Packet 0x0020, Revision 0x0010 (READ_AUTHEN).
            assert_eq!(perm(s, 29), (NotAllowed, AuthenticationRequired));
            assert_eq!(perm(s, 30), perm(s, 24));
            assert_eq!(perm(s, 32), (NotAllowed, AuthenticationRequired));
            assert_eq!(perm(s, 34), (AuthenticationRequired, NotAllowed));
        }
    }

    fn values_match_zephcore(s: &NusServer<'_>) {
        assert_eq!(NAME.len(), super::super::DEVICE_NAME_MAX);
        assert_eq!(read(s, 7), NAME.as_bytes());
        // Appearance 0 (Zephyr `CONFIG_BT_DEVICE_APPEARANCE=0`).
        assert_eq!(read(s, 9), [0, 0]);
        // PPCP as Zephyr's defaults in ZephCore: 24, 40, 0, 42.
        #[cfg(not(feature = "ble-ota"))]
        assert_eq!(read(s, 11), [24, 0, 40, 0, 0, 0, 42, 0]);
        // With the update service: a supervision timeout of 5 s (500 = 0x01F4).
        #[cfg(feature = "ble-ota")]
        assert_eq!(read(s, 11), [24, 0, 40, 0, 0, 0, 0xF4, 0x01]);
        assert_eq!(read(s, 14), b"XIAO nRF52840");
        assert_eq!(read(s, 16), b"EmberMesh");
        assert_eq!(read(s, 18), embermesh::version::FIRMWARE_VERSION.as_bytes());
        assert_eq!(read(s, 20), b"Embassy");
    }

    fn service_changed_is_found(s: &NusServer<'_>) {
        let sc = ServiceChanged::find(s).expect("Service Changed in the table");
        assert_eq!(sc.chr.handle, SC_VALUE_HANDLE);
        assert_eq!(sc.cccd, 4);
        assert_eq!(sc.tag, table_tag(s.table().hash()));
        assert_ne!(sc.tag, 0);
    }

    #[cfg(feature = "ble-dfu")]
    fn dfu_revision_reads_0x0001(s: &NusServer<'_>) {
        assert_eq!(read(s, s.dfu.revision.handle), super::super::DFU_REVISION);
    }

    type Base = AttributeTable<'static, embassy_sync::blocking_mutex::raw::NoopRawMutex, 24>;

    fn base(name: &'static str, info: &DeviceInformation<'static>) -> Base {
        let mut t = Base::new();
        add_base_services(&mut t, name, info).expect("base services fit");
        t
    }

    /// The tag covers the structure only (names and strings do not change it), and a change of
    /// structure changes it.
    #[test]
    fn table_tag_follows_the_structure_not_the_values() {
        let a = base("MeshCore-a", &INFO);
        let b = base(
            "MeshCore-other",
            &DeviceInformation::new("Heltec Mesh Node T1"),
        );
        assert_eq!(table_tag(a.hash()), table_tag(b.hash()));
        let mut c = base("MeshCore-a", &INFO);
        c.add_service(Service::new(service::BATTERY));
        assert_ne!(table_tag(a.hash()), table_tag(c.hash()));
    }

    /// The preferred connection parameters are a value, not structure: another supervision
    /// timeout gives the same tag, so no phone gets a Service Changed for it.
    #[test]
    fn table_tag_ignores_the_preferred_connection_parameters() {
        let tag = |timeout| {
            let mut t = Base::new();
            GapConfig::Peripheral(PeripheralConfig {
                name: "MeshCore-a",
                appearance: &appearance::UNKNOWN,
                service_changed: true,
                device_name_write: Some(PermissionLevel::EncryptionRequired),
                preferred_connection_parameters: Some(PreferredConnectionParameters {
                    min_interval: PPCP_MIN_INTERVAL_UNITS,
                    max_interval: PPCP_MAX_INTERVAL_UNITS,
                    latency: PPCP_LATENCY,
                    timeout,
                }),
            })
            .build(&mut t)
            .expect("GATT and GAP fit");
            table_tag(t.hash())
        };
        assert_eq!(tag(42), tag(500));
    }

    #[test]
    fn only_timeouts_count_toward_giving_up() {
        let elapsed: Result<Result<(), Error>, embassy_time::TimeoutError> =
            Err(embassy_time::TimeoutError);
        assert_eq!(sc_outcome(&elapsed), ScOutcome::TimedOut);
        let att: Result<Result<(), Error>, ()> = Ok(Err(Error::Timeout));
        assert_eq!(sc_outcome(&att), ScOutcome::TimedOut);
        let gone: Result<Result<(), Error>, ()> = Ok(Err(Error::Disconnected));
        assert_eq!(sc_outcome(&gone), ScOutcome::Lost);
        let ok: Result<Result<(), Error>, ()> = Ok(Ok(()));
        assert_eq!(sc_outcome(&ok), ScOutcome::Confirmed);
    }

    #[test]
    fn a_name_past_the_gap_limit_is_refused() {
        let mut t = Base::new();
        let long: &'static str = std::boxed::Box::leak("x".repeat(249).into_boxed_str());
        assert!(add_base_services(&mut t, long, &INFO).is_err());
    }
}
