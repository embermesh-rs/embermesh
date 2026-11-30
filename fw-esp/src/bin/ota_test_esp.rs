//! Dev only, never shipped: hardware test of the OTA slot writer, the activation, the boot check,
//! the confirmation and the retained OTA request, on the RAK3112.
//!
//! Embeds two OTA packages at build time, named by the environment variables
//! `EM_OTA_TEST_PKG_A` and `EM_OTA_TEST_PKG_B` (paths to `.ota` files for the board `rak3112`
//! and the role `repeater`, signed with the key this bin is built with, `EM_OTA_PUBKEY`; use a
//! throwaway test key, never the release key). Logs over the USB-Serial-JTAG (esp-println) and
//! takes one-letter commands from it. At boot it installs the flash (the partition table check),
//! runs the boot check and reports the retained OTA request.
//!
//! Commands: `a` install package A into the inactive slot and activate it (`r` then boots it;
//! afterwards a new session must be refused as busy); `b` install package B, which must be
//! refused at the key-block check when B is a bench image and this bin has a key; `m` write A with one body byte flipped (must fail the hash check); `o` write A with
//! one byte too many (must be refused); `x` write three sectors of A and abort; `u` A's header
//! marked unsigned (must be refused); `g` A's signature with one bit flipped (must be refused);
//! `n` a second session while one is open (must be busy); `s` the `otadata` status; `c` confirm
//! the running image; `v` try to begin a session and print the result; `q` set the retained OTA request and reboot; `r` reboot.
#![no_std]
#![no_main]

use core::cell::RefCell;

use embassy_executor::Spawner;
use embassy_time::{Instant, Timer};
use embermesh::ota_image::{FLAG_UNSIGNED, HEADER_LEN, OtaHeader};
use embermesh::role::RoleKind;
use esp_hal::clock::CpuClock;
use esp_hal::peripherals::{FLASH, USB_DEVICE};
use esp_hal::timer::timg::TimerGroup;
use esp_hal::usb::usb_serial_jtag::UsbSerialJtag;
use fw_esp::board::BoardDef;
use fw_esp::boards::Rak3112;
use fw_esp::chip::boot::{self, ResetInfo};
use fw_esp::chip::ota::{self, BootCheck, OtaError, OtaSession};
use fw_esp::chip::{flash, retained};
use log::{error, info, warn};
use static_cell::StaticCell;

esp_bootloader_esp_idf::esp_app_desc!();

/// The USB-Serial-JTAG drops output until a host opens the port: time for a monitor to attach.
const ATTACH_SECS: u64 = 4;
/// Bytes per write call: about one TCP segment, as an HTTP upload delivers them.
const CHUNK: usize = 1460;

static PKG_A: &[u8] = include_bytes!(env!("EM_OTA_TEST_PKG_A"));
static PKG_B: &[u8] = include_bytes!(env!("EM_OTA_TEST_PKG_B"));

/// What the command task owns.
struct Parts {
    reset: ResetInfo,
    ota_request: bool,
    usb: USB_DEVICE<'static>,
    flash: FLASH<'static>,
}

/// How a test run alters the package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    None,
    FlipBodyByte,
    ExtraByte,
    AbortAfter3Sectors,
    MarkUnsigned,
    FlipSignature,
}

fn header(pkg: &[u8]) -> Option<[u8; HEADER_LEN]> {
    pkg.first_chunk::<HEADER_LEN>().copied()
}

/// Runs one upload of `pkg` with `fault`, as the HTTP side will: header check, session, writes,
/// finish, and activation when nothing was altered.
async fn upload(pkg: &[u8], fault: Fault) -> Result<(), OtaError> {
    let Some(mut raw) = header(pkg) else {
        error!("package shorter than a header");
        return Err(OtaError::Incomplete);
    };
    match fault {
        Fault::MarkUnsigned => raw[10] |= FLAG_UNSIGNED as u8,
        Fault::FlipSignature => raw[HEADER_LEN - 1] ^= 1,
        _ => {}
    }
    let len = u32::try_from(pkg.len()).map_err(|_| OtaError::TooLarge)?;
    let start = Instant::now();
    let h: OtaHeader = ota::check_package_header(&raw, len)?;
    info!(
        "header ok: {:?} {:?} {:?}, {} bytes",
        h.board_str(),
        h.role_str(),
        h.version_str(),
        h.image_len
    );
    let mut s = OtaSession::begin(h.image_len)?;
    let body = &pkg[HEADER_LEN..];
    let mut sent = 0usize;
    for c in body.chunks(CHUNK) {
        if fault == Fault::AbortAfter3Sectors && sent >= 3 * 4096 {
            info!("aborting after {sent} bytes");
            s.abort();
            return Ok(());
        }
        if fault == Fault::FlipBodyByte && sent <= body.len() / 2 && body.len() / 2 < sent + c.len()
        {
            let mut copy = [0u8; CHUNK];
            copy[..c.len()].copy_from_slice(c);
            copy[body.len() / 2 - sent] ^= 0x40;
            s.write(&copy[..c.len()])?;
        } else {
            s.write(c)?;
        }
        sent += c.len();
        embassy_futures::yield_now().await;
    }
    if fault == Fault::ExtraByte {
        s.write(&[0])?;
    }
    let written_ms = start.elapsed().as_millis();
    let v = s.finish(&h.image_sha256).await?;
    info!(
        "written in {written_ms} ms, verified at {} ms",
        start.elapsed().as_millis()
    );
    ota::activate(v)?;
    info!(
        "activated at {} ms; `r` boots it",
        start.elapsed().as_millis()
    );
    Ok(())
}

/// Runs a test that must fail with `want`.
async fn expect_err(name: &str, pkg: &[u8], fault: Fault, want: OtaError) {
    match upload(pkg, fault).await {
        Err(e) if e == want => info!("PASS {name}: {e:?}"),
        r => error!("FAIL {name}: {r:?}, wanted {want:?}"),
    }
}

#[embassy_executor::task]
async fn main_task(parts: Parts) {
    Timer::after_secs(ATTACH_SECS).await;
    let Parts {
        reset,
        ota_request,
        usb,
        flash: fl,
    } = parts;
    info!(
        "ota_test_esp: {} ({}), A {} bytes, B {} bytes",
        fw_esp::FIRMWARE_VERSION,
        fw_esp::BUILD_DATE,
        PKG_A.len(),
        PKG_B.len()
    );
    info!(
        "boot: carried {} unclean, retained OTA request {ota_request}",
        reset.carried
    );
    let spec = &<Rak3112 as BoardDef>::SPEC;
    if let Err(e) = flash::install(fl, spec) {
        error!("flash layout: {e:?}");
    }
    ota::init(spec, RoleKind::Repeater);
    if ota::boot_check(reset.consecutive_panics()) == BootCheck::Reverted {
        info!("reverted: rebooting");
        Timer::after_millis(100).await;
        boot::reboot();
    }
    info!("ready: a b m o x u g n s v c q r");

    let usb = RefCell::new(UsbSerialJtag::new(usb));
    loop {
        Timer::after_millis(50).await;
        let Ok(cmd) = usb.borrow_mut().read_byte() else {
            continue;
        };
        match cmd {
            b'a' => {
                match upload(PKG_A, Fault::None).await {
                    Ok(()) => info!("PASS install a"),
                    Err(e) => error!("FAIL install a: {e:?}"),
                }
                match OtaSession::begin(4096) {
                    Err(OtaError::Busy) => info!("PASS busy after activation"),
                    r => error!("FAIL busy after activation: {:?}", r.err()),
                }
            }
            b'b' => match upload(PKG_B, Fault::None).await {
                Err(OtaError::ImageKey) => info!("PASS bench image refused: ImageKey"),
                Ok(()) => warn!("install b: accepted (a dev build or a release-flavour B)"),
                Err(e) => error!("FAIL install b: {e:?}"),
            },
            b'm' => {
                expect_err(
                    "hash mismatch",
                    PKG_A,
                    Fault::FlipBodyByte,
                    OtaError::HashMismatch,
                )
                .await
            }
            b'o' => expect_err("overrun", PKG_A, Fault::ExtraByte, OtaError::Overrun).await,
            b'x' => match upload(PKG_A, Fault::AbortAfter3Sectors).await {
                Ok(()) => info!("PASS abort"),
                Err(e) => error!("FAIL abort: {e:?}"),
            },
            b'u' => {
                expect_err(
                    "unsigned",
                    PKG_A,
                    Fault::MarkUnsigned,
                    OtaError::Header(embermesh::ota_image::HeaderError::Unsigned),
                )
                .await
            }
            b'g' => {
                expect_err(
                    "bad signature",
                    PKG_A,
                    Fault::FlipSignature,
                    OtaError::Header(embermesh::ota_image::HeaderError::BadSignature),
                )
                .await
            }
            b'n' => {
                let first = OtaSession::begin(4096);
                match (&first, OtaSession::begin(4096)) {
                    (Ok(_), Err(OtaError::Busy)) => info!("PASS busy"),
                    (f, r) => error!("FAIL busy: first {:?}, second {:?}", f.is_ok(), r.err()),
                }
                drop(first);
                match OtaSession::begin(4096) {
                    Ok(_) => info!("PASS free again after the first session ended"),
                    Err(e) => error!("FAIL free again: {e:?}"),
                }
            }
            b's' => {
                // With no unclean boots counted the check never reverts: it only logs.
                let _ = ota::boot_check(0);
                info!("slots: {:?}", flash::ota_slots());
            }
            b'v' => match OtaSession::begin(4096) {
                Ok(_) => info!("begin: ok"),
                Err(e) => info!("begin: {e:?}"),
            },
            b'c' => match ota::confirm_running() {
                Ok(()) => info!("confirm: ok"),
                Err(e) => error!("confirm: {e:?}"),
            },
            b'q' => {
                info!("setting the OTA request, rebooting");
                Timer::after_millis(100).await;
                retained::set_ota_request();
                boot::reboot();
            }
            b'r' => {
                info!("reboot");
                Timer::after_millis(100).await;
                boot::reboot();
            }
            b'\r' | b'\n' => {}
            other => warn!("unknown command {other:#04x}"),
        }
    }
}

#[esp_hal::main]
fn main() -> ! {
    static EXECUTOR: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    let reset = boot::take_reset_info();
    let ota_request = retained::take_ota_request();
    esp_println::logger::init_logger(log::LevelFilter::Info);
    let (_board, chip) = <Rak3112 as BoardDef>::take(p);
    let fw_esp::chip::ChipParts {
        flash,
        usb,
        timg0,
        sw_int0,
        ..
    } = chip;
    match (timg0, sw_int0) {
        (Some(t), Some(sw)) => esp_rtos::start(TimerGroup::new(t).timer0, sw),
        _ => esp_hal::system::software_reset(),
    }
    let parts = Parts {
        reset,
        ota_request,
        usb,
        flash,
    };
    EXECUTOR
        .init(esp_rtos::embassy::Executor::new())
        .run(|spawner: Spawner| match main_task(parts) {
            Ok(t) => spawner.spawn(t),
            Err(_) => esp_hal::system::software_reset(),
        })
}
