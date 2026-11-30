//! The wired link of the nRF52840: the USB CDC ACM device.
//!
//! With MPSL running the VBUS state comes from the POWER events ([`super::usbpower`]); in the
//! fault console (no MPSL) the HFXO is started directly and VBUS is assumed present.

use em_app::link::{UsbCfg, UsbMode};
use embassy_executor::Spawner;
use embassy_nrf::peripherals::USBD;
use embassy_nrf::usb::Driver as UsbDriverHal;
use embassy_nrf::usb::vbus_detect::SoftwareVbusDetect;
use embassy_nrf::{Peri, pac};
use heapless::String;
use log::error;
use nrf_sdc::mpsl::MultiprotocolServiceLayer;
use static_cell::StaticCell;

use super::irq::Irqs;
use crate::chip::boot;
use crate::{LOG, RoleKind, USB, usb_mode};

/// USB identity: ZephCore's VID (so existing host tools and udev rules keep working), and PID 0x0004 for the repeater, 0x0006 for the
/// companion and the room server, sensor
/// and KISS modem.
pub const USB_VID: u16 = 0x2FE3;

/// The peripherals of the wired link.
#[derive(Debug)]
pub struct WiredParts {
    /// The USB device.
    pub usbd: Peri<'static, USBD>,
}

/// The device id as 16 hex digits, the USB serial number (also used by the `maint` image).
pub(crate) fn usb_serial() -> &'static str {
    static SERIAL: StaticCell<String<16>> = StaticCell::new();
    let mut s = String::new();
    for word in [pac::FICR.deviceid(1).read(), pac::FICR.deviceid(0).read()] {
        for shift in (0..8).rev() {
            let nibble = ((word >> (shift * 4)) & 0xF) as u8;
            let c = if nibble < 10 {
                b'0' + nibble
            } else {
                b'A' + nibble - 10
            };
            let _ = s.push(char::from(c));
        }
    }
    SERIAL.init(s).as_str()
}

/// The USB identity of a role, with the device id as the serial number. Call once.
fn usb_cfg(kind: RoleKind) -> UsbCfg {
    UsbCfg {
        vid: USB_VID,
        pid: match kind {
            RoleKind::Repeater => 0x0004,
            RoleKind::Companion
            | RoleKind::RoomServer
            | RoleKind::Sensor
            | RoleKind::KissModem
            | RoleKind::Observer => 0x0006,
        },
        manufacturer: "EmberMesh",
        product: match kind {
            RoleKind::Repeater => "EmberMesh Repeater",
            RoleKind::Companion => "EmberMesh Companion",
            RoleKind::RoomServer => "EmberMesh Room Server",
            RoleKind::Sensor => "EmberMesh Sensor",
            RoleKind::KissModem => "EmberMesh KISS Modem",
            RoleKind::Observer => "EmberMesh Observer",
        },
        serial: usb_serial(),
    }
}

type UsbDriver = UsbDriverHal<'static, &'static SoftwareVbusDetect>;

/// The USB device on the POWER-event VBUS detector ([`super::usbpower`]; MPSL up).
#[embassy_executor::task]
async fn usb_task(driver: UsbDriver, cfg: UsbCfg, mode: UsbMode) -> ! {
    em_app::link::usb_run(driver, cfg, mode, &USB, &LOG, boot::reboot_to_bootloader).await
}

/// The USB device without MPSL (fault console): VBUS assumed present.
#[embassy_executor::task]
async fn degraded_usb_task(driver: UsbDriver, cfg: UsbCfg) -> ! {
    em_app::link::usb_run(
        driver,
        cfg,
        UsbMode::Console,
        &USB,
        &LOG,
        boot::reboot_to_bootloader,
    )
    .await
}

/// Starts the USB power task (and with it the HFXO while VBUS is present) and the USB device in the
/// mode of `kind`. MPSL must be running.
pub fn start(
    spawner: Spawner,
    p: WiredParts,
    mpsl: &'static MultiprotocolServiceLayer<'static>,
    kind: RoleKind,
) {
    let vbus = super::usbpower::start(spawner, mpsl);
    let usb = UsbDriverHal::new(p.usbd, Irqs, vbus);
    match usb_task(usb, usb_cfg(kind), usb_mode(kind)) {
        Ok(token) => spawner.spawn(token),
        Err(e) => error!("cannot spawn usb: {e:?}"),
    }
}

/// Starts USB for the fault console when MPSL is not running: the HFXO directly, no VBUS
/// interrupt (MPSL's clock handler must never be entered uninitialised).
pub fn start_degraded(spawner: Spawner, p: WiredParts, kind: RoleKind) {
    static VBUS: StaticCell<SoftwareVbusDetect> = StaticCell::new();
    let vbus: &'static SoftwareVbusDetect = VBUS.init(SoftwareVbusDetect::new(true, true));
    pac::CLOCK.tasks_hfclkstart().write_value(1);
    while pac::CLOCK.events_hfclkstarted().read() == 0 {}
    let driver = UsbDriverHal::new(p.usbd, Irqs, vbus);
    match degraded_usb_task(driver, usb_cfg(kind)) {
        Ok(token) => spawner.spawn(token),
        Err(e) => error!("cannot spawn usb: {e:?}"),
    }
}
