//! The handheld's web upload page, port 80, on the network the upload window is open on (its
//! WiFi station address, or its own hotspot's with feature `handheld-hotspot`), while the window
//! is open (`handheld::ota::web_window`). The routes, the gate and the refusals are in
//! [`crate::pure::handheld_ota::web`]; this is the socket side.
//!
//! Two listener tasks and a window task run on the network thread (the only thread the TCP/IP
//! stack may be used on), spawned once; a listener takes the stack of the window's network
//! each time the window opens. The listeners accept only while the
//! window is open; the window task closes it after the OTA upload page's limits (no upload
//! progress for [`IDLE_WINDOW_S`](crate::net::ota_http::IDLE_WINDOW_S), or
//! [`OTA_LIMIT_S`](crate::net::ota_http::OTA_LIMIT_S) after it opened) and discards an undecided
//! image whose time ran out. Every connection serves one request and closes.
//!
//! Uploads are streamed into the update controller ([`crate::handheld::ota::begin`]) and end
//! staged, never installed: the reply to a good upload is `202`. Nothing a client sent is ever
//! echoed or logged.

extern crate alloc;

use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_net::tcp::TcpSocket;
use embassy_net::{IpAddress, Stack};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_io_async::Write as _;
use embermesh::ota_image::{HEADER_LEN, KeyPolicy};
use log::{info, warn};

use super::ota::{self, Upload};
use super::wifi::{self, WifiNow};
use crate::chip::flash;
use crate::net::ota_http::{
    DRAIN_S, HTTP_PORT, PROGRESS_BYTES, SOCKET_TIMEOUT_S, WindowEnd, header_deadline_s,
    split_upload, window_end,
};
use crate::pure::handheld_ota::controller::{PackageInfo, Source, State};
use crate::pure::handheld_ota::hotspot::{CloseWhy, WindowNet};
use crate::pure::handheld_ota::json::{
    self, Check, Info, Policy, Reason, Status, WifiMode, WifiState,
};
use crate::pure::handheld_ota::web::{
    Extra, FORBIDDEN, HEAD_TIMEOUT_S, LOCKED_OUT, PACKAGE_HEADER, PAGE_CSP, Route, STAGED,
    WRONG_CODE, route, upload_failure,
};
use crate::pure::http::{HeadError, MAX_HEAD, parse_head, write_response};

/// The page, gzipped (`web/handheld-update.html`, served with `Content-Encoding: gzip`: about
/// 10 KiB less flash; every browser takes it). A host test checks it unpacks to the page.
const PAGE_GZ: &[u8] = include_bytes!("../../web/handheld-update.html.gz");

const _: () = assert!(PACKAGE_HEADER as usize == HEADER_LEN);

/// TCP receive buffer of a listener.
const TCP_RX: usize = 4096;
/// TCP transmit buffer of a listener (the page goes out in several windows).
const TCP_TX: usize = 1024;
/// Listener tasks.
const LISTENERS: usize = 2;
/// The slowest upload allowed, bytes per second. The paced writer spends at least two pacing
/// gaps per 4 KiB sector (about 20 KiB/s at best), so the OTA page's 20 KiB/s floor would cut
/// every upload short.
const MIN_RATE: u32 = 4 * 1024;
/// Slack on top of an upload's time at [`MIN_RATE`] (connection, read-back and hash).
const SLACK_S: u32 = 60;
/// Headers every answer carries: no caching, no sniffing, no referrer (the code is in the
/// address's fragment, which browsers never send, but the page's own address is no one's
/// business either). No `Access-Control-Allow-*`.
const HEADERS: [(&str, &str); 3] = [
    ("Cache-Control", "no-store"),
    ("X-Content-Type-Options", "nosniff"),
    ("Referrer-Policy", "no-referrer"),
];
/// The page's headers: [`HEADERS`], its encoding and its [`PAGE_CSP`].
const PAGE_HEADERS: [(&str, &str); 5] = [
    HEADERS[0],
    HEADERS[1],
    HEADERS[2],
    ("Content-Encoding", "gzip"),
    ("Content-Security-Policy", PAGE_CSP),
];

/// The time one upload of an `image_len`-byte image may take, seconds.
const fn budget_s(image_len: u32) -> u32 {
    image_len / MIN_RATE + SLACK_S
}

/// The buffers of one listener.
struct Bufs {
    rx: &'static mut [u8],
    tx: &'static mut [u8],
    /// The request head, then the body's pieces.
    work: &'static mut [u8; MAX_HEAD],
}

/// `n` zeroed bytes from the heap for the rest of the run, or `None`.
fn leak_zeroed(n: usize) -> Option<&'static mut [u8]> {
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.resize(n, 0u8);
    Some(v.leak())
}

/// Spawns the listeners and the window task on the network thread's `spawner`. Called once, by
/// the WiFi manager. A failure is logged: the page is then missing for the run.
pub(crate) fn spawn(spawner: Spawner) {
    for _ in 0..LISTENERS {
        let bufs = (|| {
            Some(Bufs {
                rx: leak_zeroed(TCP_RX)?,
                tx: leak_zeroed(TCP_TX)?,
                work: crate::net::try_leak([0u8; MAX_HEAD])?,
            })
        })();
        let Some(bufs) = bufs else {
            warn!("ota web: no heap for a listener");
            continue;
        };
        match listener_task(bufs) {
            Ok(t) => spawner.spawn(t),
            Err(_) => warn!("ota web: cannot spawn a listener"),
        }
    }
    match window_task() {
        Ok(t) => spawner.spawn(t),
        Err(_) => warn!("ota web: cannot spawn the window task"),
    }
}

/// Whether an upload session runs (the idle limit waits for it).
fn uploading() -> bool {
    matches!(
        ota::snapshot().1,
        State::Receiving { .. } | State::Verifying
    )
}

/// Closes the window at its limits (and, after too many wrong codes, once the upload running
/// ends), and discards an undecided image whose time ran out.
#[embassy_executor::task]
async fn window_task() -> ! {
    loop {
        Timer::after_secs(1).await;
        ota::tick();
        // A window at its total of wrong codes closes once the upload it let run has ended.
        ota::close_if_pending();
        let Some((opened, last)) = ota::window_times() else {
            continue;
        };
        let now = ota::now_s();
        match window_end(
            now.saturating_sub(opened),
            now.saturating_sub(last),
            uploading(),
        ) {
            WindowEnd::Open => {}
            WindowEnd::Idle => ota::close_window(CloseWhy::Idle),
            WindowEnd::Limit => ota::close_window(CloseWhy::Limit),
        }
    }
}

/// Where the window serves while it is open with its network up: the address, and whether it
/// is the hotspot's.
fn window_at() -> Option<([u8; 4], bool)> {
    ota::window_times()?;
    let hotspot = matches!(ota::window_net()?, WindowNet::Hotspot(_));
    Some((ota::window_ip()?, hotspot))
}

/// Completes once the window is open with an address, and the stack of its network.
async fn opened() -> (([u8; 4], bool), Stack<'static>) {
    loop {
        if let Some(at) = window_at()
            && let Some(stack) = wifi::web_stack(at.1)
        {
            return (at, stack);
        }
        Timer::after_millis(500).await;
    }
}

/// Completes once the window is closed, or its address or network changed from `at`.
async fn closed(at: ([u8; 4], bool)) {
    while window_at() == Some(at) {
        Timer::after_millis(500).await;
    }
}

/// One listener: accepts while the window is open, serves one request, closes, repeats.
#[embassy_executor::task(pool_size = 2)]
async fn listener_task(bufs: Bufs) -> ! {
    let Bufs { rx, tx, work } = bufs;
    loop {
        let (at, stack) = opened().await;
        let ip = at.0;
        let mut sock = TcpSocket::new(stack, &mut *rx, &mut *tx);
        sock.set_timeout(Some(Duration::from_secs(SOCKET_TIMEOUT_S)));
        match select(sock.accept(HTTP_PORT), closed(at)).await {
            Either::First(Ok(())) => {
                serve(&mut sock, work, ip).await;
                close(&mut sock).await;
            }
            Either::First(Err(e)) => {
                warn!("ota web: accept failed: {e:?}");
                Timer::after_millis(100).await;
            }
            Either::Second(()) => {}
        }
        sock.abort();
        let _ = with_timeout(Duration::from_millis(500), sock.flush()).await;
    }
}

/// Closes gracefully: FIN, then a short drain so the peer reads the reply rather than a reset.
async fn close(sock: &mut TcpSocket<'_>) {
    sock.close();
    let mut sink = [0u8; 256];
    let _ = with_timeout(Duration::from_secs(1), async {
        while let Ok(n) = sock.read(&mut sink).await {
            if n == 0 {
                break;
            }
        }
    })
    .await;
    let _ = with_timeout(Duration::from_secs(1), sock.flush()).await;
}

/// Reads and drops up to `bytes` bytes, for [`DRAIN_S`] at most.
async fn drain(sock: &mut TcpSocket<'_>, mut bytes: usize) {
    let mut sink = [0u8; 256];
    let _ = with_timeout(Duration::from_secs(DRAIN_S), async {
        while bytes > 0 {
            let want = bytes.min(sink.len());
            match sock.read(&mut sink[..want]).await {
                Ok(0) | Err(_) => break,
                Ok(k) => bytes -= k,
            }
        }
    })
    .await;
}

/// A response: its status, content type, body and headers.
struct Reply<'a> {
    status: u16,
    ctype: &'static str,
    body: &'a [u8],
    headers: &'static [(&'static str, &'static str)],
}

const TEXT: &str = "text/plain; charset=utf-8";
const JSON: &str = "application/json";

impl<'a> Reply<'a> {
    const fn text(status: u16, body: &'a str) -> Self {
        Self {
            status,
            ctype: TEXT,
            body: body.as_bytes(),
            headers: &HEADERS,
        }
    }

    const fn json(body: &'a str) -> Self {
        Self {
            status: 200,
            ctype: JSON,
            body: body.as_bytes(),
            headers: &HEADERS,
        }
    }
}

/// Sends a response and flushes it. Every request ends in this one call (an `await` per reply
/// would put a copy of the send into the listener's state machine for each).
async fn respond(sock: &mut TcpSocket<'_>, r: Reply<'_>) {
    let Reply {
        status,
        ctype,
        body,
        headers,
    } = r;
    let mut head = [0u8; 512];
    let n = write_response(&mut head, status, ctype, body.len(), headers);
    if n == 0 {
        return;
    }
    let r = with_timeout(Duration::from_secs(SOCKET_TIMEOUT_S), async {
        sock.write_all(&head[..n]).await?;
        sock.write_all(body).await?;
        sock.flush().await
    })
    .await;
    if !matches!(r, Ok(Ok(()))) {
        warn!("ota web: response {status} not delivered");
    }
}

/// Reads the request head within [`HEAD_TIMEOUT_S`]: its length and the bytes buffered, or the
/// refusal to send.
async fn read_head(
    sock: &mut TcpSocket<'_>,
    buf: &mut [u8; MAX_HEAD],
) -> Result<(usize, usize), Option<(u16, &'static str)>> {
    let mut n = 0;
    let r = with_timeout(Duration::from_secs(HEAD_TIMEOUT_S), async {
        loop {
            match sock.read(&mut buf[n..]).await {
                Ok(0) | Err(_) => return Err(None),
                Ok(k) => n += k,
            }
            match parse_head(&buf[..n]) {
                Ok(h) => return Ok(h.head_len),
                Err(HeadError::Incomplete) if n < MAX_HEAD => {}
                Err(HeadError::Incomplete | HeadError::TooLong) => {
                    return Err(Some((431, "Request head too large")));
                }
                Err(HeadError::Malformed | HeadError::DuplicateLength) => {
                    return Err(Some((400, "Bad request")));
                }
            }
        }
    })
    .await;
    match r {
        Ok(Ok(len)) => Ok((len, n)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(Some((408, "Request timeout"))),
    }
}

/// The largest upload: the package header plus the inactive slot.
fn max_content() -> Option<u32> {
    flash::ota_slots().and_then(|s| s.inactive.len.checked_add(PACKAGE_HEADER))
}

/// The client's IPv4 address.
fn client_ip(sock: &TcpSocket<'_>) -> [u8; 4] {
    match sock.remote_endpoint().map(|e| e.addr) {
        Some(IpAddress::Ipv4(a)) => a.octets(),
        #[allow(unreachable_patterns)] // Only IPv4 is built in now.
        _ => [0; 4],
    }
}

/// Serves one request on the window's address `ip`.
async fn serve(sock: &mut TcpSocket<'_>, buf: &mut [u8; MAX_HEAD], ip: [u8; 4]) {
    let mut out = heapless::String::<320>::new();
    // Bytes of a refused upload still on the way, read away after the reply.
    let mut unread = 0;
    let reply = match read_head(sock, buf).await {
        Ok((head_len, n)) => answer(sock, buf, ip, head_len, n, &mut out, &mut unread).await,
        Err(Some((status, body))) => Some(Reply::text(status, body)),
        Err(None) => None,
    };
    let Some(reply) = reply else { return };
    respond(sock, reply).await;
    // The client may still be sending: read it away (bounded) so the reply is read.
    drain(sock, unread).await;
}

/// The reply to the request whose head is `buf[..head_len]` (`n` bytes buffered); `None` to
/// close without one. A JSON body is written to `out`; `unread` is set to the bytes of a refused
/// upload still to come.
async fn answer<'a>(
    sock: &mut TcpSocket<'_>,
    buf: &mut [u8; MAX_HEAD],
    ip: [u8; 4],
    head_len: usize,
    n: usize,
    out: &'a mut heapless::String<320>,
    unread: &mut usize,
) -> Option<Reply<'a>> {
    let decision = {
        let Ok(head) = parse_head(&buf[..n]) else {
            return None;
        };
        // Read before the window's lock: it reads the partition table.
        let max = max_content();
        let client = client_ip(sock);
        match Extra::read(&buf[..head_len]) {
            Ok(extra) => ota::route_web(client, |code| route(&head, &extra, ip, code, max)),
            Err(_) => Route::Reject {
                status: 400,
                body: "Bad request",
            },
        }
    };
    Some(match decision {
        Route::Page => Reply {
            status: 200,
            ctype: "text/html; charset=utf-8",
            body: PAGE_GZ,
            headers: &PAGE_HEADERS,
        },
        Route::Info => {
            let _ = json::write_info(out, &info());
            Reply::json(out)
        }
        Route::Status => {
            let _ = json::write_status(out, &status());
            Reply::json(out)
        }
        Route::Check { total } => match check(sock, buf, head_len, n, total).await {
            Ok(c) => {
                let _ = c.write(out);
                Reply::json(out)
            }
            Err(body) => Reply::text(400, body),
        },
        Route::Upload { content_len } => {
            let client = client_ip(sock);
            match receive(sock, buf, head_len, n, content_len, client, unread).await {
                Ok(()) => {
                    *unread = 0;
                    Reply::text(202, STAGED)
                }
                Err(r) => {
                    info!("ota web: upload refused or failed: {}", r.as_str());
                    if r == Reason::Network {
                        *unread = 0;
                    }
                    let (status, body) = upload_failure(r);
                    Reply::text(status, body)
                }
            }
        }
        Route::Reject { status, body } => {
            if decision == FORBIDDEN {
                info!("ota web: request refused (gate)");
            } else if decision == WRONG_CODE {
                info!("ota web: request refused (wrong code)");
            } else if decision == LOCKED_OUT {
                info!("ota web: request refused (address locked out)");
            }
            Reply::text(status, body)
        }
    })
}

/// `/api/info`: no password, no URL, no code.
fn info() -> Info<'static> {
    let (policy, key) = match crate::chip::ota::key_policy() {
        KeyPolicy::Release(k) => {
            let mut p = [0u8; 8];
            p.copy_from_slice(&k[..8]);
            (Policy::Release, Some(p))
        }
        KeyPolicy::DevUnsigned => (Policy::Dev, None),
    };
    let (mode, wifi) = match wifi::now_keyless() {
        WifiNow::Station { .. } => (WifiMode::Station, WifiState::Up),
        WifiNow::Joining => (WifiMode::Station, WifiState::Joining),
        WifiNow::Hotspot { .. } => (WifiMode::Hotspot, WifiState::Up),
        WifiNow::Off => (WifiMode::Station, WifiState::Off),
        WifiNow::Error(_) => (WifiMode::Station, WifiState::Error),
    };
    Info {
        board: embermesh::ota_image::BOARD_LILYGO_TDECK,
        role: crate::chip::ota::role_name(embermesh::role::RoleKind::Companion),
        version: crate::FIRMWARE_VERSION,
        policy,
        key,
        slot_max: flash::ota_slots().map_or(0, |s| s.inactive.len),
        mode,
        wifi,
    }
}

/// `/api/status`.
fn status() -> Status {
    let (_, st) = ota::snapshot();
    let (got, total) = match &st {
        State::Receiving { got, total, .. } => (*got, *total),
        State::AwaitDecision { info, .. } | State::Activated { info } => {
            (info.image_len, info.image_len)
        }
        _ => (0, 0),
    };
    let source = match &st {
        State::Receiving { src, .. } => Some(src.kind()),
        State::AwaitDecision { source, .. } => Some(source.kind()),
        _ => None,
    };
    Status {
        state: st.json(),
        got,
        total,
        reason: match st {
            State::Failed(r) => Some(r),
            _ => None,
        },
        left_s: ota::left_s(),
        source,
    }
}

/// Reads exactly `out.len()` bytes before `deadline`.
async fn read_exact(
    sock: &mut TcpSocket<'_>,
    out: &mut [u8],
    deadline: Instant,
) -> Result<(), Reason> {
    let mut got = 0;
    while got < out.len() {
        got += read_some(sock, &mut out[got..], deadline).await?;
    }
    Ok(())
}

/// Reads into `buf` within the socket timeout and before `deadline`; the bytes read.
async fn read_some(
    sock: &mut TcpSocket<'_>,
    buf: &mut [u8],
    deadline: Instant,
) -> Result<usize, Reason> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left == Duration::from_ticks(0) {
        return Err(Reason::Network);
    }
    let wait = left.min(Duration::from_secs(SOCKET_TIMEOUT_S));
    match with_timeout(wait, sock.read(buf)).await {
        Ok(Ok(k)) if k > 0 => Ok(k),
        _ => Err(Reason::Network),
    }
}

/// The answer of `/api/check`.
enum Checked {
    Ok(PackageInfo),
    Refused(Reason),
}

impl Checked {
    fn write(&self, out: &mut heapless::String<320>) -> core::fmt::Result {
        match self {
            Self::Ok(info) => json::write_check(
                out,
                &Check {
                    ok: true,
                    version: Some(&info.version),
                    trust: Some(info.trust),
                    newer: info.newer,
                    error: None,
                },
            ),
            Self::Refused(r) => json::write_check(
                out,
                &Check {
                    ok: false,
                    version: None,
                    trust: None,
                    newer: None,
                    error: Some(*r),
                },
            ),
        }
    }
}

/// `/api/check`: the 160-byte header in the body; `Err` with the text of a `400`.
async fn check(
    sock: &mut TcpSocket<'_>,
    buf: &[u8; MAX_HEAD],
    head_len: usize,
    n: usize,
    total: u32,
) -> Result<Checked, &'static str> {
    let split = split_upload(head_len, n, PACKAGE_HEADER);
    let mut raw = [0u8; HEADER_LEN];
    let first = split.header.len();
    raw[..first].copy_from_slice(&buf[split.header]);
    let deadline = Instant::now() + Duration::from_secs(u64::from(header_deadline_s(total)));
    if read_exact(sock, &mut raw[first..], deadline).await.is_err() {
        return Err("The header did not arrive");
    }
    Ok(match ota::check_header(&raw, total) {
        Ok(info) => Checked::Ok(info),
        Err(r) => Checked::Refused(r),
    })
}

/// `/upload`: receives one package into the controller (a `202` once it is staged); `unread`
/// is left at the bytes the client has still to send.
async fn receive(
    sock: &mut TcpSocket<'_>,
    buf: &mut [u8; MAX_HEAD],
    head_len: usize,
    n: usize,
    content_len: u32,
    client: [u8; 4],
    unread: &mut usize,
) -> Result<(), Reason> {
    let started = Instant::now();
    let header_deadline = started + Duration::from_secs(u64::from(header_deadline_s(content_len)));
    let split = split_upload(head_len, n, content_len);
    *unread = split.header_missing + split.remaining;
    let mut raw = [0u8; HEADER_LEN];
    let first = split.header.len();
    raw[..first].copy_from_slice(&buf[split.header.clone()]);
    let mut got = first;
    while got < HEADER_LEN {
        let k = read_some(sock, &mut raw[got..], header_deadline).await?;
        got += k;
        *unread -= k;
    }
    let mut up: Upload = ota::begin(Source::Web { client }, &raw, content_len)?;
    let image_len = content_len - PACKAGE_HEADER;
    let deadline = started + Duration::from_secs(u64::from(budget_s(image_len)));
    // The body bytes already buffered with the head.
    if !split.body.is_empty() {
        up.write(&buf[split.body]).await?;
    }
    let mut unreported: u32 = 0;
    while *unread > 0 {
        let want = (*unread).min(buf.len());
        let k = match read_some(sock, &mut buf[..want], deadline).await {
            Ok(k) => k,
            Err(r) => {
                up.abort(r);
                return Err(r);
            }
        };
        *unread -= k;
        up.write(&buf[..k]).await?;
        unreported = unreported.saturating_add(k as u32);
        if unreported >= PROGRESS_BYTES {
            unreported = 0;
            ota::window_touch();
        }
    }
    up.finish().await
}
