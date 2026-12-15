//! The BLE side of a companion build: esp-radio's controller (`BleConnector`) behind bt-hci's
//! `ExternalController`, the TrouBLE host, the NUS GATT server and the two tasks
//! (`em_app::ble::ble_host_run` and `ble_run` with a `BondStore<BondRegion>`).
//!
//! The pairing, bond and link logic is `em_app::ble` (LE Secure Connections, DisplayOnly with
//! the passkey from the prefs, peripheral only), as on nRF; this module only owns what has to be
//! concrete and `'static`: the controller, the host resources, the stack, the server and the
//! tasks (embassy tasks cannot be generic).
//!
//! Pairing randomness: TrouBLE seeds its security manager's CSPRNG (the LESC key pair, the
//! pairing nonces and keys) from the controller's `LE_Rand` when the host runner starts. Here
//! that is the esp-radio controller blob, whose output the firmware cannot test. The stack is
//! therefore also given a 32-byte seed from the firmware's health-tested TRNG
//! (`RngCell::fill_tested`), which TrouBLE XORs into the `LE_Rand` seed. Both most likely come
//! from the same RNG register, so this is not a second entropy source: it guards against a
//! controller that hands out weak or fixed `LE_Rand` output, and puts the pairing seed under the
//! firmware's continuous test. The seed is drawn before the controller starts, so the
//! draw does not depend on the RF/PHY bring-up (which also touches the RNG's entropy source).

use bt_hci::controller::ExternalController;
use em_app::ble::{
    BleParams, BleShared, BondStore, DeviceInformation, DeviceName, NusServer, STACK_BOND_CAPACITY,
    new_server,
};
use em_app::ble::{ble_host_run, ble_run};
use embassy_executor::Spawner;
use esp_hal::peripherals::BT;
use esp_radio::ble::controller::BleConnector;
use log::error;
#[cfg(not(feature = "tdeck-ui"))]
use static_cell::ConstStaticCell;
use static_cell::StaticCell;
use trouble_host::prelude::{Address, DefaultPacketPool, HostResources, Runner, Stack};
use zeroize::Zeroizing;

use super::flash::BondRegion;

/// Max simultaneous connections (ZephCore `BT_MAX_CONN=1`).
const CONNECTIONS_MAX: usize = 1;
/// L2CAP channels: signalling, ATT and SMP.
const L2CAP_CHANNELS_MAX: usize = 3;
/// HCI command slots of the external controller (as the esp-radio examples).
const HCI_SLOTS: usize = 20;

type Resources =
    HostResources<DefaultPacketPool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX, 1, STACK_BOND_CAPACITY>;
type Controller = ExternalController<BleConnector<'static>, HCI_SLOTS>;
type BleStack = Stack<'static, Controller, DefaultPacketPool>;

/// A value that lives in a `static` but is only ever used by the thread-mode executor's tasks.
struct ThreadOnly<T>(T);

// SAFETY (all three): the BLE host resources, stack and server are created in `start` and then
// used only by the tasks spawned there, all on the one thread executor on the first core; the
// firmware never starts the second core, and nothing reaches them from an interrupt or another
// executor (the radio's interrupt executor never touches BLE). The `Send` bound is needed only
// because a `static` must be `Sync`, which `StaticCell` derives from `Send`; TrouBLE's types are
// `!Send` because of the `RefCell`s and raw packet pointers inside. Only these three wrapped
// types are asserted, not every `T`.
#[allow(unsafe_code)] // `Send` assertions for the BLE statics; see the SAFETY comment.
unsafe impl Send for ThreadOnly<Resources> {}
#[allow(unsafe_code)]
unsafe impl Send for ThreadOnly<BleStack> {}
#[allow(unsafe_code)]
unsafe impl Send for ThreadOnly<NusServer<'static>> {}

/// Why BLE did not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BleError {
    /// The controller could not be brought up.
    Init,
    /// The GATT server could not be built.
    Gatt,
    /// A task could not be spawned.
    Spawn,
}

/// The random static identity address: the base MAC byte-reversed, with the two top bits set.
pub fn identity_address() -> [u8; 6] {
    let mut addr = [0u8; 6];
    addr.copy_from_slice(esp_hal::efuse::base_mac_address().as_bytes());
    addr.reverse();
    addr[5] |= 0xC0;
    addr
}

#[embassy_executor::task]
async fn ble_host_task(mut runner: Runner<'static, Controller, DefaultPacketPool>) -> ! {
    ble_host_run(&mut runner).await
}

#[embassy_executor::task]
async fn ble_task(
    stack: &'static BleStack,
    server: &'static NusServer<'static>,
    shared: &'static BleShared,
    mut bonds: BondStore<BondRegion>,
    params: BleParams,
) -> ! {
    ble_run(stack, server, shared, &mut bonds, &params).await
}

/// Brings up the controller, builds the TrouBLE stack, the GATT server (`model`: the board name
/// for the Device Information Service) and the bond store, and spawns the host and connection
/// tasks. The stored bonds are loaded by `ble_run` itself.
///
/// Call it once, after the entropy source is installed and confirmed (it draws the pairing seed
/// from it) and after the scheduler runs (the controller blob starts its own task).
///
/// # Errors
///
/// [`BleError`] if the controller, the GATT server or a task cannot be created; the companion
/// then continues over USB only.
///
/// # Panics
///
/// If the entropy source is missing or fails its continuous test (a hardware fault, as for
/// every other key-grade draw), or if called twice (the statics are taken once).
pub fn start(
    spawner: Spawner,
    bt: BT<'static>,
    shared: &'static BleShared,
    params: BleParams,
    model: &'static str,
) -> Result<(), BleError> {
    #[cfg(not(feature = "tdeck-ui"))]
    static RESOURCES: ConstStaticCell<ThreadOnly<Resources>> =
        ConstStaticCell::new(ThreadOnly(Resources::new()));
    static STACK: StaticCell<ThreadOnly<BleStack>> = StaticCell::new();
    static SERVER: StaticCell<ThreadOnly<NusServer<'static>>> = StaticCell::new();
    static NAME: StaticCell<DeviceName> = StaticCell::new();

    // The pairing seed is drawn before the controller brings up the RF/PHY.
    let mut seed = Zeroizing::new([0u8; 32]);
    crate::RNG.fill_tested(&mut seed[..]);

    // The controller counts every activity (advertising, connections, scanning) against this
    // limit, so a connectable advert needs one slot beyond the connections.
    let config = esp_radio::ble::Config::default().with_max_connections(CONNECTIONS_MAX as u8 + 1);
    let connector = BleConnector::new(bt, config).map_err(|e| {
        error!("BLE controller init failed: {e:?}");
        BleError::Init
    })?;
    let controller: Controller = ExternalController::new(connector);

    // TrouBLE copies the seed once into its security manager and wipes it after use; `seed`
    // wipes itself on drop (also on the error returns above).
    // The T-Deck keeps the host resources (3.7 KiB of packet and channel state, used by the host
    // tasks only, never by an interrupt or the radio's DMA) in the PSRAM, off internal RAM.
    #[cfg(feature = "tdeck-ui")]
    let resources = &mut crate::reexport::alloc::boxed::Box::leak(
        crate::reexport::alloc::boxed::Box::new(ThreadOnly(Resources::new())),
    )
    .0;
    #[cfg(not(feature = "tdeck-ui"))]
    let resources = &mut RESOURCES.take().0;
    let builder = trouble_host::new(controller, resources)
        .set_random_address(Address::random(identity_address()))
        .set_random_generator_seed(&seed);
    drop(seed);
    let stack: &'static BleStack = &STACK.init(ThreadOnly(builder.build())).0;

    // The GAP name is fixed for this boot; later name changes reach the advertising data only
    // (`BleShared::set_name`).
    let name: &'static DeviceName = NAME.init(params.name);
    // ZephCore's attribute table; the Device Information model is the board name.
    static INFO: StaticCell<DeviceInformation<'static>> = StaticCell::new();
    let info: &'static DeviceInformation<'static> = INFO.init(DeviceInformation::new(model));
    let server = new_server(name.as_str(), info).map_err(|_| BleError::Gatt)?;
    let server: &'static NusServer<'static> = &SERVER.init(ThreadOnly(server)).0;

    // The passkey the stack runs with for this boot (the Bluetooth update gate reads it), set
    // before its tasks can run; a failed spawn below puts "default" (refusing) back.
    #[cfg(feature = "handheld-ota")]
    let passkey =
        crate::handheld::ble_ota::BootPasskey::arm(params.passkey == em_app::ble::DEFAULT_PASSKEY);
    spawner.spawn(ble_host_task(stack.runner()).map_err(|_| BleError::Spawn)?);
    spawner.spawn(
        ble_task(
            stack,
            server,
            shared,
            BondStore::new(BondRegion::new()),
            params,
        )
        .map_err(|_| BleError::Spawn)?,
    );
    #[cfg(feature = "handheld-ota")]
    passkey.keep();
    Ok(())
}
