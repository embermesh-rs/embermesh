//! The ESP-NOW bridge (feature `espnow-bridge`): upstream MeshCore's `ESPNowBridge`, broadcast
//! frames on one WiFi channel.
//!
//! The WiFi controller starts in station mode without joining any access point (esp-radio's
//! default mode; nothing else uses the WiFi in this image), at the maximum TX power, and
//! `esp_now().split()` adds the broadcast peer itself. A config request is applied as follows:
//!
//! - first start, or start after a stop: a new controller, then the channel;
//! - a running link with a new channel: `set_channel` on the live link (about 1 ms);
//! - a running link with the same channel: only the secret changes;
//! - stop: everything is dropped (ESP-NOW deinit, then the WiFi driver).
//!
//! The radio refuses some channels the CLI accepts (upstream allows 1 to 14; channel 14 is not
//! allowed in the default country): the bridge then logs it and stays stopped until the next
//! config.
//!
//! The first WiFi start after boot blocks the CPU for up to about 60 ms (PHY calibration with
//! interrupts masked). [`start`] therefore runs the boot's first config before the radio
//! service starts, so no LoRa interrupt waits on it.
//!
//! Received frames longer than 250 bytes are dropped (ESP-NOW v2 delivers up to 1470); packets
//! longer than 246 bytes cannot be sent and are dropped and counted
//! (`em_app::bridge::espnow`). Sends are `send_async` only: a blocking send would spin on the
//! driver's callback. A send is awaited to the end (dropping the driver's future early would
//! confuse its completion state) and logged when it takes over 100 ms. The secret never reaches
//! the log.
//!
//! Turning the bridge on at run time (`set bridge.enabled on`, or a restart after the radio
//! refused a channel) starts the WiFi from the mesh's executor: the first start after boot can
//! then mask interrupts for up to about 60 ms, during which a LoRa reception may be missed.

use em_app::bridge::espnow::{encode_frame, receive_frame};
use em_app::bridge::{BRIDGE, BridgeLinkCfg};
use embassy_futures::select::{Either, Either3, select, select3};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_hal::peripherals::WIFI;
use esp_radio::esp_now::BROADCAST_ADDRESS;
use esp_radio::wifi::{ControllerConfig, WifiController};
use log::{error, info, warn};
use meshcore::bridge::ESPNOW_MAX_FRAME;

/// Set once the task has handled the boot's first config (started the link, or found it off).
static FIRST_DONE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// A send that takes longer than this is logged (it still completes: the driver's future must
/// not be dropped before its callback). Sends normally take 2 to 5 ms, at worst about 40.
const SLOW_SEND: Duration = Duration::from_millis(100);

/// How long [`start`] waits for the first config to be handled.
const FIRST_WAIT: Duration = Duration::from_secs(2);

/// The WiFi driver's buffers, which the repeater's heap is sized for. The OTA hotspot uses fewer
/// (`net::softap`).
fn controller_config() -> ControllerConfig {
    ControllerConfig::default()
        .with_static_rx_buf_num(6)
        .with_dynamic_rx_buf_num(12)
        .with_dynamic_tx_buf_num(12)
        .with_rx_ba_win(6)
}

/// Spawns [`espnow_task`] on `wifi` and waits (up to two seconds) until it has handled the
/// boot's first config, so the first WiFi start happens before the radio service runs. Call
/// after the role's boot, which sends that config.
pub async fn start(spawner: embassy_executor::Spawner, wifi: WIFI<'static>) {
    match espnow_task(wifi) {
        Ok(token) => spawner.spawn(token),
        Err(e) => {
            error!("cannot spawn the espnow task: {e:?}");
            return;
        }
    }
    if with_timeout(FIRST_WAIT, FIRST_DONE.wait()).await.is_err() {
        warn!("bridge: espnow did not start in time");
    }
}

/// Runs the ESP-NOW link for the bridge's config requests ([`BRIDGE`]). Never returns.
#[embassy_executor::task]
async fn espnow_task(mut wifi: WIFI<'static>) -> ! {
    let mut next = BRIDGE.wait_cfg().await;
    loop {
        let Some(cfg) = next else {
            info!("bridge: espnow stopped");
            FIRST_DONE.signal(());
            next = BRIDGE.wait_cfg().await;
            continue;
        };
        next = run_link(wifi.reborrow(), cfg).await;
    }
}

/// Why a running link ended.
enum End {
    /// A stop request.
    Stop,
    /// The radio refused a new channel; the link is down until the next config.
    Refused,
}

/// Starts the controller and ESP-NOW on `cfg`'s channel and runs the link until a stop request
/// or a refused channel; the config request to handle next. Everything is dropped on return.
async fn run_link(wifi: WIFI<'_>, mut cfg: BridgeLinkCfg) -> Option<BridgeLinkCfg> {
    let mut ctl = match WifiController::new(wifi, controller_config()) {
        Ok(c) => c,
        Err(e) => {
            error!("bridge: espnow: WiFi did not start: {e:?}");
            FIRST_DONE.signal(());
            return BRIDGE.wait_cfg().await;
        }
    };
    crate::net::apply_max_tx_power(&mut ctl, false);
    // One instance at a time: every part is dropped before the next call.
    let (manager, mut tx, mut rx) = ctl.esp_now().split();
    if let Err(e) = manager.set_channel(cfg.channel) {
        warn!(
            "bridge: espnow: channel {} refused by the radio ({e:?}); bridge stopped",
            cfg.channel
        );
        FIRST_DONE.signal(());
        drop((manager, tx, rx));
        drop(ctl);
        return BRIDGE.wait_cfg().await;
    }
    BRIDGE.set_running(true);
    FIRST_DONE.signal(());
    info!("bridge: espnow up on channel {}", cfg.channel);

    let mut frame = [0u8; ESPNOW_MAX_FRAME];
    let end = loop {
        match select3(
            rx.receive_async(),
            BRIDGE.next_outbound(),
            BRIDGE.wait_cfg(),
        )
        .await
        {
            Either3::First(rcv) => {
                receive_frame(&BRIDGE, rcv.data(), cfg.secret(), super::wake_mesh);
            }
            Either3::Second(pkt) => {
                if let Some(n) = encode_frame(&BRIDGE, &pkt, cfg.secret(), &mut frame) {
                    // Broadcast has no acknowledgement: Ok only means the frame left the MAC.
                    // Nothing else of the link runs while a send waits (received frames wait in
                    // the driver's queue, outgoing packets in the bridge queue), so a send that
                    // hangs is logged; it is never abandoned.
                    let started = Instant::now();
                    let mut send = core::pin::pin!(tx.send_async(&BROADCAST_ADDRESS, &frame[..n]));
                    let sent = match select(send.as_mut(), Timer::after(SLOW_SEND)).await {
                        Either::First(r) => r,
                        Either::Second(()) => {
                            warn!(
                                "bridge: espnow send still waiting after {} ms",
                                SLOW_SEND.as_millis()
                            );
                            let r = send.await;
                            warn!(
                                "bridge: espnow send done after {} ms",
                                started.elapsed().as_millis()
                            );
                            r
                        }
                    };
                    if sent.is_err() {
                        BRIDGE.count_io_error();
                    }
                }
            }
            Either3::Third(Some(new)) => {
                if new.channel != cfg.channel {
                    if let Err(e) = manager.set_channel(new.channel) {
                        warn!(
                            "bridge: espnow: channel {} refused by the radio ({e:?}); bridge stopped",
                            new.channel
                        );
                        break End::Refused;
                    }
                    info!("bridge: espnow moved to channel {}", new.channel);
                }
                cfg = new;
            }
            Either3::Third(None) => break End::Stop,
        }
    };
    BRIDGE.set_running(false);
    drop((manager, tx, rx));
    drop(ctl);
    match end {
        End::Stop => None,
        End::Refused => BRIDGE.wait_cfg().await,
    }
}
