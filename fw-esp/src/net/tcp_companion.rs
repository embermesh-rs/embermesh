//! The companion's WiFi: the station, DHCP and the TCP companion port (feature
//! `companion-wifi`).
//!
//! [`start`] brings the WiFi station up next to BLE (esp-radio's coexistence) with the
//! companion's `wifi.ssid` and `wifi.pwd`, and serves one app at a time on
//! [`em_app::link::tcp::TCP_PORT`] with upstream's framing (`'<'` or `'>'`, a little-endian
//! length, the payload). Everything runs on the main executor: there is no TLS, so no task here
//! does long work.
//!
//! As in ZephCore, a second client is refused while one is connected (nothing listens then).
//! Unlike it, once the client has sent no frame for
//! [`STALE_CLIENT_S`](em_app::link::tcp::STALE_CLIENT_S), a second socket listens, and a new
//! connection from the client's address replaces it
//! ([`replaces_client`](em_app::link::tcp::replaces_client)): an app can open a new connection
//! and forget the old one, which its host keeps alive. A frame longer than the protocol allows
//! closes the client, and a send that cannot go out for [`SEND_STALL_MS`] closes it too. A
//! client that stops reading never holds
//! Bluetooth and USB up: the TCP link is never busy, frames that find its queue full are dropped
//! for it alone, and a queue that stays full for [`SEND_STALL_MS`] closes the client.
//! Keep-alive probes and an idle timeout free the slot of a client that went away without
//! closing. The port has no authentication, as upstream: the companion refuses the commands that
//! reach secrets or grant powers over it, and replies that carry a secret never go to it.

/// The socket's receive buffer.
pub const TCP_RX_BUF: usize = 1024;
/// The socket's transmit buffer: also the most data that can wait for the client's
/// acknowledgement, so it sets how fast the contact dump goes. With modem sleep an acknowledgement
/// can take until a later beacon, a few hundred milliseconds. A full dump (350 contacts) is
/// 53 KB, and a common client library gives up 10 seconds after it asked.
pub const TCP_TX_BUF: usize = 16_384;
/// The largest IP packet the companion's station sends (the size every IPv4 host must accept).
/// On a weak WiFi link the loss grows with the packet size, and TCP waits a second or more for a
/// segment that is lost again and again: measured at -76 dBm, 7 % of 500-byte and 23 % of
/// 1372-byte pings were lost, and full-size segments could not carry a contact dump in time.
pub const MAX_TX_PACKET: usize = 576;
/// Packets that may wait in the WiFi driver at once. With modem sleep and Bluetooth the driver
/// sends in turns, about one per beacon (100 ms). With esp-radio's default of 3, a contact dump
/// of 90 packets took 3 to 8 seconds on a board although none was lost, which fits 3 packets a
/// turn. Below the driver's 16 dynamic TX buffers (`coex_wifi_config`): what it has no buffer
/// for is dropped.
pub const WIFI_TX_QUEUE: usize = 12;
/// Seconds between keep-alive probes on an idle connection.
pub const KEEPALIVE_S: u64 = 10;
/// Seconds without anything from the client (keep-alive answers count) before the connection
/// is dropped.
pub const IDLE_TIMEOUT_S: u64 = 30;
/// The longest a frame may wait for room in the socket, and the longest the frame queue to the
/// client may stay full, before the client is closed. ZephCore's `TX_SEND_TIMEOUT` is 2 seconds.
/// Here lost packets alone can take longer: the TCP stack sends again after 1, 2 and then 4
/// seconds, and 2 seconds closed clients that were reading. Only this client waits: Bluetooth and
/// USB go on.
pub const SEND_STALL_MS: u64 = 10_000;
/// How often the queue to the client is looked at for [`SEND_STALL_MS`].
pub const STALL_POLL_MS: u64 = 250;

#[cfg(target_os = "none")]
pub use hw::start;

#[cfg(target_os = "none")]
mod hw {
    extern crate alloc;

    use alloc::vec::Vec;
    use core::cell::Cell;

    use em_app::link::TcpShared;
    use em_app::link::tcp::{
        Deframed, STALE_CLIENT_S, TCP_PORT, TcpDeframer, encode_header, replaces_client,
    };
    use em_app::signals::MESH;
    use embassy_executor::Spawner;
    use embassy_futures::select::{Either, Either4, select, select4};
    use embassy_net::driver::{Capabilities, Driver, HardwareAddress, LinkState};
    use embassy_net::tcp::{State, TcpReader, TcpSocket, TcpWriter};
    use embassy_net::{Config, DhcpConfig, IpAddress, Runner, StackResources};
    use embassy_sync::blocking_mutex::raw::NoopRawMutex;
    use embassy_sync::signal::Signal;
    use embassy_time::{Duration, Instant, Timer, with_timeout};
    use embedded_io_async::Write as _;
    use embermesh::role::MeshEvent;
    use esp_hal::peripherals::WIFI;
    use esp_radio::wifi::{ControllerConfig, Interface, PowerSaveMode, WifiController};
    use log::{error, info, warn};
    use zeroize::Zeroize as _;

    use super::{
        IDLE_TIMEOUT_S, KEEPALIVE_S, MAX_TX_PACKET, SEND_STALL_MS, STALL_POLL_MS, TCP_RX_BUF,
        TCP_TX_BUF,
    };
    use crate::net::wifi::{companion_wifi_task, field, set_companion_creds};
    use crate::net::{NetStack, StartError, sta_addr_task, try_leak};

    /// The stack's sockets: the DHCP client, the companion port's two, and one for the DNS
    /// resolver where `embassy-net` has it. A socket the set cannot hold is a panic.
    const SOCKETS: usize = 4;
    /// Bytes read from the socket at a time.
    const READ_CHUNK: usize = 256;

    /// Brings the companion's WiFi up: copies `ssid` and `psk` (prefs fields, cut at their first
    /// NUL) into the station's settings, starts the WiFi driver (the coexistence buffers,
    /// modem sleep, [`crate::net::WIFI_TX_POWER`]) and a DHCP stack seeded with `seed`, and
    /// spawns the stack, the station loop, the address task and the TCP port, which serves
    /// `link`. Call once, after BLE has started. Only the lengths of `ssid` and `psk` are logged.
    ///
    /// # Errors
    ///
    /// [`StartError::Wifi`] when the settings do not fit or the driver refuses them,
    /// [`StartError::RadioInit`] when the driver does not start, [`StartError::NoMemory`] when
    /// the heap cannot hold the stack or the socket buffers, [`StartError::Spawn`] on a second
    /// call. BLE and USB carry on in every case.
    pub fn start(
        spawner: Spawner,
        wifi: WIFI<'static>,
        link: &'static TcpShared,
        ssid: &[u8],
        psk: &[u8],
        seed: u64,
    ) -> Result<(), StartError> {
        if !set_companion_creds(ssid, psk) {
            error!(
                "wifi: SSID ({} bytes) or password ({} bytes) too long",
                field(ssid).len(),
                field(psk).len()
            );
            return Err(StartError::Wifi);
        }
        // The heap first: a failure here leaves the WiFi driver unstarted.
        let resources: &'static mut StackResources<SOCKETS> =
            try_leak(StackResources::new()).ok_or(StartError::NoMemory)?;
        let bufs = socket_buffers().ok_or(StartError::NoMemory)?;
        let config = crate::net::coex_wifi_config(ControllerConfig::default())
            .with_tx_queue_size(super::WIFI_TX_QUEUE);
        let mut controller = WifiController::new(wifi, config).map_err(|e| {
            error!("wifi: init failed: {e:?}");
            StartError::RadioInit
        })?;
        // Modem sleep between beacons, as the uplink's station runs it.
        controller
            .set_power_saving(PowerSaveMode::Minimum)
            .map_err(|_| StartError::Wifi)?;
        // `new` has started the driver and set esp-radio's 5 dBm; raise it.
        crate::net::apply_max_tx_power(&mut controller, true);
        let station = Interface::try_station().ok_or(StartError::Wifi)?;
        let (stack, runner) = embassy_net::new(
            SmallPackets(station),
            Config::dhcpv4(DhcpConfig::default()),
            resources,
            seed,
        );
        spawner.spawn(runner_task(runner).map_err(|_| StartError::Spawn)?);
        spawner.spawn(companion_wifi_task(controller, stack).map_err(|_| StartError::Spawn)?);
        spawner.spawn(sta_addr_task(stack).map_err(|_| StartError::Spawn)?);
        spawner.spawn(tcp_task(stack, link, bufs).map_err(|_| StartError::Spawn)?);
        info!(
            "wifi: companion station up ({}-byte SSID), TCP port {TCP_PORT}",
            field(ssid).len()
        );
        Ok(())
    }

    /// One socket's receive and transmit buffers.
    type Buffers = (&'static mut [u8], &'static mut [u8]);

    /// The buffers of the two sockets, from the heap for the rest of the run; `None` when it
    /// cannot hold them.
    fn socket_buffers() -> Option<[Buffers; 2]> {
        const ONE: usize = TCP_RX_BUF + TCP_TX_BUF;
        let mut io: Vec<u8> = Vec::new();
        io.try_reserve_exact(2 * ONE).ok()?;
        io.resize(2 * ONE, 0);
        let (first, second) = io.leak().split_at_mut(ONE);
        Some([
            first.split_at_mut(TCP_RX_BUF),
            second.split_at_mut(TCP_RX_BUF),
        ])
    }

    /// Bytes of an Ethernet header, which the driver's packet size includes.
    const ETHERNET_HEADER: usize = 14;

    /// The station, sending no IP packet longer than [`MAX_TX_PACKET`]. It still receives
    /// full-size packets. The access point of `start ota` is not affected.
    struct SmallPackets(Interface);

    impl Driver for SmallPackets {
        type RxToken<'a> = <Interface as Driver>::RxToken<'a>;
        type TxToken<'a> = <Interface as Driver>::TxToken<'a>;

        fn receive(
            &mut self,
            cx: &mut core::task::Context<'_>,
        ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
            Driver::receive(&mut self.0, cx)
        }

        fn transmit(&mut self, cx: &mut core::task::Context<'_>) -> Option<Self::TxToken<'_>> {
            Driver::transmit(&mut self.0, cx)
        }

        fn link_state(&mut self, cx: &mut core::task::Context<'_>) -> LinkState {
            self.0.link_state(cx)
        }

        fn capabilities(&self) -> Capabilities {
            let mut caps = self.0.capabilities();
            caps.max_transmission_unit = MAX_TX_PACKET + ETHERNET_HEADER;
            caps
        }

        fn hardware_address(&self) -> HardwareAddress {
            self.0.hardware_address()
        }
    }

    /// Runs the TCP/IP stack.
    #[embassy_executor::task]
    async fn runner_task(mut runner: Runner<'static, SmallPackets>) -> ! {
        runner.run().await
    }

    /// Why a client's session ended.
    #[derive(Debug)]
    enum End {
        /// The client closed, or the connection failed or timed out.
        Closed,
        /// The client announced a frame longer than the protocol allows.
        Oversized(u16),
        /// A frame could not be sent within [`SEND_STALL_MS`].
        SendStalled,
        /// The queue to the client stayed full for [`SEND_STALL_MS`].
        QueueStalled,
        /// The station lost its address.
        LinkDown,
        /// A new connection from the quiet client's address took over (see
        /// [`replaces_client`]). The standby socket holds it.
        Replaced,
    }

    /// When the client last sent a frame.
    struct Heard {
        /// The time of the last frame, or of the connect before the first one.
        at: Cell<Instant>,
        /// Raised by every frame.
        frame: Signal<NoopRawMutex, ()>,
    }

    /// The timeout and keep-alive of a socket about to listen.
    fn configure(socket: &mut TcpSocket<'_>) {
        socket.set_timeout(Some(Duration::from_secs(IDLE_TIMEOUT_S)));
        socket.set_keep_alive(Some(Duration::from_secs(KEEPALIVE_S)));
    }

    /// Resets the connection, or stops listening, and gives the reset time to go out.
    async fn close(socket: &mut TcpSocket<'_>) {
        socket.abort();
        let _ = with_timeout(Duration::from_millis(500), socket.flush()).await;
    }

    /// The companion port: one client at a time, for the rest of the run. One socket serves the
    /// client, the other listens for its replacement once it is quiet; they swap on a takeover.
    #[embassy_executor::task]
    async fn tcp_task(stack: NetStack, link: &'static TcpShared, bufs: [Buffers; 2]) -> ! {
        let [(rx, tx), (standby_rx, standby_tx)] = bufs;
        let mut socket = TcpSocket::new(stack, rx, tx);
        let mut standby = TcpSocket::new(stack, standby_rx, standby_tx);
        let mut deframer = TcpDeframer::new();
        // `socket` already holds the client that replaced the last one.
        let mut accepted = false;
        loop {
            if !accepted {
                stack.wait_config_up().await;
                configure(&mut socket);
                if let Err(e) = socket.accept(TCP_PORT).await {
                    warn!("tcp: accept failed: {e:?}");
                    close(&mut socket).await;
                    continue;
                }
            }
            info!("tcp: client connected");
            let peer = socket.remote_endpoint().map(|e| e.addr);
            let heard = Heard {
                at: Cell::new(Instant::now()),
                frame: Signal::new(),
            };
            deframer.reset();
            link.on_connect();
            MESH.raise(MeshEvent::LINK_RX);
            let dropped_before = link.dropped();
            let end = {
                let (mut r, mut w) = socket.split();
                // The session first: a frame that arrives together with a new connection is
                // counted before the takeover is judged.
                let session = select4(
                    read_loop(&mut r, link, &mut deframer, &heard),
                    write_loop(&mut w, link),
                    queue_watch(link),
                    stack.wait_config_down(),
                );
                match select(session, takeover(&mut standby, peer, &heard)).await {
                    Either::First(Either4::First(e) | Either4::Second(e) | Either4::Third(e))
                    | Either::Second(e) => e,
                    Either::First(Either4::Fourth(())) => End::LinkDown,
                }
            };
            match end {
                End::Closed => info!("tcp: client gone"),
                End::Oversized(len) => warn!("tcp: frame of {len} bytes announced, closing"),
                End::SendStalled | End::QueueStalled => {
                    warn!("tcp: client not reading for {SEND_STALL_MS} ms, closing")
                }
                End::LinkDown => info!("tcp: WiFi down, client dropped"),
                End::Replaced => {
                    info!("tcp: quiet client replaced by a new connection from its address")
                }
            }
            let dropped = link.dropped().wrapping_sub(dropped_before);
            if dropped != 0 {
                warn!("tcp: {dropped} frame(s) dropped for a client that did not read");
            }
            deframer.reset();
            link.on_disconnect();
            MESH.raise(MeshEvent::LINK_RX);
            close(&mut socket).await;
            // The next client, which may be waiting already, must not inherit this session.
            link.disconnect_taken().await;
            // An app that opens a new connection and then closes the old one can end the session
            // before the takeover is judged: its new connection is served too.
            accepted = matches!(end, End::Replaced)
                || (matches!(end, End::Closed)
                    && standby.state() == State::Established
                    && peer.is_some()
                    && standby.remote_endpoint().map(|e| e.addr) == peer);
            if accepted {
                core::mem::swap(&mut socket, &mut standby);
            } else {
                close(&mut standby).await;
            }
        }
    }

    /// Waits until the client has been quiet for [`STALE_CLIENT_S`], then listens on `standby`
    /// until a connection that [`replaces_client`] the one from `peer` arrives. A frame from the
    /// client stops the listening, and the wait starts again. A connection from elsewhere is
    /// reset.
    async fn takeover(standby: &mut TcpSocket<'_>, peer: Option<IpAddress>, heard: &Heard) -> End {
        loop {
            let due = heard.at.get() + Duration::from_secs(STALE_CLIENT_S);
            if Instant::now() < due {
                Timer::at(due).await;
                continue;
            }
            heard.frame.reset();
            configure(standby);
            match select(standby.accept(TCP_PORT), heard.frame.wait()).await {
                Either::First(Ok(())) => {
                    let quiet =
                        core::time::Duration::from_millis(heard.at.get().elapsed().as_millis());
                    // No endpoint: the attempt failed before it was accepted.
                    let newcomer = standby.remote_endpoint().map(|e| e.addr);
                    if newcomer.is_some() && replaces_client(&peer, &newcomer, quiet) {
                        return End::Replaced;
                    }
                }
                Either::First(Err(e)) => {
                    warn!("tcp: accept failed: {e:?}");
                    Timer::after_millis(500).await;
                }
                Either::Second(()) => {}
            }
            close(standby).await;
        }
    }

    /// Reads the client's bytes, deframes them and hands each frame to the mesh loop. Waits for
    /// room in the receive queue, so a busy mesh loop slows the client down through TCP flow
    /// control rather than losing frames. The read buffer is wiped after each chunk (frames may
    /// carry keys and messages).
    async fn read_loop(
        r: &mut TcpReader<'_>,
        link: &'static TcpShared,
        deframer: &mut TcpDeframer,
        heard: &Heard,
    ) -> End {
        let mut buf = [0u8; READ_CHUNK];
        loop {
            let n = match r.read(&mut buf).await {
                Ok(0) | Err(_) => return End::Closed,
                Ok(n) => n,
            };
            let mut used = 0;
            let mut end = None;
            while used < n {
                let (k, ev) = deframer.push(&buf[used..n]);
                used += k;
                match ev {
                    Some(Deframed::Frame(f)) => {
                        heard.at.set(Instant::now());
                        heard.frame.signal(());
                        link.rx.send(f).await;
                        MESH.raise(MeshEvent::LINK_RX);
                    }
                    Some(Deframed::Oversized(len)) => {
                        end = Some(End::Oversized(len));
                        break;
                    }
                    Some(Deframed::Skipped { .. }) | None => {}
                }
            }
            buf[..n].zeroize();
            if let Some(e) = end {
                return e;
            }
        }
    }

    /// Sends the mesh loop's frames to the client, each with its header. A frame that cannot be
    /// handed to the socket within [`SEND_STALL_MS`] ends the session. The next frame is asked for
    /// only once this one is in the socket: [`TcpShared::next_tx`] relies on it.
    async fn write_loop(w: &mut TcpWriter<'_>, link: &'static TcpShared) -> End {
        loop {
            let mut frame = link.next_tx().await;
            let sent = with_timeout(Duration::from_millis(SEND_STALL_MS), async {
                w.write_all(&encode_header(frame.len())).await?;
                w.write_all(&frame).await
            })
            .await;
            // The socket keeps its own copy until the client acknowledges it; this one goes now.
            frame.zeroize();
            match sent {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return End::Closed,
                Err(_) => return End::SendStalled,
            }
        }
    }

    /// Ends the session once the frame queue to the client has stayed full for
    /// [`SEND_STALL_MS`] in a row: the client has stopped reading, and the frames meant for it
    /// are being dropped.
    async fn queue_watch(link: &'static TcpShared) -> End {
        let mut full_ms = 0;
        loop {
            Timer::after_millis(STALL_POLL_MS).await;
            if link.tx.is_full() {
                full_ms += STALL_POLL_MS;
                if full_ms >= SEND_STALL_MS {
                    return End::QueueStalled;
                }
            } else {
                full_ms = 0;
            }
        }
    }
}
