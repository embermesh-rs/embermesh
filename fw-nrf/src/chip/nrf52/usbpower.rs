//! USB power: VBUS detection by the POWER peripheral, and the HFXO held only while a cable is in.
//!
//! The firmware used to bind embassy's hardware VBUS detector and hold the HFXO for the whole
//! run. Now [`UsbPowerHandler`] shares the `CLOCK_POWER` interrupt with MPSL's clock handler
//! (MPSL handles only the CLOCK events and clears no POWER event, which is the same split nRF
//! Connect SDK uses: this is also how the previous detector worked beside it) and only wakes
//! [`usb_power_task`]. The task reads `USBREGSTATUS`, which is the truth (an event may be
//! consumed, or missed before the interrupt was enabled), and follows [`VbusTracker`]: on a
//! cable insert it holds the HFXO, waits for it to run, tells the USB driver ([`SoftwareVbusDetect`])
//! that VBUS is there, then that the regulator is ready; on a removal it tells the driver first and
//! then drops the HFXO claim. The initial state is read from `USBREGSTATUS` at the task's start.
//!
//! The USBD itself is switched on and off by embassy's USB driver in response to those reports.

use embassy_executor::Spawner;
use embassy_nrf::interrupt::typelevel::{CLOCK_POWER, Handler, Interrupt};
use embassy_nrf::pac;
use embassy_nrf::usb::vbus_detect::SoftwareVbusDetect;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use log::{error, info};
use nrf_sdc::mpsl::MultiprotocolServiceLayer;
use static_cell::StaticCell;

use crate::chip::hfxo::{self, Lease, User};
use crate::pure::usb_power::{VbusState, VbusTracker};

/// The POWER USB events happened.
static EVENT: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// The POWER half of the `CLOCK_POWER` interrupt: acknowledges the USB events and wakes
/// [`usb_power_task`]. Bound next to MPSL's clock handler in `Irqs`.
pub struct UsbPowerHandler;

impl Handler<CLOCK_POWER> for UsbPowerHandler {
    unsafe fn on_interrupt() {
        let regs = pac::POWER;
        let mut any = false;
        if regs.events_usbdetected().read() != 0 {
            regs.events_usbdetected().write_value(0);
            any = true;
        }
        if regs.events_usbremoved().read() != 0 {
            regs.events_usbremoved().write_value(0);
            any = true;
        }
        if regs.events_usbpwrrdy().read() != 0 {
            regs.events_usbpwrrdy().write_value(0);
            any = true;
        }
        if any {
            EVENT.signal(());
        }
    }
}

/// The current VBUS state, from `USBREGSTATUS`.
fn read_state() -> VbusState {
    let st = pac::POWER.usbregstatus().read();
    VbusState {
        detected: st.vbusdetect(),
        ready: st.outputrdy(),
    }
}

/// Enables the POWER USB interrupts and returns the VBUS detector for the USB driver; it starts
/// as "no VBUS" and [`usb_power_task`] reports the real state. Call after MPSL is up (its clock
/// handler shares the interrupt).
pub fn init() -> &'static SoftwareVbusDetect {
    static VBUS: StaticCell<SoftwareVbusDetect> = StaticCell::new();
    let regs = pac::POWER;
    regs.events_usbdetected().write_value(0);
    regs.events_usbremoved().write_value(0);
    regs.events_usbpwrrdy().write_value(0);
    regs.intenset().write(|w| {
        w.set_usbdetected(true);
        w.set_usbremoved(true);
        w.set_usbpwrrdy(true);
    });
    // Enable the interrupt here as the old hardware detector did; MPSL sets its priority (P4) and
    // may or may not enable it. The pending bit is left alone: it may belong to a CLOCK event.
    // SAFETY: `CLOCK_POWER` is bound in `Irqs` to MPSL's clock handler and `UsbPowerHandler`,
    // which are initialised (MPSL is up, see the doc of this function) and the priority is set.
    unsafe { CLOCK_POWER::enable() };
    // A fresh detector: no VBUS until the task has the clock.
    VBUS.init(SoftwareVbusDetect::new(false, false))
}

/// Follows VBUS for the USB driver and holds the HFXO while it is present. Never returns.
#[embassy_executor::task]
pub async fn usb_power_task(vbus: &'static SoftwareVbusDetect) -> ! {
    let mut tracker = VbusTracker::new();
    let mut lease: Option<Lease> = None;
    loop {
        let now = read_state();
        let step = tracker.observe(now);
        if step.hold_clock {
            lease = Some(hfxo::acquire(User::Usb).await);
        }
        if let Some(d) = step.detected {
            info!("usb: VBUS {}", if d { "present" } else { "gone" });
            vbus.detected(d);
        }
        if step.ready {
            vbus.ready();
        }
        if step.release_clock {
            lease = None;
        }
        // Not held while the cable is out.
        debug_assert_eq!(lease.is_some(), tracker.clock_held());
        EVENT.wait().await;
    }
}

/// Starts the HFXO owner and the USB power task; the detector to give the USB driver.
pub fn start(
    spawner: Spawner,
    mpsl: &'static MultiprotocolServiceLayer<'static>,
) -> &'static SoftwareVbusDetect {
    match hfxo::hfxo_task(mpsl) {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the HFXO task: {e:?}"),
    }
    let vbus = init();
    match usb_power_task(vbus) {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the USB power task: {e:?}"),
    }
    vbus
}
