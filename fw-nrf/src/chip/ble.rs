//! The BLE side of a companion build: the TrouBLE host over the SoftDevice Controller, the NUS
//! GATT server and the two tasks.
//!
//! The pairing, bond and link logic is `em_app::ble`; this module only owns what has to be
//! concrete and `'static`: the host resources, the stack, the server and the tasks (embassy tasks
//! cannot be generic).

use em_app::ble::{
    BleParams, BleShared, BondStore, DeviceInformation, DeviceName, NusServer, STACK_BOND_CAPACITY,
    new_server,
};
use em_app::ble::{ble_host_run, ble_run};
use embassy_executor::Spawner;
use embassy_nrf::pac;
use nrf_sdc::SoftdeviceController;
use static_cell::{ConstStaticCell, StaticCell};
use trouble_host::prelude::{Address, DefaultPacketPool, HostResources, Runner, Stack};

use super::flash::BondRegion;

/// Max simultaneous connections (ZephCore `BT_MAX_CONN=1`).
const CONNECTIONS_MAX: usize = 1;
/// L2CAP channels: signalling, ATT and SMP.
const L2CAP_CHANNELS_MAX: usize = 3;

type Resources =
    HostResources<DefaultPacketPool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX, 1, STACK_BOND_CAPACITY>;
type Controller = SoftdeviceController<'static>;
type BleStack = Stack<'static, Controller, DefaultPacketPool>;

/// A value that lives in a `static` but is only ever used by the thread-mode executor's tasks.
struct ThreadOnly<T>(T);

// SAFETY: the BLE host resources, stack and server are created in `start` and then used only by
// the tasks spawned there, all on the one thread-mode executor of the single-core chip; nothing
// reaches them from an interrupt or another executor (the radio executor never touches BLE). The
// `Send` bound is needed only because a `static` must be `Sync`, which `StaticCell` derives from
// `Send`; TrouBLE's types are `!Send` because of the `RefCell`s and raw packet pointers inside.
unsafe impl<T> Send for ThreadOnly<T> {}

/// Why BLE did not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BleError {
    /// The GATT server could not be built.
    Gatt,
    /// A task could not be spawned.
    Spawn,
}

/// The random static identity address, as Zephyr and the SoftDevice derive it:
/// `FICR.DEVICEADDR` with the two top bits set.
pub fn identity_address() -> [u8; 6] {
    let lo = pac::FICR.deviceaddr(0).read().to_le_bytes();
    let hi = pac::FICR.deviceaddr(1).read().to_le_bytes();
    [lo[0], lo[1], lo[2], lo[3], hi[0], hi[1] | 0xC0]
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

/// Builds the TrouBLE stack over `controller`, the GATT server (`model`: the board name for the
/// Device Information Service) and the bond store, and spawns the host and connection tasks. The
/// stored bonds are loaded by `ble_run` itself.
///
/// # Errors
///
/// [`BleError`] if the GATT server or a task cannot be created; the companion then continues
/// over USB only.
pub fn start(
    spawner: Spawner,
    controller: Controller,
    shared: &'static BleShared,
    params: BleParams,
    model: &'static str,
) -> Result<(), BleError> {
    static RESOURCES: ConstStaticCell<ThreadOnly<Resources>> =
        ConstStaticCell::new(ThreadOnly(Resources::new()));
    static STACK: StaticCell<ThreadOnly<BleStack>> = StaticCell::new();
    static SERVER: StaticCell<ThreadOnly<NusServer<'static>>> = StaticCell::new();
    static NAME: StaticCell<DeviceName> = StaticCell::new();

    let stack = trouble_host::new(controller, &mut RESOURCES.take().0)
        .set_random_address(Address::random(identity_address()))
        .build();
    let stack: &'static BleStack = &STACK.init(ThreadOnly(stack)).0;

    // The GAP name is fixed for this boot; later name changes reach the advertising data only
    // (`BleShared::set_name`).
    let name: &'static DeviceName = NAME.init(params.name);
    // ZephCore's attribute table; the Device Information model is the board name.
    static INFO: StaticCell<DeviceInformation<'static>> = StaticCell::new();
    let info: &'static DeviceInformation<'static> = INFO.init(DeviceInformation::new(model));
    let server = new_server(name.as_str(), info).map_err(|_| BleError::Gatt)?;
    let server: &'static NusServer<'static> = &SERVER.init(ThreadOnly(server)).0;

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
    Ok(())
}
