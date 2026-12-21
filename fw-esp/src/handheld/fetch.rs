//! The update URL's fetcher: checks the package the saved URL points at, and downloads it into
//! the update controller ([`super::ota`]), the same pipeline as a web upload (its install rules,
//! flash pacing, read-back check and decision on the device).
//!
//! The UI starts a fetch ([`request`], with its capability): a check reads the response head and
//! the 160-byte package header, then closes; a download reads the whole image into a session.
//! The fetch runs on the network thread (the only thread the TCP/IP stack may be used on), in
//! its own task, so the mesh, the phone link and the UI keep running; it holds the WiFi on
//! while it runs.
//!
//! Every request walks the redirects from the saved URL (at most
//! [`MAX_REDIRECTS`](crate::pure::handheld_ota::url::MAX_REDIRECTS)), each hop parsed again from
//! scratch. The parsing and the rules are [`crate::pure::handheld_ota::fetch`], tested on the
//! host. A download that gets no byte for [`STALL_MS`] (or loses its connection) reconnects from
//! the saved URL and asks for the rest with `Range` and `If-Range`, at most [`MAX_RESUMES`]
//! times, and only when the first answer carried a strong `ETag`; the final hash check of what
//! the flash holds catches a file that changed anyway.
//!
//! `https` hops run TLS 1.2 over [`crate::net::tls::open`] (the observer's MbedTLS profile)
//! without checking the server's certificate: a signed image is protected by its signature, an
//! unsigned one needs the saved SHA-256, and the decision sheet says the server was not
//! verified. The one MbedTLS instance is made at the first `https` hop, with a key-grade handle
//! of the firmware's tested TRNG.
//!
//! The buffers (the response head, the request, the two hop URLs and the socket's) come from the
//! heap once, when the network thread starts; with the PSRAM first in the heap they live there,
//! as do MbedTLS's session state and record buffers (allocated per session).
//! The URL and its redirect targets are secrets (they may carry a token): never logged, and the
//! buffers holding them are wiped after every fetch.

extern crate alloc;

use core::cell::RefCell;

use embassy_executor::Spawner;
use embassy_net::dns::DnsQueryType;
use embassy_net::tcp::TcpSocket;
use embassy_net::{IpAddress, IpEndpoint, Ipv4Address, Stack};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_io_async::Write as _;
use embermesh::ota_image::{HEADER_LEN, OtaHeader};
use heapless::String as HString;
use log::{info, warn};
use mbedtls_rs::{Session, Tls};
use static_cell::StaticCell;
use zeroize::Zeroize as _;

use super::ota::{self, UiCap, Upload};
use super::wifi::{self, Hold, HoldGuard, WifiNow, WifiWant};
use crate::net::tls::{self, TcpConn, TlsRng};
use crate::pure::handheld_ota::controller::{PackageInfo, Source};
use crate::pure::handheld_ota::fetch::{
    Answer, Failure, HEAD_MAX, HeadError, Hops, MAX_RESUMES, REQUEST_MAX, STALL_MS, first_answer,
    parse_head, resume_answer, write_request,
};
use crate::pure::handheld_ota::json::Reason;
use crate::pure::handheld_ota::resume::{ETAG_MAX, FirstResponse, if_range, strong_etag};
use crate::pure::handheld_ota::ui_view::Fetch;
use crate::pure::handheld_ota::url::{
    LOCATION_MAX, OtaUrl, ipv4_literal, may_connect, parse_hop, public_origin, resolve_location,
};

/// Longest wait for the WiFi station to have an address.
const STATION_WAIT_MS: u64 = 45_000;
/// Longest name lookup.
const DNS_MS: u64 = 10_000;
/// Longest TCP connection set-up.
const CONNECT_MS: u64 = 10_000;
/// Longest wait for a response head, from the request.
const HEAD_MS: u64 = 15_000;
/// Pause before a resume reconnects (the link that dropped may need it).
const RESUME_PAUSE_MS: u64 = 2_000;
/// The socket's receive buffer (the window the server may fill while the flash is written).
const TCP_RX: usize = 8 * 1024;
/// The socket's transmit buffer: the longest request goes out at once.
const TCP_TX: usize = REQUEST_MAX;
/// The package header's length.
const HEADER: u64 = HEADER_LEN as u64;

/// A fetch the UI asked for, waiting for the network thread.
struct Job {
    kind: Fetch,
    /// The controller's id of this fetch: every step names it, so a cancelled fetch can never
    /// act as a later one.
    fetch: u32,
    /// The header the check before showed (a download must get the same image).
    checked: Option<PackageInfo>,
    /// Keeps the WiFi on until the fetch ends.
    _hold: HoldGuard,
}

static JOB: Mutex<CriticalSectionRawMutex, RefCell<Option<Job>>> = Mutex::new(RefCell::new(None));
static WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Starts a fetch from the saved update URL (call from the UI, on the main thread: it may start
/// the WiFi). The update shows as checking at once; what follows shows in the controller's
/// state. A missing WiFi name ends it at once as failed ([`Reason::NoWifi`]).
///
/// # Errors
///
/// [`Reason::NoUrl`] (no URL saved; nothing changes), [`Reason::Busy`] (a fetch or an update
/// runs, an image is staged, or the web window is open on the hotspot).
pub fn request(_cap: &UiCap, kind: Fetch) -> Result<(), Reason> {
    // The copy is wiped when dropped (`SettingsView`'s `Drop`).
    let set = ota::settings();
    let (no_url, no_ssid) = (set.url.is_empty(), set.ssid.is_empty());
    drop(set);
    if no_url {
        return Err(Reason::NoUrl);
    }
    // The download needs the station, which would take the WiFi off the hotspot a web window
    // is open on: not until that window is closed.
    if !crate::pure::handheld_ota::hotspot::fetch_allowed(ota::window_net()) {
        return Err(Reason::Busy);
    }
    let (fetch, checked) = ota::url_start()?;
    if no_ssid {
        ota::url_failed(fetch, Reason::NoWifi, None);
        return Ok(());
    }
    if kind == Fetch::Install && checked.is_none() {
        // The UI installs only what a check showed.
        ota::url_failed(fetch, Reason::Cancelled, None);
        return Ok(());
    }
    let hold = wifi::hold(Hold::Fetch);
    wifi::want(WifiWant::Station);
    JOB.lock(|j| {
        *j.borrow_mut() = Some(Job {
            kind,
            fetch,
            checked,
            _hold: hold,
        });
    });
    WAKE.signal(());
    info!("fetch: {kind:?} requested");
    Ok(())
}

/// The fetcher's buffers (see the module docs).
struct Bufs {
    head: &'static mut [u8],
    req: &'static mut [u8],
    urls: &'static mut [HString<LOCATION_MAX>; 2],
    rx: &'static mut [u8],
    tx: &'static mut [u8],
}

/// `n` zeroed bytes from the heap for the rest of the run.
fn leak_zeroed(n: usize) -> Option<&'static mut [u8]> {
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.resize(n, 0u8);
    Some(v.leak())
}

/// Spawns the fetcher on the network thread's `spawner` with its `stack`. Called once, by the
/// WiFi manager. A failure is logged: fetches then never start (they show as checking until
/// cancelled).
pub(crate) fn spawn(spawner: Spawner, stack: Stack<'static>) {
    let bufs = (|| {
        Some(Bufs {
            head: leak_zeroed(HEAD_MAX)?,
            req: leak_zeroed(REQUEST_MAX)?,
            urls: crate::net::try_leak([HString::new(), HString::new()])?,
            rx: leak_zeroed(TCP_RX)?,
            tx: leak_zeroed(TCP_TX)?,
        })
    })();
    let Some(bufs) = bufs else {
        warn!("fetch: no heap for the buffers");
        return;
    };
    match fetch_task(stack, bufs) {
        Ok(t) => spawner.spawn(t),
        Err(_) => warn!("fetch: cannot spawn the task"),
    }
}

/// Runs each fetch the UI asks for.
#[embassy_executor::task]
async fn fetch_task(stack: Stack<'static>, b: Bufs) -> ! {
    let Bufs {
        head,
        req,
        urls,
        rx,
        tx,
    } = b;
    // The MbedTLS instance, made at the first `https` hop and kept for the run.
    let mut tls: Option<&'static Tls<'static>> = None;
    // The TLS random source, made once (see `tls_instance`).
    let mut rng_ready = false;
    loop {
        WAKE.wait().await;
        let Some(job) = JOB.lock(|j| j.borrow_mut().take()) else {
            continue;
        };
        let mut f = Fetcher {
            stack,
            tls: &mut tls,
            rng_ready: &mut rng_ready,
            head: &mut *head,
            req: &mut *req,
            urls: &mut *urls,
            cur: 0,
            public: true,
            first: None,
            got: 0,
            upload: None,
        };
        let r = f.run(&job, &mut *rx, &mut *tx).await;
        let upload = f.upload.take();
        match (r, upload) {
            (Ok(()), _) => {}
            (Err(stop), Some(up)) => {
                info!("fetch: download stopped: {}", stop.reason().as_str());
                up.abort(stop.reason());
            }
            (Err(stop), None) => {
                info!("fetch: {:?} stopped: {}", job.kind, stop.reason().as_str());
                ota::url_failed(job.fetch, stop.reason(), stop.http_status());
            }
        }
        // The URL and its redirect targets may carry a token: nothing of them stays, in the
        // hop buffers, the request, the response heads or the socket's own buffers.
        for u in urls.iter_mut() {
            u.zeroize();
        }
        head.zeroize();
        req.zeroize();
        rx.zeroize();
        tx.zeroize();
        drop(job);
    }
}

/// Why a fetch stopped: the network's side, or the package's (its header, the session).
#[derive(Clone, Copy, Debug)]
enum Stop {
    Net(Failure),
    Pkg(Reason),
}

impl Stop {
    const fn reason(self) -> Reason {
        match self {
            Self::Net(f) => f.reason(),
            Self::Pkg(r) => r,
        }
    }

    const fn http_status(self) -> Option<u16> {
        match self {
            Self::Net(f) => f.http_status(),
            Self::Pkg(_) => None,
        }
    }
}

impl From<Failure> for Stop {
    fn from(f: Failure) -> Self {
        Self::Net(f)
    }
}

/// How one connection's body ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leg {
    /// Everything that was asked for arrived (or the fetch was cancelled).
    Done,
    /// No byte for [`STALL_MS`], or the connection ended early.
    Stalled,
}

/// What the first response told about the file.
struct First {
    total: u64,
    etag: Option<HString<ETAG_MAX>>,
}

impl First {
    fn view(&self) -> FirstResponse<'_> {
        FirstResponse {
            total: self.total,
            etag: self.etag.as_deref(),
        }
    }
}

/// Waits for the WiFi station to have an address.
async fn station() -> Result<(), Failure> {
    let end = Instant::now() + Duration::from_millis(STATION_WAIT_MS);
    // The station may be in a long pause after losing its link: ask once for a rejoin now, so
    // the wait below is for a join, not for the end of a pause.
    let mut asked = false;
    loop {
        match wifi::now_keyless() {
            WifiNow::Station { .. } => return Ok(()),
            WifiNow::Error(e) => {
                info!("fetch: WiFi not usable: {e:?}");
                return Err(Failure::NoWifi);
            }
            WifiNow::Joining if !asked => {
                asked = true;
                crate::net::wifi::request_rejoin();
            }
            WifiNow::Off | WifiNow::Joining | WifiNow::Hotspot { .. } => {}
        }
        if Instant::now() >= end {
            return Err(Failure::NoWifi);
        }
        Timer::after_millis(250).await;
    }
}

/// The address of the URL's host.
async fn resolve(stack: Stack<'static>, url: &OtaUrl<'_>) -> Result<Ipv4Address, Failure> {
    if let Some([a, b, c, d]) = ipv4_literal(url.host) {
        return Ok(Ipv4Address::new(a, b, c, d));
    }
    let found = with_timeout(
        Duration::from_millis(DNS_MS),
        stack.dns_query(url.host, DnsQueryType::A),
    )
    .await
    .map_err(|_| Failure::Dns)?
    .map_err(|e| {
        info!("fetch: name lookup failed: {e:?}");
        Failure::Dns
    })?;
    found
        .iter()
        .map(|a| match a {
            IpAddress::Ipv4(v4) => *v4,
        })
        .next()
        .ok_or(Failure::Dns)
}

/// The TLS random source: a key-grade handle of the firmware's TRNG.
type TlsRngT = TlsRng<em_app::CryptoHwRng<crate::chip::rng::EspEntropy>>;

/// The TLS random source, made once ([`tls_instance`]) and kept for the run.
static TLS_RNG: Mutex<CriticalSectionRawMutex, RefCell<Option<TlsRngT>>> =
    Mutex::new(RefCell::new(None));

/// What MbedTLS draws from: [`TLS_RNG`]. MbedTLS takes its random source as a `'static`
/// borrow and keeps it only while its instance lives; a failed instance takes it with it. So
/// it gets this handle, which has no data (a new one costs no allocation), and the random
/// source itself stays in [`TLS_RNG`] for another try.
struct SharedTlsRng;

impl rand_core::TryRng for SharedTlsRng {
    type Error = core::convert::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        let mut b = [0u8; 4];
        self.try_fill_bytes(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        let mut b = [0u8; 8];
        self.try_fill_bytes(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    /// Takes the source out of [`TLS_RNG`], fills `dst` with the lock released, and puts it
    /// back. The lock is a critical section (interrupts off, the other core held off), and a
    /// fill can take over a millisecond (it waits out the battery reading's loan of the ADC and
    /// runs SHA-512), so the fill must not run under it. Only the fetch task on the network
    /// thread draws from it, one fill at a time.
    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        // Never `None`: the handle goes to MbedTLS only once the source is in place, and the
        // only user (the fetch task) puts it back before it draws again.
        let mut rng = TLS_RNG
            .lock(|r| r.borrow_mut().take())
            .expect("TLS random source made before MbedTLS draws, and put back after each fill");
        let r = rand_core::TryRng::try_fill_bytes(&mut rng, dst);
        TLS_RNG.lock(|c| *c.borrow_mut() = Some(rng));
        r
    }
}

// Key-grade: every byte comes from `TlsRng`, a `meshcore::rng::CryptoRng` (the startup-tested
// TRNG handle).
impl rand_core::TryCryptoRng for SharedTlsRng {}

/// The MbedTLS instance in `slot`, made on the first call that can (then kept for the run).
/// The random source is made once, on its own (`rng_ready`); a failed attempt leaves it in
/// place, so a later fetch tries only the instance again.
fn tls_instance(
    slot: &mut Option<&'static Tls<'static>>,
    rng_ready: &mut bool,
) -> Option<&'static Tls<'static>> {
    static TLS: StaticCell<Tls<'static>> = StaticCell::new();
    if slot.is_some() {
        return *slot;
    }
    if !*rng_ready {
        let Ok(rng) = crate::RNG.confirm() else {
            warn!("fetch: no tested random source for TLS");
            return None;
        };
        TLS_RNG.lock(|r| *r.borrow_mut() = Some(TlsRng::new(rng)));
        *rng_ready = true;
    }
    // A data-less handle: leaking it allocates nothing.
    let handle: &'static mut SharedTlsRng =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(SharedTlsRng));
    match Tls::new(handle) {
        Ok(t) => {
            *slot = TLS.try_init(t).map(|t| &*t);
            if slot.is_none() {
                warn!("fetch: TLS instance already made");
            }
        }
        Err(e) => warn!("fetch: TLS could not be set up: {e:?}"),
    }
    *slot
}

/// A connection to a server: plain TCP, or TLS over it.
enum Conn<'s> {
    Plain(TcpSocket<'s>),
    Tls(Session<'s, TcpConn<'s>>),
}

impl<'s> Conn<'s> {
    /// Connects to `remote:port` over buffers `rx` and `tx`.
    async fn open(
        stack: Stack<'static>,
        rx: &'s mut [u8],
        tx: &'s mut [u8],
        remote: Ipv4Address,
        port: u16,
    ) -> Result<Self, Failure> {
        let mut sock = TcpSocket::new(stack, rx, tx);
        sock.set_timeout(Some(Duration::from_millis(STALL_MS * 2)));
        let to = IpEndpoint::new(IpAddress::Ipv4(remote), port);
        match with_timeout(Duration::from_millis(CONNECT_MS), sock.connect(to)).await {
            Ok(Ok(())) => Ok(Self::Plain(sock)),
            Ok(Err(e)) => {
                info!("fetch: connect failed: {e:?}");
                sock.abort();
                Err(Failure::Connect)
            }
            Err(_) => {
                info!("fetch: connect timed out");
                sock.abort();
                Err(Failure::Connect)
            }
        }
    }

    /// Runs the TLS handshake over the plain connection, naming the server `sni` (`None` for
    /// an address), checking no certificate.
    async fn start_tls(self, tls: &'s Tls<'static>, sni: Option<&str>) -> Result<Self, Failure> {
        let Self::Plain(sock) = self else {
            return Ok(self);
        };
        tls::open_maybe_named(tls, sock, sni)
            .await
            .map(Self::Tls)
            .map_err(|_| Failure::Tls)
    }

    /// Sends `data` within [`HEAD_MS`].
    async fn send(&mut self, data: &[u8]) -> Result<(), Failure> {
        let ok = with_timeout(Duration::from_millis(HEAD_MS), async {
            match self {
                Self::Plain(s) => s.write_all(data).await.is_ok() && s.flush().await.is_ok(),
                Self::Tls(s) => s.write_all(data).await.is_ok() && s.flush().await.is_ok(),
            }
        })
        .await;
        if ok == Ok(true) {
            Ok(())
        } else {
            Err(Failure::Connect)
        }
    }

    /// Reads some bytes within `ms`: `None` on a timeout, an error or the end of the stream.
    async fn read(&mut self, buf: &mut [u8], ms: u64) -> Option<usize> {
        let r = with_timeout(Duration::from_millis(ms), async {
            match self {
                Self::Plain(s) => s.read(buf).await.ok(),
                Self::Tls(s) => s.read(buf).await.ok(),
            }
        })
        .await;
        match r {
            Ok(Some(n)) if n > 0 => Some(n),
            _ => None,
        }
    }

    /// Drops the connection at once (a plain one with a reset: the server may still be
    /// sending; a TLS one with its socket).
    async fn close(self) {
        if let Self::Plain(mut s) = self {
            s.abort();
            let _ = with_timeout(Duration::from_millis(500), s.flush()).await;
        }
    }
}

/// Reads a response head into `buf` within [`HEAD_MS`]; the bytes read (the head and maybe
/// the start of the body).
async fn read_head(conn: &mut Conn<'_>, buf: &mut [u8]) -> Result<usize, Failure> {
    let end = Instant::now() + Duration::from_millis(HEAD_MS);
    let mut n = 0;
    loop {
        let left = end.saturating_duration_since(Instant::now()).as_millis();
        if left == 0 {
            return Err(Failure::Connect);
        }
        let room = buf.get_mut(n..).ok_or(Failure::Head(HeadError::TooLong))?;
        n += conn.read(room, left).await.ok_or(Failure::Connect)?;
        match parse_head(&buf[..n]) {
            Ok(_) => return Ok(n),
            Err(HeadError::Incomplete) => {}
            Err(e) => {
                info!("fetch: response head refused: {e:?}");
                return Err(Failure::Head(e));
            }
        }
    }
}

/// What to do after a response head.
enum Next {
    /// The redirect target is in the other hop buffer.
    Redirect,
    /// The body starts at this offset of the head buffer.
    Body(usize),
}

/// One fetch's working state.
struct Fetcher<'b> {
    stack: Stack<'static>,
    /// The MbedTLS instance (made at the first `https` hop).
    tls: &'b mut Option<&'static Tls<'static>>,
    /// The TLS random source is made.
    rng_ready: &'b mut bool,
    head: &'b mut [u8],
    req: &'b mut [u8],
    urls: &'b mut [HString<LOCATION_MAX>; 2],
    /// The hop URL in use: `urls[cur]`.
    cur: usize,
    /// The saved URL is public (a name, or a public address): no hop may reach a local
    /// address.
    public: bool,
    first: Option<First>,
    /// Bytes of the file taken so far (the package header included).
    got: u64,
    upload: Option<Upload>,
}

impl Fetcher<'_> {
    /// Stops a fetch that is no longer wanted: cancelled, replaced by a later one, or its
    /// session ended. Checked before every connection, before the header is taken and before
    /// the session starts, so it never reconnects, resumes or acts after that.
    fn still_wanted(job: &Job) -> Result<(), Stop> {
        if ota::url_running(job.fetch) {
            Ok(())
        } else {
            info!("fetch: cancelled");
            Err(Stop::Pkg(Reason::Cancelled))
        }
    }

    /// Runs one fetch to its end, over the socket buffers `rx` and `tx`.
    async fn run(&mut self, job: &Job, rx: &mut [u8], tx: &mut [u8]) -> Result<(), Stop> {
        // The saved URL, copied into the first hop buffer (wiped after the fetch).
        let set = ota::settings();
        self.urls[0].clear();
        let fits = self.urls[0].push_str(&set.url).is_ok();
        drop(set);
        if !fits || self.urls[0].is_empty() {
            return Err(Failure::NoUrl.into());
        }
        self.public = parse_hop(self.urls[0].as_str()).is_ok_and(|u| public_origin(&u));
        station().await?;
        let mut leg = self.leg(job, None, &mut *rx, &mut *tx).await?;
        let mut resumes = 0u8;
        while leg == Leg::Stalled {
            let offset = self.got;
            let Some(up) = self.upload.as_mut() else {
                // A check, or a download that stalled before its session began.
                return Err(Failure::Stalled.into());
            };
            let resumable = self
                .first
                .as_ref()
                .is_some_and(|f| if_range(&f.view(), offset).is_ok());
            if !resumable || resumes >= MAX_RESUMES {
                info!(
                    "fetch: stalled at {offset} bytes; no resume ({})",
                    if resumable { "limit" } else { "no strong ETag" }
                );
                return Err(Failure::Stalled.into());
            }
            Self::still_wanted(job)?;
            resumes += 1;
            up.set_resuming(true);
            info!("fetch: stalled at {offset} bytes; resuming ({resumes}/{MAX_RESUMES})");
            Timer::after_millis(RESUME_PAUSE_MS).await;
            leg = match station().await {
                Ok(()) => match self.leg(job, Some(offset), &mut *rx, &mut *tx).await {
                    Ok(l) => l,
                    // The way to the server may come back: counts as another stall.
                    Err(Stop::Net(Failure::Connect | Failure::Dns | Failure::Tls)) => Leg::Stalled,
                    Err(e) => return Err(e),
                },
                Err(_) => Leg::Stalled,
            };
        }
        let Some(up) = self.upload.take() else {
            // A check ends at its header (or the fetch was cancelled).
            return Ok(());
        };
        info!("fetch: download complete; checking the image");
        up.finish().await.map_err(Stop::Pkg)
    }

    /// One request from the saved URL through its redirects to the file, and its body: the
    /// package header (and, for a download, the image) for a fresh request (`resume` `None`),
    /// or the rest of the file from byte `resume`.
    async fn leg(
        &mut self,
        job: &Job,
        resume: Option<u64>,
        rx: &mut [u8],
        tx: &mut [u8],
    ) -> Result<Leg, Stop> {
        // Each request starts at the saved URL (a redirect target may have expired).
        self.cur = 0;
        let mut hops = Hops::new();
        loop {
            Self::still_wanted(job)?;
            let mut conn = self.connect(job, &mut *rx, &mut *tx, hops.count()).await?;
            self.request(&mut conn, resume).await?;
            let read = read_head(&mut conn, self.head).await?;
            match self.answer(read, resume)? {
                Next::Redirect => {
                    conn.close().await;
                    hops.follow()?;
                    self.cur = 1 - self.cur;
                }
                Next::Body(at) => {
                    let leg = match resume {
                        None => self.first_body(job, &mut conn, at, read).await,
                        Some(_) => {
                            if let Some(up) = self.upload.as_mut() {
                                up.resumed();
                            }
                            info!("fetch: resumed at {} bytes", self.got);
                            self.stream(&mut conn, at, read).await
                        }
                    };
                    conn.close().await;
                    return leg;
                }
            }
        }
    }

    /// Resolves the hop URL's host and connects to it (with TLS for `https`). A public saved
    /// URL never reaches a local address, checked on the address the name resolved to.
    async fn connect<'s>(
        &mut self,
        job: &Job,
        rx: &'s mut [u8],
        tx: &'s mut [u8],
        hop: u8,
    ) -> Result<Conn<'s>, Stop> {
        let url = parse_hop(self.urls[self.cur].as_str()).map_err(Failure::Location)?;
        let remote = resolve(self.stack, &url).await?;
        if !may_connect(self.public, remote.octets()) {
            info!("fetch: hop {hop} leads to a local address; refused");
            return Err(Failure::Local.into());
        }
        info!(
            "fetch: hop {hop} ({})",
            if url.tls { "https" } else { "http" }
        );
        Self::still_wanted(job)?;
        ota::url_hop(job.fetch, url.tls, hop > 0);
        let conn = Conn::open(self.stack, rx, tx, remote, url.port).await?;
        if !url.tls {
            return Ok(conn);
        }
        let tls = tls_instance(self.tls, self.rng_ready).ok_or(Failure::Tls)?;
        Ok(conn.start_tls(tls, url.sni()).await?)
    }

    /// Sends the request for the hop URL (with the range from byte `resume`).
    async fn request(&mut self, conn: &mut Conn<'_>, resume: Option<u64>) -> Result<(), Stop> {
        let url = parse_hop(self.urls[self.cur].as_str()).map_err(Failure::Location)?;
        let etag = self
            .first
            .as_ref()
            .and_then(|f| f.etag.as_deref())
            .unwrap_or("");
        let range = resume.map(|offset| (offset, etag));
        let n = write_request(self.req, &url, range).ok_or(Failure::Head(HeadError::TooLong))?;
        conn.send(&self.req[..n]).await?;
        Ok(())
    }

    /// Decides on the response head in the first `read` bytes of the head buffer: a redirect
    /// (resolved into the other hop buffer), or the body (the first response's facts kept).
    fn answer(&mut self, read: usize, resume: Option<u64>) -> Result<Next, Stop> {
        let h = parse_head(&self.head[..read]).map_err(Failure::Head)?;
        info!("fetch: status {}", h.status);
        let answer = match resume {
            None => first_answer(&h)?,
            Some(offset) => {
                let first = self.first.as_ref().ok_or(Failure::ResumeRefused)?;
                match resume_answer(&first.view(), offset, &h)? {
                    Ok(a) => a,
                    Err(_rest) => Answer::Body,
                }
            }
        };
        match answer {
            Answer::Redirect(loc) => {
                let (a, b) = self.urls.split_at_mut(1);
                let (here, there) = if self.cur == 0 {
                    (&a[0], &mut b[0])
                } else {
                    (&b[0], &mut a[0])
                };
                let url = parse_hop(here.as_str()).map_err(Failure::Location)?;
                resolve_location(&url, loc, there).map_err(|e| {
                    info!("fetch: redirect target refused: {e:?}");
                    Failure::Location(e)
                })?;
                Ok(Next::Redirect)
            }
            Answer::Body => {
                if resume.is_none() {
                    // A 200 has a length (`first_answer`).
                    let total = h.length().ok_or(Failure::NoLength)?;
                    let etag = h
                        .etag
                        .and_then(strong_etag)
                        .and_then(|e| HString::try_from(e).ok());
                    info!(
                        "fetch: {total} bytes, {} ETag",
                        if etag.is_some() {
                            "strong"
                        } else {
                            "no strong"
                        }
                    );
                    self.first = Some(First { total, etag });
                    self.got = 0;
                }
                Ok(Next::Body(h.len))
            }
        }
    }

    /// The body of a fresh request: the package header, checked (a check ends there) or
    /// starting the session (a download goes on into the image).
    async fn first_body(
        &mut self,
        job: &Job,
        conn: &mut Conn<'_>,
        at: usize,
        read: usize,
    ) -> Result<Leg, Stop> {
        let total = self.first.as_ref().map_or(0, |f| f.total);
        if total < HEADER {
            return Err(Stop::Pkg(Reason::Header));
        }
        let total32 = u32::try_from(total).map_err(|_| Stop::Pkg(Reason::TooLarge))?;
        let mut raw = [0u8; HEADER_LEN];
        let have = (read - at).min(HEADER_LEN);
        raw[..have].copy_from_slice(&self.head[at..at + have]);
        let mut n = have;
        while n < HEADER_LEN {
            Self::still_wanted(job)?;
            let Some(k) = conn.read(&mut raw[n..], STALL_MS).await else {
                return Ok(Leg::Stalled);
            };
            n += k;
        }
        self.got = HEADER;
        match job.kind {
            Fetch::Check => {
                let info = ota::url_checked(job.fetch, &raw, total32).map_err(Stop::Pkg)?;
                info!(
                    "fetch: checked: {} image bytes ({}, {:?})",
                    info.image_len,
                    info.trust.as_str(),
                    info.newer
                );
                Ok(Leg::Done)
            }
            Fetch::Install => {
                let sha = OtaHeader::parse(&raw).map(|h| h.image_sha256);
                if job
                    .checked
                    .as_ref()
                    .is_some_and(|c| sha.is_ok_and(|s| s != c.sha256))
                {
                    info!("fetch: the file is not the one the check showed");
                    return Err(Failure::Changed.into());
                }
                Self::still_wanted(job)?;
                let up = ota::begin(Source::Url { fetch: job.fetch }, &raw, total32)
                    .map_err(Stop::Pkg)?;
                self.upload = Some(up);
                // The image bytes that came with the header.
                self.stream(conn, at + have, read).await
            }
        }
    }

    /// Writes the image from the head buffer's `from..read` and then the connection into the
    /// session, up to the file's end.
    async fn stream(&mut self, conn: &mut Conn<'_>, from: usize, read: usize) -> Result<Leg, Stop> {
        let total = self.first.as_ref().map_or(0, |f| f.total);
        let Some(up) = self.upload.as_mut() else {
            return Ok(Leg::Done);
        };
        // Bytes the server sends past the file's end are never written.
        let take = |got: u64, n: usize| -> usize {
            usize::try_from(total.saturating_sub(got)).map_or(n, |left| left.min(n))
        };
        let k = take(self.got, read.saturating_sub(from));
        if k > 0 {
            up.write(&self.head[from..from + k])
                .await
                .map_err(Stop::Pkg)?;
            self.got += k as u64;
        }
        up.set_resuming(false);
        while self.got < total {
            let want = take(self.got, self.head.len());
            let Some(k) = conn.read(&mut self.head[..want], STALL_MS).await else {
                return Ok(Leg::Stalled);
            };
            up.write(&self.head[..k]).await.map_err(Stop::Pkg)?;
            self.got += k as u64;
        }
        Ok(Leg::Done)
    }
}
