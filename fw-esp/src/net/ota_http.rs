//! The OTA upload page: a small HTTP/1.1 server on port 80.
//!
//! - `GET /` redirects to `/update`.
//! - `GET /update` serves a static page (about 2 KB) that names the board, the role and the
//!   firmware version, and posts the chosen `.ota` file to `/upload`. Nothing a client sent is
//!   ever echoed back.
//! - `POST /upload` takes the raw `.ota` package as the body. Refused before any body byte is
//!   read: any `Transfer-Encoding` (501), no `Content-Length` (411), a length shorter than the
//!   package header (400) or longer than the header plus the inactive slot (413), another upload
//!   in progress (409). Then the 160-byte package header must arrive within
//!   [`HEADER_TIMEOUT_S`] and is checked (`chip::ota::check_package_header`: board, role,
//!   lengths, signature) before the upload claims the server (409 if another one did first), a
//!   session begins and anything is erased. So a client that never sends a valid header holds
//!   no upload slot and blocks nobody; the body is streamed into the session, the image is read
//!   back and hashed, and only then activated. The reply is `200 OK` and the node reboots
//!   into the new image 2 s later, or `400`/`500` `FAIL: <reason>` with the session aborted
//!   (the old image stays); `503` when memory or the OTA window runs out. After an activation
//!   the server stops listening and takes no further upload until the reboot.
//!
//! Every connection is answered and closed (`Connection: close`). The request head must arrive
//! within [`HEAD_TIMEOUT_S`] (else 408); a connection silent for [`SOCKET_TIMEOUT_S`] is
//! dropped. Two listener tasks serve the port, so the page and a 409 still answer while an
//! upload runs.
//!
//! [`OTA`] holds the server's state: listening or not (always on in the OTA mode of the access
//! point roles; switched by `start ota`/`stop ota` on the observer and the uplink images), when
//! it started listening, the time of the last upload progress, whether an update was installed,
//! and the reboot request the mesh task's hooks take. The window ends ([`window_end`]) after [`IDLE_WINDOW_S`]
//! without upload progress (at least [`PROGRESS_BYTES`] written; connections, page loads and
//! joining stations do not count), and in any case [`OTA_LIMIT_S`] after it opened, whatever
//! happens. One upload may take [`upload_budget_s`] at most. The access point roles then reboot
//! to normal operation; the station roles (the observer, the uplink images) stop listening.
//!
//! The decision about a request head ([`route`]) and the page text are hardware-free and tested
//! on the host.

use crate::pure::http::{Head, Method};

/// The OTA window: with no upload progress for this long the access point roles reboot to normal
/// operation and the station roles stop listening.
pub const IDLE_WINDOW_S: u32 = 600;
/// The longest the OTA window stays open, from when it opened; nothing extends it.
pub const OTA_LIMIT_S: u32 = 20 * 60;
/// Upload progress that counts as activity: at least one flash sector of body.
pub const PROGRESS_BYTES: u32 = 4096;
/// The slowest upload rate allowed, bytes per second: an upload must finish within its image
/// length at this rate plus [`UPLOAD_SLACK_S`].
#[cfg(not(feature = "coex-spike-sta-ota"))]
pub const MIN_UPLOAD_RATE: u32 = 20 * 1024;
/// coex-spike: the companion's station upload runs next to BLE, in modem sleep (required with
/// BLE), and every 4 KiB sector erase stops the radio for tens of ms; it was measured at about
/// 8 KiB/s. 4 KiB/s gives a 1.4 MB image about 400 s, well inside [`OTA_LIMIT_S`].
#[cfg(feature = "coex-spike-sta-ota")]
pub const MIN_UPLOAD_RATE: u32 = 4 * 1024;
/// Slack on top of an upload's time at [`MIN_UPLOAD_RATE`] (connection, read-back and hash).
pub const UPLOAD_SLACK_S: u32 = 60;

/// Whether the OTA window ends, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowEnd {
    /// Still open.
    Open,
    /// No upload progress for [`IDLE_WINDOW_S`] (never while an upload runs).
    Idle,
    /// [`OTA_LIMIT_S`] since the window opened (also during an upload, which is aborted).
    Limit,
}

/// The window state `open_s` seconds after it opened and `idle_s` after the last upload
/// progress, with an upload running or not.
pub const fn window_end(open_s: u32, idle_s: u32, uploading: bool) -> WindowEnd {
    if open_s >= OTA_LIMIT_S {
        WindowEnd::Limit
    } else if !uploading && idle_s >= IDLE_WINDOW_S {
        WindowEnd::Idle
    } else {
        WindowEnd::Open
    }
}

/// How long a refused upload's remaining body is read and dropped after the reply, at most, so
/// the client reads the reply instead of a reset.
pub const DRAIN_S: u64 = 10;

/// Where the parts of an upload are in the first buffer (see [`split_upload`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadSplit {
    /// The package header bytes already in the buffer.
    pub header: core::ops::Range<usize>,
    /// Header bytes still to read.
    pub header_missing: usize,
    /// The image bytes already in the buffer (after the header).
    pub body: core::ops::Range<usize>,
    /// Image bytes still to read after those.
    pub remaining: usize,
}

/// Splits the first `n` buffered bytes of an upload whose head took `head_len` bytes and whose
/// body is `content_len` bytes: the header's part, the image's part, and what is still to read.
/// Bytes past `content_len` (junk pipelined after the body) are in neither range. A body shorter
/// than the header (refused before, by [`route`]) leaves the header incomplete and nothing else.
pub fn split_upload(head_len: usize, n: usize, content_len: u32) -> UploadSplit {
    let total = content_len as usize;
    let have = n.saturating_sub(head_len).min(total);
    let in_header = have.min(PACKAGE_HEADER as usize);
    let header = head_len..head_len + in_header;
    let body = header.end..head_len + have;
    UploadSplit {
        header_missing: (PACKAGE_HEADER as usize).min(total) - in_header,
        remaining: total.saturating_sub(PACKAGE_HEADER as usize) - body.len(),
        header,
        body,
    }
}

/// The time one upload of an `image_len`-byte image may take, seconds.
pub const fn upload_budget_s(image_len: u32) -> u32 {
    image_len / MIN_UPLOAD_RATE + UPLOAD_SLACK_S
}
/// A connection that sends nothing for this long is dropped.
pub const SOCKET_TIMEOUT_S: u64 = 15;
/// The request head must be complete within this long after the connection opened (one
/// deadline for the whole head, not per read).
pub const HEAD_TIMEOUT_S: u64 = 10;
/// The 160-byte package header must be complete within this long after the head: one deadline
/// for all of it, not per read, and much shorter than the upload's budget, so a client that
/// trickles bytes cannot hold an upload slot.
pub const HEADER_TIMEOUT_S: u32 = 10;

/// The deadline of the package-header read, seconds after the head: [`HEADER_TIMEOUT_S`], or
/// the upload's whole budget for `content_len` if that were shorter.
pub const fn header_deadline_s(content_len: u32) -> u32 {
    let budget = upload_budget_s(content_len);
    if budget < HEADER_TIMEOUT_S {
        budget
    } else {
        HEADER_TIMEOUT_S
    }
}
/// The delay between the `200 OK` of a good upload and the reboot into the new image.
pub const REBOOT_DELAY_MS: u64 = 2_000;
/// The listening TCP port.
pub const HTTP_PORT: u16 = 80;
/// Bytes of the package header in front of the image (`embermesh::ota_image::HEADER_LEN`).
pub const PACKAGE_HEADER: u32 = 160;

/// What to do with a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// `302` to `/update`.
    Redirect,
    /// `200` with the upload page.
    Page,
    /// Take an upload of `content_len` bytes (header and image).
    Upload {
        /// The request's `Content-Length`.
        content_len: u32,
    },
    /// Answer `status` with the plain-text `body` and close.
    Reject {
        /// The HTTP status.
        status: u16,
        /// The response body.
        body: &'static str,
    },
}

const fn reject(status: u16, body: &'static str) -> Route {
    Route::Reject { status, body }
}

/// The request target without its query string.
fn path_only(path: &str) -> &str {
    path.split_once('?').map_or(path, |(p, _)| p)
}

/// Routes a parsed request head. `max_content` is the largest acceptable upload (the package
/// header plus the inactive slot), `None` without an OTA layout; `busy` says an upload is in
/// progress. Checks run in this order: transfer codings, the path and method, the length, then
/// `busy`.
pub fn route(head: &Head<'_>, max_content: Option<u32>, busy: bool) -> Route {
    if head.transfer_encoding || head.chunked {
        return reject(501, "FAIL: Transfer-Encoding is not supported");
    }
    match (head.method, path_only(head.path)) {
        (Method::Get, "/") => Route::Redirect,
        (Method::Get, "/update") => Route::Page,
        (Method::Post, "/upload") => {
            let Some(len) = head.content_length else {
                return reject(411, "FAIL: Content-Length required");
            };
            let Some(max) = max_content else {
                return reject(503, "FAIL: no OTA partition layout");
            };
            if len < PACKAGE_HEADER {
                reject(400, "FAIL: shorter than the package header")
            } else if len > max {
                reject(413, "FAIL: package too large")
            } else if busy {
                reject(409, "FAIL: another upload is in progress")
            } else {
                Route::Upload { content_len: len }
            }
        }
        (_, "/" | "/update" | "/upload") => reject(405, "Method not allowed"),
        _ => reject(404, "Not found"),
    }
}

/// The upload page before the board name.
pub const PAGE_A: &str = "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>EmberMesh OTA</title><style>\
body{font-family:sans-serif;max-width:32em;margin:2em auto;padding:0 1em;color:#222}\
h1{font-size:1.4em}td{padding:.2em 1em .2em 0}\
button{font-size:1em;padding:.5em 1.5em;margin-top:1em}\
#s{margin-top:1em;white-space:pre-wrap;font-family:monospace}\
</style></head><body><h1>EmberMesh firmware update</h1><table>\
<tr><td>Board</td><td>";
/// Between the board name and the role.
pub const PAGE_B: &str = "</td></tr><tr><td>Role</td><td>";
/// Between the role and the firmware version.
pub const PAGE_C: &str = "</td></tr><tr><td>Running</td><td>";
/// After the firmware version.
pub const PAGE_D: &str = "</td></tr></table>\
<p>Choose the <code>.ota</code> file for this board and role. The node checks it, writes it \
to its spare slot and restarts into it. Keep this page open until it reports the result.</p>\
<input type=\"file\" id=\"f\" accept=\".ota\"><br><button id=\"b\">Upload</button>\
<div id=\"s\"></div><script>\n\
var b=document.getElementById('b'),s=document.getElementById('s');\n\
b.onclick=function(){var f=document.getElementById('f').files[0];\n\
if(!f){s.textContent='Choose a file first.';return;}\n\
b.disabled=true;s.textContent='Uploading '+f.size+' bytes...';\n\
fetch('/upload',{method:'POST',body:f}).then(function(r){return r.text().then(function(t){\n\
s.textContent=(r.ok?'Done: ':'Error '+r.status+': ')+t+(r.ok?'\\nThe node is restarting.':'');\n\
if(!r.ok)b.disabled=false;});}).catch(function(e){s.textContent='Upload failed: '+e;\
b.disabled=false;});};\n</script></body></html>\n";

/// Whether `s` can go into the page as it is: the build-time names only ever hold letters,
/// digits, `-`, `_`, `.` and spaces, so nothing needs escaping. A name outside that set is
/// left out of the page.
pub fn page_safe(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b' '))
}

/// The page pieces in order for `board`, `role` and `version` (each left out unless
/// [`page_safe`]).
pub fn page<'a>(board: &'a str, role: &'a str, version: &'a str) -> [&'a str; 7] {
    let f = |s: &'a str| if page_safe(s) { s } else { "?" };
    [
        PAGE_A,
        f(board),
        PAGE_B,
        f(role),
        PAGE_C,
        f(version),
        PAGE_D,
    ]
}

#[cfg(target_os = "none")]
pub use hw::{OTA, OtaCtl, PageNames, spawn_ota_http};

#[cfg(target_os = "none")]
mod hw {
    #[cfg(any(not(feature = "wifi-station"), feature = "ota-rx"))]
    extern crate alloc;

    #[cfg(any(not(feature = "wifi-station"), feature = "ota-rx"))]
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use em_app::MESH;
    use embassy_executor::Spawner;
    use embassy_futures::select::{Either, select};
    use embassy_net::tcp::TcpSocket;
    use embassy_time::{Duration, Instant, Timer, with_timeout};
    use embedded_io_async::Write as _;
    use embermesh::ota_image::{HEADER_LEN, HeaderError};
    use embermesh::role::MeshEvent;
    use log::{info, warn};
    #[cfg(all(feature = "wifi-station", not(feature = "ota-rx")))]
    use static_cell::ConstStaticCell;

    use super::{
        DRAIN_S, HEAD_TIMEOUT_S, HTTP_PORT, IDLE_WINDOW_S, OTA_LIMIT_S, PACKAGE_HEADER,
        PROGRESS_BYTES, REBOOT_DELAY_MS, Route, SOCKET_TIMEOUT_S, WindowEnd, header_deadline_s,
        page, route, split_upload, upload_budget_s, window_end,
    };
    use crate::chip::flash;
    use crate::chip::ota::{self, OtaError, OtaSession};
    use crate::net::{NetStack, StartError};
    use crate::pure::http::{HeadError, MAX_HEAD, parse_head, write_response};

    const _: () = assert!(PACKAGE_HEADER as usize == HEADER_LEN);

    /// TCP receive buffer of a listener.
    #[cfg(not(feature = "ota-rx"))]
    const TCP_RX: usize = 4096;
    /// Bench feature `ota-rx`: EM_OTA_RX_KIB KiB at build time (default 16, 4 to 64), from the
    /// heap (see [`listener_bufs`]).
    #[cfg(feature = "ota-rx")]
    const TCP_RX: usize =
        1024 * crate::pure::build_num::env_num(option_env!("EM_OTA_RX_KIB"), 16, 4, 64) as usize;
    /// TCP transmit buffer of a listener (the page goes out in two windows).
    const TCP_TX: usize = 1024;
    /// Time for the log to reach the console before a reboot the server asks for.
    const LOG_SETTLE_MS: u64 = 300;
    /// Listener tasks.
    const LISTENERS: usize = 2;

    /// The upload server's state (see the module docs).
    #[derive(Debug)]
    pub struct OtaCtl {
        enabled: AtomicBool,
        spawned: AtomicBool,
        reboot: AtomicBool,
        /// An update was activated: no further upload, no new window, until the reboot.
        done: AtomicBool,
        /// Seconds since boot when the window opened.
        opened: AtomicU32,
        /// Seconds since boot of the last upload progress (or the opening).
        last: AtomicU32,
    }

    /// The upload server's state.
    pub static OTA: OtaCtl = OtaCtl {
        enabled: AtomicBool::new(false),
        spawned: AtomicBool::new(false),
        reboot: AtomicBool::new(false),
        done: AtomicBool::new(false),
        opened: AtomicU32::new(0),
        last: AtomicU32::new(0),
    };

    /// An upload holds the session.
    static UPLOADING: AtomicBool = AtomicBool::new(false);

    fn now_secs() -> u32 {
        u32::try_from(Instant::now().as_secs()).unwrap_or(u32::MAX)
    }

    impl OtaCtl {
        /// Opens the window: starts listening (if the listeners run), and starts both the time
        /// limit and the idle window. Nothing after an installed update.
        pub fn enable(&self) {
            if self.is_done() {
                return;
            }
            let now = now_secs();
            self.opened.store(now, Ordering::Relaxed);
            self.last.store(now, Ordering::Relaxed);
            self.enabled.store(true, Ordering::Release);
        }

        /// Whether an update was installed in this run (the node is about to reboot into it).
        pub fn is_done(&self) -> bool {
            self.done.load(Ordering::Acquire)
        }

        /// Records an installed update and stops listening.
        fn mark_done(&self) {
            self.done.store(true, Ordering::Release);
            self.disable();
        }

        /// Seconds since the window opened.
        fn open_secs(&self) -> u32 {
            now_secs().saturating_sub(self.opened.load(Ordering::Relaxed))
        }

        /// Stops listening; an upload in progress is aborted at its next chunk.
        pub fn disable(&self) {
            self.enabled.store(false, Ordering::Release);
        }

        /// Whether the server listens.
        pub fn is_enabled(&self) -> bool {
            self.enabled.load(Ordering::Acquire)
        }

        /// Whether an upload runs. It ends within its own time limit, whatever the client does.
        pub fn is_uploading(&self) -> bool {
            UPLOADING.load(Ordering::Acquire)
        }

        /// Whether the listener tasks run (they were spawned).
        pub fn is_running(&self) -> bool {
            self.spawned.load(Ordering::Acquire)
        }

        /// Records upload progress: the idle window starts over (the time limit does not).
        fn touch(&self) {
            self.last.store(now_secs(), Ordering::Relaxed);
        }

        /// Seconds since the last upload progress.
        fn idle_secs(&self) -> u32 {
            now_secs().saturating_sub(self.last.load(Ordering::Relaxed))
        }

        /// Asks the mesh task for a normal reboot (after a good upload, or the idle window of
        /// the access point roles) and wakes it.
        pub fn request_reboot(&self) {
            self.reboot.store(true, Ordering::Release);
            MESH.raise(MeshEvent::TIMER);
        }

        /// The reboot request, taken once.
        pub fn take_reboot(&self) -> bool {
            self.reboot.swap(false, Ordering::AcqRel)
        }
    }

    /// The names the upload page shows: the board and role a package must carry.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PageNames {
        /// The board as `cargo xtask` names it.
        pub board: &'static str,
        /// The role as `cargo xtask` names it.
        pub role: &'static str,
    }

    /// `n` zeroed bytes from the heap for the rest of the run, or `None` when the heap cannot
    /// give them (never a panic).
    #[cfg(any(not(feature = "wifi-station"), feature = "ota-rx"))]
    fn try_leak_zeroed(n: usize) -> Option<&'static mut [u8]> {
        let mut v: Vec<u8> = Vec::new();
        v.try_reserve_exact(n).ok()?;
        v.resize(n, 0);
        Some(v.leak())
    }

    /// The buffers of one listener.
    struct ListenerBufs {
        rx: &'static mut [u8],
        tx: &'static mut [u8],
    }

    /// The listeners' buffers. The station roles keep them in `.bss` (their heap is for TLS); the
    /// access point roles take them from the heap when the OTA mode starts, so a normal boot
    /// (BLE on the companion) does not pay for them. With the bench feature `ota-rx` every role
    /// takes them from the heap at start-up (the coex spike's first heap region is PSRAM).
    #[cfg(all(feature = "wifi-station", not(feature = "ota-rx")))]
    fn listener_bufs() -> Option<[ListenerBufs; LISTENERS]> {
        static RX: ConstStaticCell<[[u8; TCP_RX]; LISTENERS]> =
            ConstStaticCell::new([[0; TCP_RX]; LISTENERS]);
        static TX: ConstStaticCell<[[u8; TCP_TX]; LISTENERS]> =
            ConstStaticCell::new([[0; TCP_TX]; LISTENERS]);
        let [rx0, rx1] = RX.try_take()?;
        let [tx0, tx1] = TX.try_take()?;
        Some([
            ListenerBufs { rx: rx0, tx: tx0 },
            ListenerBufs { rx: rx1, tx: tx1 },
        ])
    }

    /// See the `wifi` variant.
    #[cfg(any(not(feature = "wifi-station"), feature = "ota-rx"))]
    fn listener_bufs() -> Option<[ListenerBufs; LISTENERS]> {
        static TAKEN: AtomicBool = AtomicBool::new(false);
        if TAKEN.swap(true, Ordering::AcqRel) {
            return None;
        }
        let one = || {
            Some(ListenerBufs {
                rx: try_leak_zeroed(TCP_RX)?,
                tx: try_leak_zeroed(TCP_TX)?,
            })
        };
        Some([one()?, one()?])
    }

    /// Spawns the two listener tasks on `stack` and the idle-window task. `reboot_when_idle`:
    /// the access point roles reboot when the window ends; the station roles stop listening.
    /// The listeners accept connections only while [`OTA`] is enabled.
    ///
    /// # Errors
    ///
    /// [`StartError::Spawn`] on a second call, or when the heap cannot hold the buffers.
    pub fn spawn_ota_http(
        spawner: Spawner,
        stack: NetStack,
        reboot_when_idle: bool,
        names: PageNames,
    ) -> Result<(), StartError> {
        let bufs = listener_bufs().ok_or(StartError::NoMemory)?;
        for b in bufs {
            spawner.spawn(http_task(stack, b, names).map_err(|_| StartError::Spawn)?);
        }
        spawner.spawn(idle_task(reboot_when_idle).map_err(|_| StartError::Spawn)?);
        OTA.spawned.store(true, Ordering::Release);
        #[cfg(feature = "ota-rx")]
        info!("ota http: TCP receive buffers {TCP_RX} bytes per listener");
        info!(
            "ota http: listening on port {HTTP_PORT} while enabled, idle window {IDLE_WINDOW_S} s, \
             limit {OTA_LIMIT_S} s"
        );
        Ok(())
    }

    /// Ends the OTA window ([`window_end`]): idle, or at the time limit.
    #[embassy_executor::task]
    async fn idle_task(reboot_when_idle: bool) -> ! {
        loop {
            Timer::after_secs(5).await;
            if !OTA.is_enabled() {
                continue;
            }
            let end = window_end(
                OTA.open_secs(),
                OTA.idle_secs(),
                UPLOADING.load(Ordering::Acquire),
            );
            match end {
                WindowEnd::Open => continue,
                WindowEnd::Idle => info!("ota: no upload progress for {IDLE_WINDOW_S} s"),
                WindowEnd::Limit => info!("ota: the {OTA_LIMIT_S} s limit is reached"),
            }
            // An upload still running sees the window closed and aborts.
            OTA.disable();
            if reboot_when_idle {
                info!("ota: rebooting to normal operation");
                Timer::after_millis(LOG_SETTLE_MS).await;
                OTA.request_reboot();
            } else {
                info!("ota: upload page closed");
            }
        }
    }

    /// Completes once [`OTA`] is disabled (polled; the change is rare).
    async fn disabled() {
        while OTA.is_enabled() {
            Timer::after_millis(500).await;
        }
    }

    /// Completes once [`OTA`] is enabled.
    async fn enabled() {
        while !OTA.is_enabled() {
            Timer::after_millis(500).await;
        }
    }

    /// One listener: accepts, serves one request, closes, repeats.
    #[embassy_executor::task(pool_size = 2)]
    async fn http_task(stack: NetStack, bufs: ListenerBufs, names: PageNames) -> ! {
        loop {
            enabled().await;
            let mut sock = TcpSocket::new(stack, &mut *bufs.rx, &mut *bufs.tx);
            sock.set_timeout(Some(Duration::from_secs(SOCKET_TIMEOUT_S)));
            match select(sock.accept(HTTP_PORT), disabled()).await {
                Either::First(Ok(())) => {
                    let reboot = serve(&mut sock, names).await;
                    close(&mut sock).await;
                    if reboot {
                        Timer::after_millis(REBOOT_DELAY_MS).await;
                        info!("ota: rebooting");
                        Timer::after_millis(LOG_SETTLE_MS).await;
                        OTA.request_reboot();
                    }
                }
                Either::First(Err(e)) => {
                    warn!("ota http: accept failed: {e:?}");
                    Timer::after_millis(100).await;
                }
                Either::Second(()) => {}
            }
            sock.abort();
            let _ = with_timeout(Duration::from_millis(500), sock.flush()).await;
        }
    }

    /// Closes gracefully: FIN, then a short drain so the peer reads the reply rather than a
    /// reset for the bytes it is still sending.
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

    /// Sends a response with `body` (in pieces) and flushes it.
    async fn respond(
        sock: &mut TcpSocket<'_>,
        status: u16,
        ctype: &str,
        extra: &[(&str, &str)],
        body: &[&str],
    ) {
        let len = body.iter().map(|p| p.len()).sum();
        let mut head = [0u8; 256];
        let n = write_response(&mut head, status, ctype, len, extra);
        if n == 0 {
            return;
        }
        let r = with_timeout(Duration::from_secs(SOCKET_TIMEOUT_S), async {
            sock.write_all(&head[..n]).await?;
            for p in body {
                sock.write_all(p.as_bytes()).await?;
            }
            sock.flush().await
        })
        .await;
        if !matches!(r, Ok(Ok(()))) {
            warn!("ota http: response {status} not delivered");
        }
    }

    async fn reply_text(sock: &mut TcpSocket<'_>, status: u16, body: &str) {
        respond(sock, status, "text/plain; charset=utf-8", &[], &[body]).await;
    }

    /// Why reading the head stopped.
    enum HeadEnd {
        /// A complete, well-formed head of this many bytes in `n` buffered.
        Done(usize),
        /// Refuse with this status and body.
        Refuse(u16, &'static str),
        /// The peer went away.
        Gone,
    }

    /// Reads until the head parses, fails, or the head timeout passes.
    async fn read_head(sock: &mut TcpSocket<'_>, buf: &mut [u8; MAX_HEAD]) -> (HeadEnd, usize) {
        let mut n = 0;
        let r = with_timeout(Duration::from_secs(HEAD_TIMEOUT_S), async {
            loop {
                match sock.read(&mut buf[n..]).await {
                    Ok(0) | Err(_) => return HeadEnd::Gone,
                    Ok(k) => n += k,
                }
                match parse_head(&buf[..n]) {
                    Ok(h) => return HeadEnd::Done(h.head_len),
                    Err(HeadError::Incomplete) if n < MAX_HEAD => {}
                    Err(HeadError::Incomplete | HeadError::TooLong) => {
                        return HeadEnd::Refuse(431, "Request head too large");
                    }
                    Err(HeadError::Malformed) => return HeadEnd::Refuse(400, "Bad request"),
                    Err(HeadError::DuplicateLength) => {
                        return HeadEnd::Refuse(400, "FAIL: duplicate Content-Length");
                    }
                }
            }
        })
        .await;
        match r {
            Ok(end) => (end, n),
            Err(_) => (HeadEnd::Refuse(408, "Request timeout"), n),
        }
    }

    /// The largest upload: the package header plus the inactive slot.
    fn max_content() -> Option<u32> {
        flash::ota_slots().and_then(|s| s.inactive.len.checked_add(PACKAGE_HEADER))
    }

    /// Serves one request; true after a good upload (the caller reboots).
    async fn serve(sock: &mut TcpSocket<'_>, names: PageNames) -> bool {
        let mut buf = [0u8; MAX_HEAD];
        let (end, n) = read_head(sock, &mut buf).await;
        let head_len = match end {
            HeadEnd::Done(len) => len,
            HeadEnd::Refuse(status, body) => {
                reply_text(sock, status, body).await;
                return false;
            }
            HeadEnd::Gone => return false,
        };
        let decision = match parse_head(&buf[..n]) {
            Ok(h) => route(&h, max_content(), UPLOADING.load(Ordering::Acquire)),
            Err(_) => return false,
        };
        match decision {
            Route::Redirect => {
                respond(sock, 302, "text/plain", &[("Location", "/update")], &[]).await;
                false
            }
            Route::Page => {
                let parts = page(names.board, names.role, crate::FIRMWARE_VERSION);
                respond(
                    sock,
                    200,
                    "text/html; charset=utf-8",
                    &[("Cache-Control", "no-store")],
                    &parts,
                )
                .await;
                false
            }
            Route::Reject { status, body } => {
                reply_text(sock, status, body).await;
                false
            }
            Route::Upload { .. } if OTA.is_done() || !OTA.is_enabled() => {
                reply_text(
                    sock,
                    503,
                    "FAIL: no uploads now (update installed or OTA closed)",
                )
                .await;
                false
            }
            Route::Upload { content_len } => {
                // `upload` claims the server (`UPLOADING`) only once the package header has
                // passed its check, and gives it back however it ends.
                let mut unread = 0;
                let r = upload(sock, &mut buf, head_len, n, content_len, &mut unread).await;
                match r {
                    Ok(()) => {
                        reply_text(sock, 200, "OK").await;
                        true
                    }
                    Err(f @ Fail::Activate(_)) => {
                        // The old image stays selected; no update can follow in this run.
                        let (status, reason) = f.status_and_reason();
                        warn!("ota: activation failed: {reason}; rebooting");
                        reply_text(sock, status, "FAIL: activation failed, rebooting").await;
                        true
                    }
                    Err(f) => {
                        let (status, reason) = f.status_and_reason();
                        warn!("ota: upload failed: {reason}");
                        let mut body = heapless::String::<96>::new();
                        let _ =
                            core::fmt::Write::write_fmt(&mut body, format_args!("FAIL: {reason}"));
                        reply_text(sock, status, &body).await;
                        // The client may still be sending the body: read it away (bounded) so
                        // the reply is not lost to a reset when the socket closes.
                        if matches!(f, Fail::Ota(_)) {
                            drain(sock, unread).await;
                        }
                        false
                    }
                }
            }
        }
    }

    /// Why an upload failed.
    #[derive(Clone, Copy, Debug)]
    enum Fail {
        Ota(OtaError),
        Timeout,
        Closed,
        Stopped,
        TooSlow,
        /// The activation failed: no further update this run (the node reboots).
        Activate(OtaError),
    }

    impl From<OtaError> for Fail {
        fn from(e: OtaError) -> Self {
            Self::Ota(e)
        }
    }

    /// The reason text of `OtaError` (fixed strings only).
    struct Reason(Fail);

    impl core::fmt::Display for Reason {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            match self.0 {
                Fail::Ota(e) | Fail::Activate(e) => write!(f, "{e}"),
                Fail::Timeout => f.write_str("timeout"),
                Fail::Closed => f.write_str("connection closed before the end of the body"),
                Fail::Stopped => f.write_str("OTA stopped"),
                Fail::TooSlow => f.write_str("upload too slow"),
            }
        }
    }

    impl Fail {
        /// The status for the reply, and the reason.
        fn status_and_reason(self) -> (u16, Reason) {
            let status = match self {
                Fail::Ota(OtaError::NoOtaLayout | OtaError::Flash(_) | OtaError::Updater)
                | Fail::Activate(_) => 500,
                Fail::Ota(OtaError::Busy) => 409,
                Fail::Ota(OtaError::TooLarge | OtaError::Header(HeaderError::TooLarge)) => 413,
                Fail::Timeout | Fail::TooSlow => 408,
                // Temporary: the buffer, the running image's confirmation, the window.
                Fail::Ota(OtaError::NoBuffer | OtaError::Unconfirmed) | Fail::Stopped => 503,
                Fail::Ota(_) | Fail::Closed => 400,
            };
            (status, Reason(self))
        }
    }

    /// The claim on the server for one upload past its header check: at most one at a time.
    /// Dropping it (however the upload ends) gives the server back.
    struct UploadClaim;

    impl UploadClaim {
        /// Claims the server, or `None` while another upload holds it.
        fn take() -> Option<Self> {
            (!UPLOADING.swap(true, Ordering::AcqRel)).then_some(Self)
        }
    }

    impl Drop for UploadClaim {
        fn drop(&mut self) {
            UPLOADING.store(false, Ordering::Release);
        }
    }

    /// Reads into `buf` within the socket timeout and before `deadline`; the bytes read.
    async fn read_some(
        sock: &mut TcpSocket<'_>,
        buf: &mut [u8],
        deadline: Instant,
    ) -> Result<usize, Fail> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left == Duration::from_ticks(0) {
            return Err(Fail::TooSlow);
        }
        let wait = left.min(Duration::from_secs(SOCKET_TIMEOUT_S));
        match with_timeout(wait, sock.read(buf)).await {
            Err(_) if Instant::now() >= deadline => Err(Fail::TooSlow),
            Err(_) => Err(Fail::Timeout),
            Ok(Ok(0) | Err(_)) => Err(Fail::Closed),
            Ok(Ok(k)) => Ok(k),
        }
    }

    /// Bench feature `ota-erase-ahead`: the pause between two sectors erased ahead, ms
    /// (EM_OTA_ERASE_GAP_MS at build time, default 5; 0 is a plain yield).
    #[cfg(feature = "ota-erase-ahead")]
    const ERASE_GAP_MS: u64 =
        crate::pure::build_num::env_num(option_env!("EM_OTA_ERASE_GAP_MS"), 5, 0, 1000) as u64;

    /// Bench feature `ota-erase-ahead`: once the image prefix has passed its check (never
    /// before), erases the rest of the image's sectors, once per upload. Ends early when the
    /// window closes or the upload's deadline passes.
    #[cfg(feature = "ota-erase-ahead")]
    async fn erase_ahead(
        session: &mut OtaSession,
        done: &mut bool,
        deadline: Instant,
    ) -> Result<(), Fail> {
        use embassy_futures::select::{Either3, select3};
        if *done || !session.prefix_checked() {
            return Ok(());
        }
        *done = true;
        let t0 = Instant::now();
        let erase = session.erase_ahead(Duration::from_millis(ERASE_GAP_MS));
        match select3(erase, disabled(), Timer::at(deadline)).await {
            Either3::First(r) => {
                let n = r?;
                info!(
                    "ota: erased {n} sectors ahead in {} ms (gap {ERASE_GAP_MS} ms)",
                    t0.elapsed().as_millis()
                );
                Ok(())
            }
            Either3::Second(()) => Err(Fail::Stopped),
            Either3::Third(()) => Err(Fail::TooSlow),
        }
    }

    /// Bench feature `ota-timing`: the upload's timing log.
    #[cfg(feature = "ota-timing")]
    mod probe {
        use embassy_time::{Duration, Instant};
        use esp_alloc::{HEAP, MemoryCapability};
        use log::info;

        use crate::chip::ota::timing;

        /// A line every this many image bytes.
        const REPORT_EVERY: u32 = 64 * 1024;
        /// A socket read that waited longer is logged at once.
        const SLOW_READ_MS: u64 = 500;

        /// The timing of one upload's body. Logs a summary when dropped, so every way out of
        /// the upload ends with one.
        pub(super) struct Probe {
            started: Instant,
            image_len: u32,
            /// Image bytes written so far.
            offset: u32,
            /// The next offset that gets a line.
            next: u32,
            reads: u32,
            wait_us: u64,
            wait_max_us: u64,
        }

        impl Probe {
            pub(super) fn new(started: Instant, image_len: u32) -> Self {
                Self {
                    started,
                    image_len,
                    offset: 0,
                    next: REPORT_EVERY,
                    reads: 0,
                    wait_us: 0,
                    wait_max_us: 0,
                }
            }

            /// One socket read (successful or not) that waited `waited`, at image offset
            /// `offset` (before its bytes).
            pub(super) fn read(&mut self, waited: Duration, offset: u32) {
                let us = waited.as_micros();
                self.reads = self.reads.saturating_add(1);
                self.wait_us = self.wait_us.saturating_add(us);
                self.wait_max_us = self.wait_max_us.max(us);
                self.offset = offset;
                if waited.as_millis() > SLOW_READ_MS {
                    #[cfg(feature = "wifi-link-stats")]
                    crate::net::wifi::PROBE_NOW.signal(());
                    info!(
                        "ota timing: socket read waited {} ms at offset {offset}, {} ms in",
                        waited.as_millis(),
                        self.started.elapsed().as_millis()
                    );
                }
            }

            /// The image offset after a write: a line each [`REPORT_EVERY`] bytes.
            pub(super) fn at(&mut self, offset: u32) {
                self.offset = offset;
                if offset >= self.next {
                    self.next = (offset / REPORT_EVERY + 1).saturating_mul(REPORT_EVERY);
                    self.log("progress");
                }
            }

            /// Logs the totals so far.
            pub(super) fn log(&self, what: &str) {
                let f = timing::snapshot();
                info!(
                    "ota timing [{what}]: offset {} of {} at {} ms; reads {} wait {} ms max {} ms; erases {} total {} ms max {} ms; programs {} total {} ms max {} ms; heap free internal {} all {}",
                    self.offset,
                    self.image_len,
                    self.started.elapsed().as_millis(),
                    self.reads,
                    self.wait_us / 1000,
                    self.wait_max_us / 1000,
                    f.erases,
                    f.erase_us / 1000,
                    f.erase_max_us / 1000,
                    f.programs,
                    f.program_us / 1000,
                    f.program_max_us / 1000,
                    HEAP.free_caps(MemoryCapability::Internal.into()),
                    HEAP.free(),
                );
            }
        }

        impl Drop for Probe {
            fn drop(&mut self) {
                self.log("end");
            }
        }
    }

    /// Takes one upload: `buf[head_len..n]` holds the first body bytes already read, and the
    /// body is `content_len` bytes in all. Nothing past `content_len` is read. The package header
    /// must arrive within [`header_deadline_s`]; once it has passed its check the upload claims
    /// the server ([`UploadClaim`], else 409), and the whole upload must finish within
    /// [`upload_budget_s`]. The window closing aborts it.
    async fn upload(
        sock: &mut TcpSocket<'_>,
        buf: &mut [u8; MAX_HEAD],
        head_len: usize,
        n: usize,
        content_len: u32,
        unread: &mut usize,
    ) -> Result<(), Fail> {
        let started = Instant::now();
        // The header has its own short deadline: a slow or silent client must not keep the
        // request alive for the whole budget of the length it declared.
        let header_deadline =
            started + Duration::from_secs(u64::from(header_deadline_s(content_len)));
        let split = split_upload(head_len, n, content_len);
        *unread = split.header_missing + split.remaining;
        // The package header.
        let mut raw = [0u8; HEADER_LEN];
        let first = split.header.len();
        raw[..first].copy_from_slice(&buf[split.header.clone()]);
        let mut got = first;
        while got < HEADER_LEN {
            let k = read_some(sock, &mut raw[got..], header_deadline).await?;
            got += k;
            *unread -= k;
        }
        let h = ota::check_package_header(&raw, content_len)?;
        // Only a request with a valid, signed header holds the server; the slot writer's own
        // session guard stays behind it.
        let _claim = UploadClaim::take().ok_or(Fail::Ota(OtaError::Busy))?;
        let deadline = started + Duration::from_secs(u64::from(upload_budget_s(h.image_len)));
        info!("ota: upload of {} image bytes accepted", h.image_len);
        // Small: the sector buffer is the slot writer's static one (busy: 503).
        let mut session = OtaSession::begin(h.image_len)?;
        // Bench feature `ota-timing`: logs the upload's timing until it ends, however it ends.
        #[cfg(feature = "ota-timing")]
        let mut probe = probe::Probe::new(started, h.image_len);
        #[cfg(feature = "ota-erase-ahead")]
        let mut erased_ahead = false;
        // The rest of the body: the bytes left in the buffer first.
        let mut unreported: u32 = 0;
        if !split.body.is_empty() {
            session.write(&buf[split.body])?;
        }
        while *unread > 0 {
            if !OTA.is_enabled() {
                return Err(Fail::Stopped);
            }
            #[cfg(feature = "ota-erase-ahead")]
            erase_ahead(&mut session, &mut erased_ahead, deadline).await?;
            let want = (*unread).min(buf.len());
            #[cfg(feature = "ota-timing")]
            let t0 = Instant::now();
            let r = read_some(sock, &mut buf[..want], deadline).await;
            #[cfg(feature = "ota-timing")]
            probe.read(t0.elapsed(), session.received());
            let k = r?;
            *unread -= k;
            session.write(&buf[..k])?;
            #[cfg(feature = "ota-timing")]
            probe.at(session.received());
            // A sector's worth of body is progress: the idle window starts over.
            unreported = unreported.saturating_add(k as u32);
            if unreported >= PROGRESS_BYTES {
                unreported = 0;
                OTA.touch();
            }
        }
        #[cfg(feature = "ota-timing")]
        probe.log("body done");
        // The read-back and hash (yields per sector).
        let verified = session.finish(&h.image_sha256).await?;
        if !OTA.is_enabled() {
            // The window closed while hashing: the verified image is dropped, not activated.
            return Err(Fail::Stopped);
        }
        // The slot writer takes no further session in this run, whatever the outcome; the
        // server stops listening as well.
        let activated = ota::activate(verified);
        OTA.mark_done();
        activated.map_err(Fail::Activate)?;
        // WARN so that the `warn-logs` images record it: the node reboots into a new image.
        warn!("ota: upload complete and activated");
        Ok(())
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use std::string::String;

    use super::*;
    use crate::pure::http::parse_head;

    const MAX: Option<u32> = Some(PACKAGE_HEADER + 0x1B_C000);

    fn r(req: &str, max: Option<u32>, busy: bool) -> Route {
        let h = parse_head(req.as_bytes()).expect("valid head");
        route(&h, max, busy)
    }

    fn status(route: Route) -> u16 {
        match route {
            Route::Reject { status, .. } => status,
            Route::Redirect => 302,
            Route::Page | Route::Upload { .. } => 200,
        }
    }

    #[test]
    fn pages() {
        assert_eq!(r("GET / HTTP/1.1\r\n\r\n", MAX, false), Route::Redirect);
        assert_eq!(r("GET /update HTTP/1.1\r\n\r\n", MAX, false), Route::Page);
        assert_eq!(
            r("GET /update?x=1 HTTP/1.0\r\n\r\n", MAX, true),
            Route::Page
        );
        assert_eq!(
            status(r("GET /favicon.ico HTTP/1.1\r\n\r\n", MAX, false)),
            404
        );
        assert_eq!(status(r("GET /upload HTTP/1.1\r\n\r\n", MAX, false)), 405);
        assert_eq!(status(r("PUT /update HTTP/1.1\r\n\r\n", MAX, false)), 405);
        assert_eq!(status(r("POST /update HTTP/1.1\r\n\r\n", MAX, false)), 405);
        assert_eq!(
            status(r("DELETE /nothing HTTP/1.1\r\n\r\n", MAX, false)),
            404
        );
        // The page does not need a layout.
        assert_eq!(r("GET /update HTTP/1.1\r\n\r\n", None, false), Route::Page);
    }

    #[test]
    fn uploads_need_a_plain_length() {
        let ok = "POST /upload HTTP/1.1\r\nContent-Length: 1000\r\n\r\n";
        assert_eq!(r(ok, MAX, false), Route::Upload { content_len: 1000 });
        assert_eq!(status(r("POST /upload HTTP/1.1\r\n\r\n", MAX, false)), 411);
        assert_eq!(
            status(r(
                "POST /upload HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
                MAX,
                false
            )),
            501
        );
        // Any transfer coding, also with a length (request smuggling).
        assert_eq!(
            status(r(
                "POST /upload HTTP/1.1\r\nContent-Length: 1000\r\nTransfer-Encoding: gzip\r\n\r\n",
                MAX,
                false
            )),
            501
        );
        // Transfer codings are refused before the path is looked at.
        assert_eq!(
            status(r(
                "GET / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
                MAX,
                false
            )),
            501
        );
    }

    #[test]
    fn upload_lengths() {
        let req = |len: u32| std::format!("POST /upload HTTP/1.1\r\nContent-Length: {len}\r\n\r\n");
        assert_eq!(status(r(&req(0), MAX, false)), 400);
        assert_eq!(status(r(&req(159), MAX, false)), 400);
        assert_eq!(r(&req(160), MAX, false), Route::Upload { content_len: 160 });
        let max = MAX.unwrap();
        assert_eq!(r(&req(max), MAX, false), Route::Upload { content_len: max });
        assert_eq!(status(r(&req(max + 1), MAX, false)), 413);
        assert_eq!(status(r(&req(u32::MAX), MAX, false)), 413);
        assert_eq!(status(r(&req(1000), None, false)), 503);
    }

    #[test]
    fn one_upload_at_a_time() {
        let req = "POST /upload HTTP/1.1\r\nContent-Length: 1000\r\n\r\n";
        assert_eq!(status(r(req, MAX, true)), 409);
        // A bad request is refused for what it is, even while busy.
        assert_eq!(status(r("POST /upload HTTP/1.1\r\n\r\n", MAX, true)), 411);
    }

    #[test]
    fn rejections_are_fail_texts_for_uploads() {
        for req in [
            "POST /upload HTTP/1.1\r\n\r\n",
            "POST /upload HTTP/1.1\r\nContent-Length: 5\r\n\r\n",
            "POST /upload HTTP/1.1\r\nContent-Length: 4000000000\r\n\r\n",
            "POST /upload HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
        ] {
            match r(req, MAX, false) {
                Route::Reject { body, .. } => assert!(body.starts_with("FAIL: "), "{body}"),
                other => panic!("{req:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn the_page_names_the_build_and_echoes_nothing() {
        let parts = page("xiao-esp32s3", "repeater", "1.19.0.1");
        let html: String = parts.concat();
        assert!(html.contains("<td>xiao-esp32s3</td>"));
        assert!(html.contains("<td>repeater</td>"));
        assert!(html.contains("<td>1.19.0.1</td>"));
        assert!(html.contains("fetch('/upload',{method:'POST',body:f})"));
        assert!(html.len() < 2600, "{}", html.len());
        // Anything that would need escaping is left out.
        let parts = page("<script>", "a&b", "1\"");
        let html: String = parts.concat();
        assert!(!html.contains("<script>alert") && !html.contains("a&b"));
        assert_eq!(parts[1], "?");
        assert_eq!(parts[3], "?");
        assert_eq!(parts[5], "?");
    }

    #[test]
    fn the_window_ends_idle_or_at_the_limit() {
        assert_eq!(window_end(0, 0, false), WindowEnd::Open);
        assert_eq!(window_end(599, 599, false), WindowEnd::Open);
        assert_eq!(window_end(600, 600, false), WindowEnd::Idle);
        // An upload in progress is never idle...
        assert_eq!(window_end(900, 900, true), WindowEnd::Open);
        // ...but nothing passes the limit, progress or not.
        assert_eq!(window_end(OTA_LIMIT_S, 0, true), WindowEnd::Limit);
        assert_eq!(window_end(OTA_LIMIT_S, 0, false), WindowEnd::Limit);
        assert_eq!(window_end(u32::MAX, u32::MAX, false), WindowEnd::Limit);
        assert_eq!(window_end(OTA_LIMIT_S - 1, 0, true), WindowEnd::Open);
        assert!(IDLE_WINDOW_S < OTA_LIMIT_S);
    }

    #[test]
    fn an_upload_has_a_rate_bound_budget() {
        assert_eq!(upload_budget_s(0), UPLOAD_SLACK_S);
        assert_eq!(upload_budget_s(MIN_UPLOAD_RATE * 10), 10 + UPLOAD_SLACK_S);
        // The largest XIAO slot: about 89 s at the minimum rate, plus the slack.
        assert_eq!(upload_budget_s(0x1B_C000), 88 + UPLOAD_SLACK_S);
        assert_eq!(
            upload_budget_s(u32::MAX),
            u32::MAX / MIN_UPLOAD_RATE + UPLOAD_SLACK_S
        );
        // Even the largest budget ends well inside the window's limit.
        assert!(upload_budget_s(0x7C_6000 + PACKAGE_HEADER) < OTA_LIMIT_S);
    }

    /// The package header has a short deadline of its own, whatever length the request
    /// declares: a huge `Content-Length` must not buy a trickling client the whole budget.
    #[test]
    fn the_header_deadline_does_not_grow_with_the_declared_length() {
        for len in [
            PACKAGE_HEADER,
            PACKAGE_HEADER + 1,
            0x1B_C000,
            0x7C_6000 + PACKAGE_HEADER,
            u32::MAX,
        ] {
            assert_eq!(header_deadline_s(len), HEADER_TIMEOUT_S, "{len}");
            assert!(header_deadline_s(len) <= upload_budget_s(len), "{len}");
        }
        // Shorter than one silent read may last, and than the time a real upload is allowed.
        assert!(u64::from(HEADER_TIMEOUT_S) < SOCKET_TIMEOUT_S);
        assert!(HEADER_TIMEOUT_S < UPLOAD_SLACK_S);
    }

    fn split(head: usize, n: usize, len: u32) -> UploadSplit {
        split_upload(head, n, len)
    }

    #[test]
    fn split_a_body_longer_than_the_header() {
        // 100-byte head, 300 bytes buffered: 160 header bytes and 40 image bytes.
        let s = split(100, 400, 1_000);
        assert_eq!(s.header, 100..260);
        assert_eq!(s.header_missing, 0);
        assert_eq!(s.body, 260..400);
        assert_eq!(s.remaining, 1_000 - 160 - 140);
        // Only part of the header buffered.
        let s = split(100, 150, 1_000);
        assert_eq!(s.header, 100..150);
        assert_eq!(s.header_missing, 110);
        assert!(s.body.is_empty());
        assert_eq!(s.remaining, 840);
        // Nothing but the head buffered.
        let s = split(100, 100, 1_000);
        assert_eq!(
            (s.header.len(), s.header_missing, s.body.len()),
            (0, 160, 0)
        );
        assert_eq!(s.remaining, 840);
    }

    #[test]
    fn split_a_header_only_body() {
        let s = split(50, 210, 160);
        assert_eq!(s.header, 50..210);
        assert_eq!((s.header_missing, s.body.len(), s.remaining), (0, 0, 0));
        let s = split(50, 60, 160);
        assert_eq!(
            (s.header.len(), s.header_missing, s.remaining),
            (10, 150, 0)
        );
    }

    #[test]
    fn split_a_body_shorter_than_the_header() {
        // Refused by `route` before; the split still stays inside the body.
        let s = split(50, 1_024, 100);
        assert_eq!(s.header, 50..150);
        assert_eq!((s.header_missing, s.body.len(), s.remaining), (0, 0, 0));
        let s = split(50, 80, 100);
        assert_eq!((s.header.len(), s.header_missing, s.remaining), (30, 70, 0));
        let s = split(50, 50, 0);
        assert_eq!((s.header.len(), s.header_missing, s.remaining), (0, 0, 0));
    }

    #[test]
    fn split_ignores_junk_past_the_body() {
        // A 200-byte body with 500 more bytes pipelined behind it.
        let s = split(24, 24 + 700, 200);
        assert_eq!(s.header, 24..184);
        assert_eq!(s.body, 184..224);
        assert_eq!(s.remaining, 0);
        // Never more than was buffered, and n below head_len reads as nothing.
        let s = split(24, 10, 200);
        assert_eq!(
            (s.header.len(), s.body.len(), s.header_missing),
            (0, 0, 160)
        );
    }

    #[test]
    fn split_accounts_for_every_body_byte() {
        for head in [0usize, 17, 1_000] {
            for extra in [0usize, 1, 159, 160, 161, 500, 2_000] {
                for len in [0u32, 1, 159, 160, 161, 4_096, 1_000_000] {
                    let s = split(head, head + extra, len);
                    let len = len as usize;
                    let read = s.header.len() + s.body.len();
                    assert!(read <= extra.min(len));
                    assert_eq!(
                        read + s.header_missing + s.remaining,
                        len.max(s.header.len() + s.header_missing),
                        "head {head} extra {extra} len {len}"
                    );
                    assert!(s.header.end == s.body.start && s.body.end <= head + extra);
                }
            }
        }
    }

    #[test]
    fn page_safe_names() {
        assert!(page_safe("rak3112"));
        assert!(page_safe("room-server"));
        assert!(page_safe("1.19.0.1"));
        assert!(page_safe(""));
        assert!(!page_safe("a<b"));
        assert!(!page_safe("é"));
    }
}
