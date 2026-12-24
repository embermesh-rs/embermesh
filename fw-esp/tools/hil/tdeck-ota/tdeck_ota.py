#!/usr/bin/env python3
"""The T-Deck handheld OTA hardware test: drives the `ota-bench` image's USB console and its web
upload page, with no hand on the device. Run it through `tdeck-ota.sh`, never directly.

    tdeck_ota.py <MAC> <run-dir> <pkg-dir> <scenario>...
    tdeck_ota.py shot [--allow-git] <MAC> [file.png]

`shot` takes a picture of what the UI draws (the bench console's `ui shot`) and writes it as a PNG
(mode 600), by default into a private folder outside any git work tree (`tdeck_shot.default_dir`).
It checks every line and the picture's CRC, asks again for damaged lines, and says so when the
device refuses (a page that can show a secret) or has no picture to give (an app has the
display). The picture shows whatever the allowed pages show: messages, contact names and
positions, and anything typed or received, a password somebody wrote in a chat included. Keep it
out of shared logs, issues and commits: a file inside a git work tree is refused unless
`--allow-git` is given. Its lines never reach console.log. Exit 0 done, 3 refused or not available, 1 failed.

Scenarios (in the order given):

    creds      save the WiFi name and password (from the environment) through `wifi creds`
    a          signed newer image: Restart now, boots the new slot, `ver`, confirmed after ~60 s
    b          signed newer image: Later, then a restart boots it
    c          signed newer image: Discard; nothing changes
    d          unsigned, foreign-key and older images: the custom sheet, a wrong code refused,
               the right code installs (unsigned), the 120 s timeout discards (foreign)
    e          five wrong codes from this host shut this host out; the window stays open
    m          a slow upload with the right code while this host sends five wrong codes and the
               bench adds fifteen from made-up addresses (`bench wrong`): the upload completes,
               then the window closes for too many wrong codes on the network
    s          the screen goes dark, then an upload: the decision sheet opens and lights it
               (signed, then a custom image whose sheet keeps the screen lit until its timeout)
    f          a package with a flipped byte and a cut one fail
    g          rollback: a new image that fails two boots in a row goes back to the old slot
    h          WiFi memory: the internal heap with BLE and WiFi up, 20 WiFi on/off cycles
    qr         open the web window's QR code sheet (for a photo), then close it
    url-http   the update URL over HTTP, served from this host: the signed newer image's
               check; unsigned without a hash and with a wrong one refused, with the right one
               downloaded to the custom sheet; 1 and 2 redirects; a redirect loop; 404; a
               Content-Length mismatch; a stall resumed with 206 (Range, If-Range); a server
               that ignores Range; a changed ETag; a cut without an ETag; a file that is no
               package
    url-https  the same over HTTPS (a self-signed certificate; the device checks none), with
               the internal heap read during the download
    url-signed-http, url-signed-https
               the signed newer image downloaded from the URL: Restart now boots it
    url-dns    a host name that does not resolve (http and https)
    url-github a real GitHub releases/latest/download URL: redirects over https, then refused
    reflash    flash the ota-bench image again (`cargo xtask flash ... --ota-bench`)

<pkg-dir> holds the packages `tdeck-ota.sh prep` made: signed-newer.ota, signed-older.ota,
foreign.ota and unsigned-bench.ota (and newer.version, bench.version).

Every byte the board prints goes to <run-dir>/console.log with a host time stamp; the HTTP
answers go to <run-dir>/http.log; PASS and FAIL lines with their evidence to
<run-dir>/results.txt. What is sent to the board is not logged. The WiFi name and password come
from the environment only (EM_HIL_WIFI_SSID, EM_HIL_WIFI_PSK): `main` reads them once and takes
them out of the environment, and every program started here gets an environment without them.
They are never printed or logged.
The web window's code is read with `ui state` (the bench image prints it: a per-window value);
it reaches curl through a mode-600 header file, never its command line.

With TDECK_OTA_PHOTO set to an executable, it is called as `<exe> <label>` at the moments worth
a photo of the screen (the web window, the decision sheets, the lockout, the QR code).

The URL scenarios serve from this host on ports 8480 (HTTP) and 8443 (HTTPS): the host's
firewall must let the board reach them (url-dns and url-github need no inbound port). The update URL is
a secret too: each run puts a random token in every URL path, and checks at the end that no file
in <run-dir> holds it. The URL reaches the board through `ota url` (never echoed, never logged).

Run with `python3 -I`. Needs pyserial, curl and openssl.
"""

import hashlib
import os
import re
import struct
import subprocess
import sys
import threading
import time

import serial

# `python3 -I` leaves the script's own folder out of the import path.
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tdeck_shot  # noqa: E402

PORT_FMT = "/dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_{}-if00"
MAC_RE = re.compile(r"^([0-9A-F]{2}:){5}[0-9A-F]{2}$")
REPO = os.path.realpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../../.."))
# Bytes of the package header; the app image follows it.
HEADER_LEN = 160
# The WiFi name and password, read once by `main` (and removed from the environment there).
WIFI_SSID = b""
WIFI_PSK = b""
SECRET_ENV = ("EM_HIL_WIFI_SSID", "EM_HIL_WIFI_PSK")


def child_env():
    """The environment for a program started here: this one's, never with the WiFi values."""
    return {k: v for k, v in os.environ.items() if k not in SECRET_ENV}


def die(msg):
    sys.stderr.write("tdeck_ota.py: %s\n" % msg)
    sys.exit(2)


class Console:
    """The board's USB console, read by a thread into a list of lines (and the log)."""

    def __init__(self, mac, log_path):
        self.path = PORT_FMT.format(mac)
        self.log = open(log_path, "ab", buffering=0)
        self.lines = []
        # The lines of a picture (`ui shot`): kept apart, in memory only (see _take_lines).
        self.shots = tdeck_shot.ShotLines()
        self.partial = b""
        self.cv = threading.Condition()
        self.ser = None
        self.stop = False
        self.thread = None
        # One request and its reply at a time (a background upload reads `ui state` too).
        self.req = threading.RLock()
        self.open()

    def note(self, text):
        """A host note in the log (never a secret)."""
        self.log.write(("%.2f # %s\n" % (time.time(), text)).encode())

    def open(self):
        end = time.monotonic() + 30
        while not os.path.exists(self.path):
            if time.monotonic() > end:
                die("no board at %s" % self.path)
            time.sleep(0.2)
        s = serial.Serial()
        s.port = os.path.realpath(self.path)
        s.baudrate = 115200
        s.timeout = 0.05
        s.write_timeout = 2
        s.open()
        self.ser = s
        self.stop = False
        self.thread = threading.Thread(target=self._reader, daemon=True)
        self.thread.start()
        self.note("port open")

    def close(self):
        self.stop = True
        if self.thread:
            self.thread.join(2)
        if self.ser:
            self.ser.close()
        self.ser = None
        self.note("port closed")

    def _reader(self):
        while not self.stop:
            try:
                b = self.ser.read(4096)
            except (serial.SerialException, OSError):
                # The chip re-enumerated (a reset): open the port again.
                try:
                    self.ser.close()
                except Exception:
                    pass
                time.sleep(0.5)
                try:
                    if os.path.exists(self.path):
                        self.ser.port = os.path.realpath(self.path)
                        self.ser.open()
                        self.note("port reopened")
                except (serial.SerialException, OSError):
                    pass
                continue
            if not b:
                continue
            data = self.partial + b
            parts = data.split(b"\n")
            self.partial = parts.pop()
            if parts:
                self._take_lines(parts, time.time())

    def _take_lines(self, parts, now):
        """Files whole console lines. A line of a picture goes to `self.shots` only: it may show
        messages and names, so it is never written to the log or kept in `lines`."""
        with self.cv:
            for p in parts:
                line = p.rstrip(b"\r").decode("utf-8", "replace")
                if tdeck_shot.is_shot_line(line):
                    self.shots.put(line)
                    continue
                self.log.write(("%.2f %s\n" % (now, line)).encode())
                self.lines.append((now, line))
            self.cv.notify_all()

    def mark(self):
        with self.cv:
            return len(self.lines)

    def wait(self, rx, timeout, since=None, nth=1):
        """The `nth` line from `since` on that matches `rx`, or None after `timeout`."""
        pat = re.compile(rx)
        end = time.monotonic() + timeout
        i = self.mark() if since is None else since
        with self.cv:
            while True:
                while i < len(self.lines):
                    if pat.search(self.lines[i][1]):
                        nth -= 1
                        if nth == 0:
                            return self.lines[i][1]
                    i += 1
                left = end - time.monotonic()
                if left <= 0:
                    return None
                self.cv.wait(min(left, 0.5))

    def write(self, data):
        for i in range(0, len(data), 32):
            self.ser.write(data[i : i + 32])
            self.ser.flush()
            time.sleep(0.01)

    def command(self, line, timeout=5.0):
        """Sends one line; the reply text (`  -> ...`), or None."""
        with self.req:
            m = self.mark()
            try:
                self.write(line.encode() + b"\r")
            except (serial.SerialException, OSError):
                return None
            r = self.wait(r"^  -> ", timeout, since=m)
            return r[5:] if r is not None else None

    def secret_lines(self, *lines):
        """Sends lines that must never be logged or echoed; returns the replies."""
        out = []
        with self.req:
            for l in lines:
                m = self.mark()
                self.write(l + b"\r")
                r = self.wait(r"^  -> ", 5, since=m)
                out.append(r[5:] if r else None)
        return out


def parse_state(reply):
    """`ui state` as a dict: the key=value words of the node part, and `ui` (the rest)."""
    if reply is None or not reply.startswith("ver="):
        return None
    node, _, ui = reply.partition(" | ")
    d = {"ui": ui, "raw": reply}
    m = re.search(r"state=(\w+)(?:\((.*?)\))? wifi=", node)
    d["state"] = m.group(1) if m else "?"
    d["state_args"] = (m.group(2) or "") if m else ""
    for k in ("ver", "slot", "on_trial", "web", "left_s", "url", "locked_out", "pwd_saved"):
        m = re.search(r"(?:^| )%s=(\S+)" % k, node)
        if m:
            d[k] = m.group(1)
    m = re.search(r"wifi=(\w+)(?:\(([^)]*)\))?", node)
    d["wifi"] = m.group(1) if m else "?"
    d["ip"] = m.group(2) if m and m.group(1) == "Station" else None
    m = re.search(r"\bver=EmberMesh v(\S+)", node)
    d["version"] = m.group(1) if m else None
    for k in ("screen", "app", "sheet", "decide", "needs_code", "typed", "miss", "focus", "lit"):
        m = re.search(r"(?:^| )%s=(\S+)" % k, ui)
        d["ui_" + k] = m.group(1) if m else None
    return d


def redact(text):
    """The `ui state` text without the window's code (for results.txt)."""
    return re.sub(r"(url=http://[0-9.]+/u#)\S+", r"\1<code>", text)


def small_custom(pkg_dir, kib=160):
    """An unsigned package of the first `kib` KiB of the bench image: a valid header and app
    prefix, so the device stages it as a custom image, but no bootable image. For uploads that
    must fit a slow WiFi link; the harness never installs it (it is discarded or times out)."""
    with open(os.path.join(pkg_dir, "unsigned-bench.ota"), "rb") as f:
        pkg = f.read()
    img = pkg[HEADER_LEN:HEADER_LEN + kib * 1024]
    head = bytearray(pkg[:HEADER_LEN])
    flags, = struct.unpack_from("<H", head, 10)
    assert flags & 1, "the bench package is unsigned"
    struct.pack_into("<I", head, 60, len(img))
    head[64:96] = hashlib.sha256(img).digest()
    return bytes(head) + img


def image_sha(pkg):
    """The SHA-256 of the image inside an .ota package (the bytes after the header)."""
    return hashlib.sha256(pkg[HEADER_LEN:]).hexdigest()


class Run:
    def __init__(self, mac, run_dir, pkg_dir):
        self.mac = mac
        self.dir = run_dir
        self.pkg = pkg_dir
        self.con = Console(mac, os.path.join(run_dir, "console.log"))
        self.http_log = open(os.path.join(run_dir, "http.log"), "a")
        self.results = open(os.path.join(run_dir, "results.txt"), "a")
        self.hdr = os.path.join(run_dir, ".token-header")
        self.fails = 0
        # Request files are numbered, so requests may run side by side.
        self.seq = 0
        self.seq_lock = threading.Lock()
        self.log_lock = threading.Lock()

    # ---- reporting ----------------------------------------------------------------------------

    def say(self, text):
        line = "%s %s" % (time.strftime("%H:%M:%S"), text)
        with self.log_lock:
            print(line, flush=True)
            self.results.write(line + "\n")
            self.results.flush()
            self.con.note(text)

    def check(self, ok, what, evidence=""):
        self.say("%s %s%s" % ("PASS" if ok else "FAIL", what, (": " + evidence) if evidence else ""))
        if not ok:
            self.fails += 1
        return ok

    def photo(self, label):
        exe = os.environ.get("TDECK_OTA_PHOTO")
        if not exe:
            return
        self.key("wake")
        p = subprocess.run([exe, label], capture_output=True, text=True, timeout=120,
                           env=child_env())
        self.say("photo %s: %s" % (label, (p.stdout.strip().splitlines() or ["?"])[-1]))

    # ---- the console --------------------------------------------------------------------------

    def state(self, tries=3):
        for _ in range(tries):
            d = parse_state(self.con.command("ui state", 5))
            if d:
                return d
            time.sleep(1)
        return None

    def wait_state(self, pred, timeout, every=1.0, what="state"):
        end = time.monotonic() + timeout
        last = None
        while time.monotonic() < end:
            last = self.state(1)
            if last and pred(last):
                return last
            time.sleep(every)
        self.say("timeout waiting for %s; last: %s" % (what, redact(last["raw"]) if last else None))
        return None

    def key(self, *names, gap=0.35):
        for n in names:
            r = self.con.command("ui key " + n)
            if r != "OK":
                self.say("ui key %s: %s" % (n, r))
            time.sleep(gap)

    def type(self, text):
        r = self.con.command("ui type " + text)
        time.sleep(0.6)
        return r

    def bench_ready(self, timeout=150):
        """Waits until the bench console answers and the UI runs (past the test picture)."""
        return self.wait_state(
            lambda s: s["ui_screen"] is not None and s["ui_screen"] != "", timeout, 2, "the UI"
        )

    def ver(self, timeout=90):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            r = self.con.command("ver", 3)
            if r and r.startswith("EmberMesh"):
                return r
            time.sleep(2)
        return None

    # ---- the UI -------------------------------------------------------------------------------

    def goto_update(self):
        """Opens the firmware app's page (Home, Apps, the second app, Enter)."""
        self.key("wake")
        for _ in range(10):
            s = self.state()
            if s is None:
                return None
            if s["ui_sheet"] == "true":
                return s
            if s["ui_screen"] == "Section(Apps)" and s["ui_app"] == "Some(Firmware)":
                return s
            if s["ui_screen"] == "Home":
                self.type("a")
            elif s["ui_screen"] == "Section(Apps)" and s["ui_app"] == "None":
                # The Apps list: the firmware app is the second (and last) row.
                self.key("down", "enter")
            else:
                self.key("esc")
        return None

    def page_fresh(self):
        """The firmware page with its focus on the first action (leave it and come back)."""
        s = self.goto_update()
        if s and s["ui_app"] == "Some(Firmware)" and s["ui_sheet"] != "true":
            self.key("esc")
            s = self.goto_update()
        return s

    def web_open(self):
        """Opens the web window from the page and waits for its address; the state, or None."""
        s = self.state()
        if s and s.get("web") == "open" and s.get("ip"):
            return s
        s = self.page_fresh()
        if s and s["state"] == "Failed":
            # A failure shows first: OK (the first action) acknowledges it.
            self.key("enter")
            s = self.page_fresh()
        if not s:
            return None
        if s.get("web") != "open":
            # The second action of the idle page.
            self.key("down", "enter")
        return self.wait_state(
            lambda x: x.get("web") == "open" and x.get("ip") and "url=http" in x["raw"],
            90,
            2,
            "the web window and the station address",
        )

    def web_close(self):
        s = self.state()
        if not s or s.get("web") != "open":
            return s
        for _ in range(3):
            s = self.page_fresh()
            if not s or s["state"] == "Idle":
                break
            if s["state"] == "Failed":
                # A failure shows first: OK (the first action) acknowledges it.
                self.key("enter")
            elif s["state"] == "Checked":
                # A checked header (`/api/check`): Install, then Cancel.
                self.key("down", "enter")
            else:
                return None
        if not s or s["state"] != "Idle":
            return None
        self.key("down", "enter")
        return self.wait_state(lambda x: x.get("web") == "closed", 10, 1, "the window closed")

    def code_of(self, s):
        m = re.search(r"url=http://([0-9.]+)/u#(\S+)", s["raw"])
        return (m.group(1), m.group(2)) if m else (None, None)

    def wait_sheet(self, timeout=240):
        """Waits for the decision sheet (after an upload), then for its input guard. The sheet
        does not open while the screen is dark, so a dark screen is woken (as a user would)."""

        def up(x):
            if x["ui_lit"] == "false":
                self.key("wake")
            return x["ui_decide"] is not None and x["state"] == "AwaitDecision"

        s = self.wait_state(up, timeout, 2, "the decision sheet")
        time.sleep(2.0)
        return s

    def focus(self, slot):
        """Moves the sheet's focus to `slot` (up from Discard); True when it is there."""
        for _ in range(4):
            s = self.state()
            if not s:
                return False
            if s["ui_focus"] == slot:
                return True
            self.key("up")
        s = self.state()
        return bool(s) and s["ui_focus"] == slot

    # ---- HTTP ---------------------------------------------------------------------------------

    def write_token(self, code, path=None):
        fd = os.open(path or self.hdr, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write("X-EM-Token: %s\n" % code)

    def curl(self, ip, method, path, code=None, body=None, extra=(), timeout=420, rate=None,
             progress=True, on_progress=None):
        """One request; (status, body text). The code travels in a mode-600 header file of
        this request alone (requests may run side by side). `rate` limits the upload (curl's
        `--limit-rate`); `on_progress(state)` sees each progress reading."""
        with self.seq_lock:
            self.seq += 1
            n = self.seq
        out = os.path.join(self.dir, ".body-%d" % n)
        hdr = os.path.join(self.dir, ".token-header-%d" % n)
        args = ["curl", "-sS", "-m", str(timeout), "-o", out, "-w", "%{http_code}", "-X", method]
        if code is not None:
            self.write_token(code, hdr)
            args += ["-H", "@" + hdr]
        for h in extra:
            args += ["-H", h]
        if rate:
            args += ["--limit-rate", rate]
        if body is None:
            # While an upload holds one of the device's two listeners, the other one is briefly
            # not listening between requests: a refused connection is tried again (a request
            # that reached the device never is).
            args += ["--retry", "5", "--retry-connrefused", "--retry-delay", "1"]
        if body is not None:
            args += ["-H", "Content-Type: application/octet-stream", "--data-binary", "@" + body]
        args.append("http://%s%s" % (ip, path))
        t0 = time.monotonic()
        try:
            p = subprocess.Popen(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                 env=child_env())
            # A long request (an upload): the device's progress every 20 s, for the log.
            last = None
            while True:
                try:
                    p.wait(timeout=20 if progress else None)
                    break
                except subprocess.TimeoutExpired:
                    d = self.state(1)
                    got = d["state_args"] if d and d["state"] == "Receiving" else (d or {}).get("state")
                    self.con.note("request running %.0f s: %s" % (time.monotonic() - t0, got))
                    if got == last and d and d["state"] == "Receiving":
                        self.con.note("no upload progress in 20 s")
                    last = got
                    if on_progress and d:
                        on_progress(d)
            out_s, err_s = p.communicate()
            try:
                with open(out, "r", errors="replace") as f:
                    text = f.read()
            except OSError:
                text = ""
        finally:
            for f in (out, hdr):
                try:
                    os.unlink(f)
                except OSError:
                    pass
        st = out_s.strip() or "000"
        with self.log_lock:
            self.http_log.write(
                "%s %s %s -> %s in %.1f s: %s %s\n"
                % (time.strftime("%H:%M:%S"), method, path, st, time.monotonic() - t0,
                   text[:300], err_s.strip()[:200])
            )
            self.http_log.flush()
        return int(st) if st.isdigit() else 0, text

    def upload(self, name, data=None, before=None, on_progress=None):
        """Uploads <pkg-dir>/<name> (or `data`) in a fresh web window (a discard refuses
        uploads until the window is opened again); (status, text). `before()` runs once the
        window is open, before the first request; `on_progress` as for `curl`."""
        self.web_close()
        s = self.web_open()
        if not s:
            return 0, "no web window"
        ip, code = self.code_of(s)
        if before:
            before()
        path = os.path.join(self.pkg, name)
        if data is not None:
            path = os.path.join(self.dir, ".upload-" + name)
            with open(path, "wb") as f:
                f.write(data)
        with open(path, "rb") as f:
            head = f.read(HEADER_LEN)
        total = os.path.getsize(path)
        hpath = os.path.join(self.dir, ".head")
        with open(hpath, "wb") as f:
            f.write(head)
        st, text = self.curl(ip, "POST", "/api/check", code, hpath, ["X-Content-Length: %d" % total])
        self.say("check %s: %d %s" % (name, st, text[:200]))
        # Past the device's own budget for an upload (4 KiB/s plus 60 s: 528 s for 1.9 MB), so
        # the device ends a slow upload first and answers.
        st, text = self.curl(ip, "POST", "/upload", code, path, timeout=600,
                             on_progress=on_progress)
        if st == 0 or (st == 400 and "did not complete" in text and data is None):
            # No answer at all (the transfer stalled), or the device's time for the upload ran
            # out on a slow WiFi link: reported, then tried once more in a fresh window.
            self.say("upload %s got no answer or ran out of time (%s); once more in a new window"
                     % (name, text[:80]))
            self.wait_state(lambda x: x["state"] != "Receiving", 120, 2, "the upload to end")
            self.web_close()
            s = self.web_open()
            if not s:
                return 0, "no web window"
            ip, code = self.code_of(s)
            if before:
                before()
            st, text = self.curl(ip, "POST", "/upload", code, path, timeout=600,
                                 on_progress=on_progress)
        return st, text

    # ---- the board ----------------------------------------------------------------------------

    def reflash_bench(self):
        self.say("reflashing the ota-bench image")
        self.con.close()
        p = subprocess.run(
            ["cargo", "xtask", "flash", "lilygo-tdeck", "companion", "--ota-bench", "--serial",
             self.mac],
            cwd=REPO, capture_output=True, text=True, env=child_env(),
        )
        with open(os.path.join(self.dir, "flash.log"), "a") as f:
            f.write(p.stdout + p.stderr)
        self.con.open()
        ok = p.returncode == 0 and self.bench_ready() is not None
        self.check(ok, "ota-bench image flashed and running")
        return ok

    def otadata(self, label):
        """Reads `otadata` (read-only; the chip resets twice). [(seq, state)] per copy."""
        self.con.close()
        out = os.path.join(self.dir, "otadata-%s.bin" % label)
        if os.path.exists(out):
            os.unlink(out)
        p = subprocess.run(
            ["espflash", "read-flash", "--non-interactive", "--skip-update-check", "--chip",
             "esp32s3", "--before", "default-reset", "--after", "hard-reset", "--port",
             self.con.path, "0xd000", "0x2000", out],
            capture_output=True, text=True, cwd=self.dir, timeout=120, env=child_env(),
        )
        self.con.open()
        if p.returncode != 0:
            self.say("otadata read failed: %s" % p.stderr.strip()[-200:])
            return None
        d = open(out, "rb").read()
        copies = []
        for off in (0, 0x1000):
            seq, = struct.unpack_from("<I", d, off)
            st, = struct.unpack_from("<I", d, off + 24)
            copies.append((seq, st))
        return copies


STATE_NAMES = {0: "NEW", 1: "PENDING_VERIFY", 2: "VALID", 3: "INVALID", 4: "ABORTED",
               0xFFFFFFFF: "UNDEFINED"}


def selected(copies):
    """The slot and state `otadata` selects: the copy with the highest valid sequence."""
    best = None
    for seq, st in copies or []:
        if seq in (0, 0xFFFFFFFF):
            continue
        if best is None or seq > best[0]:
            best = (seq, st)
    if best is None:
        return ("ota_0", "blank")
    return ("ota_%d" % ((best[0] - 1) % 2), STATE_NAMES.get(best[1], hex(best[1])))


def read_version(pkg_dir, name):
    with open(os.path.join(pkg_dir, name)) as f:
        return f.read().strip()


# ---- scenarios ------------------------------------------------------------------------------------


def sc_creds(r):
    ssid, psk = WIFI_SSID, WIFI_PSK
    if not ssid:
        die("EM_HIL_WIFI_SSID is not set (run through tdeck-ota.sh)")
    if r.bench_ready() is None:
        return r.check(False, "creds: bench console")
    first = r.con.command("wifi creds")
    replies = r.con.secret_lines(ssid, psk)
    del ssid, psk
    r.say("creds: %s / %s / %s" % (first, replies[0], replies[1]))
    line = r.con.wait(r"ota bench: WiFi settings saved", 10)
    r.check(line is not None and "Ok(())" in line, "creds saved through the update page's save",
            line or "no log line")
    s = r.state()
    r.check(s is not None and s.get("pwd_saved") == "true", "creds: a password is saved",
            redact(s["raw"]) if s else "")
    # The prefs take them on the mesh loop's next pass; a reboot proves they were kept.
    time.sleep(8)
    m = r.con.mark()
    r.con.command("reboot")
    r.check(r.con.wait(r"ESP-ROM", 30, since=m) is not None, "creds: rebooted")
    if r.bench_ready() is None:
        return r.check(False, "creds: back after the reboot")
    s = r.state()
    return r.check(s is not None and s.get("pwd_saved") == "true",
                   "creds kept across a reboot (prefs)", redact(s["raw"]) if s else "")


def boot_slot(r, since, timeout=120, nth=1):
    """The slot the bootloader loaded (its `nth` load after `since`, a line index)."""
    line = r.con.wait(r"Loaded app from partition at offset", timeout, since=since, nth=nth)
    if not line:
        return None
    return "ota_1" if "0x7e0000" in line else "ota_0" if "0x10000" in line else line


def wait_confirm_bench(r, what, timeout=120):
    s = r.wait_state(lambda x: x.get("on_trial") == "false", timeout, 5, "the confirmation")
    return r.check(s is not None, what, redact(s["raw"]) if s else "")


def sc_a(r):
    new_ver = read_version(r.pkg, "newer.version")
    if r.bench_ready() is None:
        return r.check(False, "a: bench running")
    s0 = r.state()
    r.say("a: before: %s" % redact(s0["raw"]))
    st, text = r.upload("signed-newer.ota")
    r.check(st == 202, "a: signed newer upload staged", "%d %s" % (st, text[:80]))
    s = r.wait_sheet()
    if not r.check(s is not None and s["ui_needs_code"] == "false" and "signed" in s["state_args"]
                   and "Greater" in s["state_args"], "a: the Update ready sheet (signed, newer)",
                   redact(s["raw"]) if s else ""):
        return False
    r.photo("sheet-signed")
    if not r.check(r.focus("RestartNow"), "a: focus on Restart now"):
        return False
    m = r.con.mark()
    r.key("enter")
    slot = boot_slot(r, m)
    r.check(slot is not None and slot != s0.get("slot"), "a: rebooted into the other slot",
            "booted %s (was %s)" % (slot, s0.get("slot")))
    v = r.ver()
    r.check(v is not None and new_ver in v, "a: `ver` shows the new image", str(v))
    t_boot = time.monotonic()
    od = r.otadata("a-early")
    sel = selected(od)
    r.check(sel[1] == "NEW", "a: on trial right after the boot", "otadata selects %s %s" % sel)
    # The read reset the board (a deliberate reset: not counted); the run starts again.
    v = r.ver()
    r.say("a: after the read: %s" % v)
    time.sleep(80)
    v = r.ver()
    od = r.otadata("a-late")
    sel = selected(od)
    r.check(sel[1] == "VALID" and sel[0] == slot, "a: confirmed after about 60 s",
            "otadata selects %s %s (%.0f s after the first boot)" % (sel + (time.monotonic() - t_boot,)))
    v = r.ver()
    r.check(v is not None and new_ver in v, "a: still the new image after the confirm", str(v))
    return r.reflash_bench()


def sc_b(r):
    new_ver = read_version(r.pkg, "newer.version")
    if r.bench_ready() is None:
        return r.check(False, "b: bench running")
    s0 = r.state()
    st, text = r.upload("signed-newer.ota")
    r.check(st == 202, "b: signed newer upload staged", "%d %s" % (st, text[:80]))
    s = r.wait_sheet()
    if not r.check(s is not None and s["ui_needs_code"] == "false", "b: the Update ready sheet",
                   redact(s["raw"]) if s else ""):
        return False
    if not r.check(r.focus("Later"), "b: focus on Later"):
        return False
    r.key("enter")
    s = r.wait_state(lambda x: x["state"] == "Activated", 20, 1, "Activated")
    r.check(s is not None and new_ver in s["state_args"] and s["slot"] == s0["slot"],
            "b: Later installs and keeps running the old image",
            redact(s["raw"]) if s else "")
    st, text = r.upload("signed-newer.ota")
    r.check(st in (409, 503), "b: a second upload is refused while one is installed",
            "%d %s" % (st, text[:80]))
    r.web_close()
    m = r.con.mark()
    r.say("b: restart with the CLI's `reboot`")
    r.con.command("reboot")
    slot = boot_slot(r, m)
    v = r.ver()
    r.check(slot is not None and slot != s0["slot"] and v is not None and new_ver in v,
            "b: the restart boots the installed image", "booted %s, %s" % (slot, v))
    time.sleep(80)
    od = r.otadata("b-late")
    sel = selected(od)
    r.check(sel == (slot, "VALID"), "b: confirmed", "otadata selects %s %s" % sel)
    return r.reflash_bench()


def sc_c(r):
    if r.bench_ready() is None:
        return r.check(False, "c: bench running")
    s0 = r.state()
    st, text = r.upload("signed-newer.ota")
    r.check(st == 202, "c: signed newer upload staged", "%d %s" % (st, text[:80]))
    s = r.wait_sheet()
    if not r.check(s is not None and s["ui_focus"] == "Discard", "c: the sheet opens on Discard",
                   redact(s["raw"]) if s else ""):
        return False
    r.key("enter")
    s = r.wait_state(lambda x: x["state"] in ("Idle", "Failed") and x["ui_decide"] is None, 20, 1,
                     "the discard")
    r.check(s is not None and s["slot"] == s0["slot"] and s["on_trial"] == "false",
            "c: discarded; same slot, nothing on trial", redact(s["raw"]) if s else "")
    r.web_close()
    m = r.con.mark()
    r.con.command("reboot")
    slot = boot_slot(r, m)
    s = r.bench_ready()
    return r.check(s is not None and slot == s0["slot"] and s["version"] == s0["version"],
                   "c: after a restart the same image runs",
                   "booted %s, %s" % (slot, redact(s["raw"]) if s else ""))


def custom_sheet(r, name, label, want_trust, want_newer):
    st, text = r.upload(name)
    r.check(st == 202, "d/%s: upload staged" % label, "%d %s" % (st, text[:80]))
    s = r.wait_sheet()
    ok = (s is not None and s["ui_needs_code"] == "true" and want_trust in s["state_args"]
          and want_newer in s["state_args"])
    r.check(ok, "d/%s: the Custom firmware sheet" % label, redact(s["raw"]) if s else "")
    return s if ok else None


def wrong_code(r, label, hex4):
    wrong = "%04x" % ((int(hex4, 16) + 0x1111) & 0xFFFF)
    r.type(wrong)
    s = r.state()
    r.check(s is not None and s["ui_miss"] == "true", "d/%s: a wrong code shows as wrong" % label,
            "typed %s" % wrong)
    r.focus("InstallRestart")
    r.key("enter")
    time.sleep(1.5)
    s = r.state()
    ok = s is not None and s["state"] == "AwaitDecision" and s["ui_decide"] is not None
    r.check(ok, "d/%s: Install & restart with the wrong code is refused" % label,
            redact(s["raw"]) if s else "")
    r.key("bksp", "bksp", "bksp", "bksp")
    # Back down to Discard, where the sheet started.
    r.key("down", "down", "down")


def sc_d(r):
    if r.bench_ready() is None:
        return r.check(False, "d: bench running")
    # Older (signed, our key): the custom sheet, a wrong code refused, then Discard.
    with open(os.path.join(r.pkg, "signed-older.ota"), "rb") as f:
        hex4 = image_sha(f.read())[:4]
    s = custom_sheet(r, "signed-older.ota", "older", "signed", "Less")
    if s:
        r.check(("hex4=%s" % hex4) in s["state_args"], "d/older: the device's hex4 is the file's",
                hex4)
        wrong_code(r, "older", hex4)
        r.key("esc")
        s = r.wait_state(lambda x: x["state"] != "AwaitDecision", 15, 1, "the discard")
        r.check(s is not None, "d/older: Esc discards", redact(s["raw"]) if s else "")
    # Foreign key: a wrong code refused, then the 120 s timeout discards.
    with open(os.path.join(r.pkg, "foreign.ota"), "rb") as f:
        hex4 = image_sha(f.read())[:4]
    s = custom_sheet(r, "foreign.ota", "foreign", "foreign", "")
    if s:
        wrong_code(r, "foreign", hex4)
        t0 = time.monotonic()
        s = r.wait_state(lambda x: x["state"] != "AwaitDecision", 150, 3, "the timeout")
        dt = time.monotonic() - t0
        r.check(s is not None and "timeout" in s["state_args"] and s["ui_decide"] is None,
                "d/foreign: undecided, discarded by the timeout",
                "%.0f s after the sheet; %s" % (dt + 2, redact(s["raw"]) if s else ""))
        r.key("wake")
    # Unsigned (the bench image): the right code installs and restarts.
    with open(os.path.join(r.pkg, "unsigned-bench.ota"), "rb") as f:
        hex4 = image_sha(f.read())[:4]
    s0 = r.state()
    s = custom_sheet(r, "unsigned-bench.ota", "unsigned", "unsigned", "")
    if not s:
        return False
    wrong_code(r, "unsigned", hex4)
    r.type(hex4)
    s = r.state()
    r.check(s is not None and s["ui_miss"] == "false" and s["ui_typed"] == hex4,
            "d/unsigned: the right code is taken", "typed %s" % hex4)
    r.photo("sheet-custom-unsigned")
    r.focus("InstallRestart")
    m = r.con.mark()
    r.key("enter")
    slot = boot_slot(r, m)
    s = r.bench_ready()
    r.check(s is not None and slot != s0["slot"] and s["slot"] == slot and s["on_trial"] == "true",
            "d/unsigned: installed and restarted into the other slot, on trial",
            "booted %s; %s" % (slot, redact(s["raw"]) if s else ""))
    return wait_confirm_bench(r, "d/unsigned: the new image confirms itself")


def wrong_of(code):
    """A code that is surely not `code`."""
    return "ZZZZZZZZ" if code.replace("-", "")[0] != "Z" else "YYYYYYYY"


def five_wrong(r, ip, code, label):
    """Five wrong codes from this host: four answered "Wrong code", the fifth shuts the host
    out; then the right code from it is refused too."""
    answers = []
    for _ in range(5):
        st, text = r.curl(ip, "GET", "/api/info", wrong_of(code))
        answers.append("%d %s" % (st, text.strip()))
    r.check(all(a.startswith("403 Wrong code") for a in answers[:4])
            and answers[4].startswith("403 Locked out"),
            "%s: five wrong codes refused, the fifth shuts this host out" % label,
            " | ".join(answers))
    st, text = r.curl(ip, "GET", "/api/status", code)
    r.check(st == 403 and text.startswith("Locked out"),
            "%s: the right code from this host is refused after that" % label,
            "%d %s" % (st, text.strip()))


def sc_e(r):
    if r.bench_ready() is None:
        return r.check(False, "e: bench running")
    r.web_close()
    s = r.web_open()
    if not s:
        return r.check(False, "e: web window")
    ip, code = r.code_of(s)
    st, text = r.curl(ip, "GET", "/api/info", code)
    r.check(st == 200, "e: the right code reads /api/info", "%d %s" % (st, text[:120]))
    five_wrong(r, ip, code, "e")
    time.sleep(2)
    s = r.state()
    ok = r.check(s is not None and s.get("web") == "open" and s.get("locked_out") == "false",
                 "e: one address alone does not close the window",
                 redact(s["raw"]) if s else "")
    # A new window forgets the address.
    r.web_close()
    s = r.web_open()
    if s:
        ip, code = r.code_of(s)
        st, text = r.curl(ip, "GET", "/api/info", code)
        ok = r.check(st == 200, "e: a new window takes this host again",
                     "%d %s" % (st, text[:80])) and ok
    r.web_close()
    return ok


def sc_m(r):
    """A burst of wrong codes never aborts an upload that passed the gate."""
    if r.bench_ready() is None:
        return r.check(False, "m: bench running")
    r.web_close()
    s = r.web_open()
    if not s:
        return r.check(False, "m: web window")
    ip, code = r.code_of(s)
    # A short custom package (the WiFi link may be too slow for a whole image within the
    # device's budget of 4 KiB/s plus 60 s), sent at 4 KiB/s at most: time for the wrong codes.
    path = os.path.join(r.dir, ".upload-small-custom.ota")
    with open(path, "wb") as f:
        f.write(small_custom(r.pkg))
    result = {}

    def send():
        result["up"] = r.curl(ip, "POST", "/upload", code, path, timeout=900, rate="4k",
                              progress=False)

    t = threading.Thread(target=send, daemon=True)
    t.start()
    s = r.wait_state(lambda x: x["state"] == "Receiving", 60, 1, "the upload to start")
    if not r.check(s is not None, "m: the upload runs", redact(s["raw"]) if s else ""):
        t.join()
        return False
    five_wrong(r, ip, code, "m")
    s = r.state()
    r.check(s is not None and s["state"] == "Receiving" and s.get("web") == "open",
            "m: the upload goes on with this host shut out", redact(s["raw"]) if s else "")
    reply = r.con.command("bench wrong 15", 10)
    r.check(reply is not None and "too many wrong codes on this network" in reply,
            "m: fifteen more from made-up addresses reach the window's total", str(reply))
    s = r.state()
    got0 = s["state_args"] if s else ""
    r.check(s is not None and s["state"] == "Receiving" and s.get("web") == "open"
            and s.get("locked_out") == "true",
            "m: the window waits for the upload running (open, locked out)",
            redact(s["raw"]) if s else "")
    time.sleep(20)
    s = r.state()
    r.check(s is not None and s["state"] in ("Receiving", "Verifying", "AwaitDecision")
            and s["state_args"] != got0,
            "m: the upload still makes progress", "%s -> %s" % (
                got0, s["state_args"] if s else None))
    t.join()
    st, text = result.get("up", (0, ""))
    r.check(st == 202, "m: the upload completes and is staged", "%d %s" % (st, text.strip()))
    s = r.wait_state(lambda x: x.get("web") == "closed", 15, 1, "the window to close")
    r.check(s is not None and s.get("locked_out") == "true",
            "m: then the window closes (too many wrong codes on the network)",
            redact(s["raw"]) if s else "")
    # The staged custom image is discarded on its sheet (Esc).
    s = r.wait_sheet(60)
    if s:
        r.photo("network-lockout-sheet")
        r.key("esc")
        s = r.wait_state(lambda x: x["state"] in ("Idle", "Failed") and x["ui_decide"] is None,
                         20, 1, "the discard")
    ok = r.check(s is not None, "m: discarded", redact(s["raw"]) if s else "")
    # Acknowledge the discard: the idle page then says why the window closed.
    s = r.page_fresh()
    if s and s["state"] == "Failed":
        r.key("enter")
    s = r.wait_state(lambda x: x["state"] == "Idle", 10, 1, "idle")
    ok = r.check(s is not None and s.get("web") == "closed" and s.get("locked_out") == "true",
                 "m: the page shows the window closed for wrong codes",
                 redact(s["raw"]) if s else "") and ok
    r.photo("network-lockout")
    return ok


def wait_dark(r, label, timeout=400):
    s = r.wait_state(lambda x: x["ui_lit"] == "false", timeout, 3, "the screen to go dark")
    return r.check(s is not None, "%s: the screen went dark" % label)


def sc_s(r):
    """The decision sheet lights a dark screen."""
    if r.bench_ready() is None:
        return r.check(False, "s: bench running")
    ok = True
    # The signed image whole; the custom one short (see `small_custom`), so its upload fits a
    # slow link. A whole upload that ran out of the device's time is tried once more.
    for name, label, data in (("signed-newer.ota", "s/signed", None),
                              ("small-custom.ota", "s/custom", small_custom(r.pkg))):
        for attempt in (1, 2):
            lit = []
            st, text = r.upload(name, data, before=lambda: wait_dark(r, label),
                                on_progress=lambda d: lit.append(d["ui_lit"]))
            if st != 400 or "did not complete" not in text or attempt == 2:
                break
            r.say("%s: the upload ran out of time on the WiFi link; once more" % label)
        r.check(st == 202, "%s: uploaded with the screen dark" % label,
                "%d %s; lit while receiving: %s" % (st, text.strip(), ",".join(lit) or "-"))
        # No key from here on: the sheet must light the screen by itself.
        s = r.wait_state(lambda x: x["ui_decide"] is not None, 30, 1, "the sheet")
        ok = r.check(s is not None and s["ui_lit"] == "true" and s["state"] == "AwaitDecision",
                     "%s: the sheet opens and the screen is lit" % label,
                     redact(s["raw"]) if s else "") and ok
        if not s:
            continue
        if label == "s/signed":
            time.sleep(2.0)
            r.photo("screen-off-sheet-signed")
            r.key("enter")
            s = r.wait_state(lambda x: x["state"] in ("Idle", "Failed") and x["ui_decide"] is None,
                             20, 1, "the discard")
            ok = r.check(s is not None, "%s: discarded" % label) and ok
            continue
        # The custom sheet keeps the screen lit until its two minutes run out.
        seen = []
        end = time.monotonic() + 150
        while time.monotonic() < end:
            x = r.state(1)
            if x and x["state"] != "AwaitDecision":
                s = x
                break
            if x:
                seen.append(x["ui_lit"])
            time.sleep(5)
        ok = r.check(bool(seen) and all(v == "true" for v in seen),
                     "%s: lit for the whole countdown" % label,
                     "%d readings: %s" % (len(seen), ",".join(sorted(set(seen))))) and ok
        ok = r.check(s is not None and "timeout" in s["state_args"],
                     "%s: the timeout discards it (seen)" % label,
                     redact(s["raw"]) if s else "") and ok
    r.web_close()
    return ok


def sc_qr(r):
    if r.bench_ready() is None:
        return r.check(False, "qr: bench running")
    s = r.web_open()
    if not s:
        return r.check(False, "qr: web window")
    r.photo("web-window")
    # Idle page with the window open: Check, Web upload, the address, Show QR code.
    r.page_fresh()
    r.key("down", "down", "enter")
    s = r.state()
    ok = r.check(s is not None and s["ui_sheet"] == "true", "qr: the QR sheet is up",
                 redact(s["raw"]) if s else "")
    r.photo("qr")
    r.key("esc")
    r.web_close()
    return ok


def sc_f(r):
    if r.bench_ready() is None:
        return r.check(False, "f: bench running")
    r.web_close()
    with open(os.path.join(r.pkg, "signed-newer.ota"), "rb") as f:
        pkg = bytearray(f.read())
    flipped = bytearray(pkg)
    at = HEADER_LEN + len(pkg[HEADER_LEN:]) // 2
    flipped[at] ^= 0x01
    st, text = r.upload("flipped.ota", bytes(flipped))
    s = r.wait_state(lambda x: x["state"] in ("Failed", "Idle"), 30, 1, "the failure")
    r.check(st == 400 and s is not None and "hash" in s["state_args"],
            "f: a flipped byte fails the checksum", "%d %s; %s" % (
                st, text.strip(), redact(s["raw"]) if s else ""))
    cut = bytes(pkg[: len(pkg) - 4096])
    st, text = r.upload("cut.ota", cut)
    s = r.state()
    r.check(st == 400 and s is not None and s["state"] != "AwaitDecision",
            "f: a cut package is refused", "%d %s; %s" % (st, text.strip(),
                                                          redact(s["raw"]) if s else ""))
    # Acknowledge the failure on the page.
    s = r.state()
    if s and s["state"] == "Failed":
        r.page_fresh()
        r.key("enter")
    s = r.wait_state(lambda x: x["state"] == "Idle", 10, 1, "idle")
    return r.check(s is not None and s["on_trial"] == "false", "f: nothing installed",
                   redact(s["raw"]) if s else "")


def sc_g(r):
    if r.bench_ready() is None:
        return r.check(False, "g: bench running")
    s0 = r.state()
    if s0["on_trial"] != "false":
        wait_confirm_bench(r, "g: the running image is confirmed first")
    with open(os.path.join(r.pkg, "unsigned-bench.ota"), "rb") as f:
        hex4 = image_sha(f.read())[:4]
    st, text = r.upload("unsigned-bench.ota")
    s = r.wait_sheet()
    if not s:
        return r.check(False, "g: the sheet")
    r.type(hex4)
    r.focus("InstallRestart")
    m = r.con.mark()
    r.key("enter")
    new_slot = boot_slot(r, m)
    s = r.bench_ready()
    r.check(s is not None and new_slot != s0["slot"] and s["on_trial"] == "true",
            "g: the new image runs on trial", "booted %s" % new_slot)
    for i in (1, 2):
        m = r.con.mark()
        r.say("g: `bench panic` %d" % i)
        r.con.command("bench panic", 2)
        slot = boot_slot(r, m, 60)
        r.say("g: after panic %d the bootloader loaded %s" % (i, slot))
        if i == 1:
            r.check(slot == new_slot, "g: the first failed boot stays on the new image",
                    str(slot))
            # The console answers again before the run counts as healthy (60 s).
            r.ver(60)
    # The boot check runs (and logs `reverted to`) before the USB console starts, so its line is
    # not seen; the evidence is the bootloader's: the new slot loaded, a software reset straight
    # away, then the old slot loaded.
    again = boot_slot(r, m, 60, nth=2)
    r.check(slot == new_slot and again == s0["slot"], "g: the boot check reverts",
            "after panic 2 loaded %s, then (software reset) %s" % (slot, again))
    m2 = r.con.mark()
    s = r.bench_ready()
    r.check(s is not None and s["slot"] == s0["slot"],
            "g: back on the old slot", redact(s["raw"]) if s else "")
    return wait_confirm_bench(r, "g: the old image runs confirmed", 30)


def sc_h(r):
    if r.bench_ready() is None:
        return r.check(False, "h: bench running")
    r.web_close()
    r.con.command("wifi off")
    time.sleep(3)
    base = r.con.command("wifi mem reset")
    r.say("h: BLE up, WiFi off: %s" % base)
    r.con.command("wifi sta")
    s = r.wait_state(lambda x: x["wifi"] == "Station", 60, 2, "the station")
    time.sleep(5)
    up = r.con.command("wifi mem")
    r.check(s is not None, "h: BLE and WiFi up", "%s" % up)
    frees = []
    for i in range(20):
        r.con.command("wifi off")
        r.wait_state(lambda x: x["wifi"] == "Off", 30, 1, "off")
        time.sleep(2)
        off = r.con.command("wifi mem")
        m = re.search(r"internal free=(\d+) low=(\d+)", off or "")
        if m:
            frees.append((int(m.group(1)), int(m.group(2))))
        r.con.command("wifi sta")
        x = r.wait_state(lambda x: x["wifi"] == "Station", 60, 1, "station")
        if x is None:
            r.check(False, "h: cycle %d joined" % (i + 1))
        r.say("h: cycle %d: off %s" % (i + 1, off))
    r.con.command("wifi off")
    time.sleep(3)
    end = r.con.command("wifi mem")
    r.say("h: after 20 cycles, WiFi off: %s" % end)
    if len(frees) >= 3:
        drift = frees[1][0] - frees[-1][0]
        r.check(drift <= 1024, "h: no leak over 20 WiFi cycles",
                "free with WiFi off: cycle 2 %d, cycle 20 %d (drift %d bytes), lowest %d" % (
                    frees[1][0], frees[-1][0], drift, min(l for _, l in frees)))
    return True


# ---- the update URL -------------------------------------------------------------------------------
#
# The URL scenarios serve packages from this host: plain HTTP on URL_HTTP_PORT and HTTPS (a
# self-signed certificate made per run in <run-dir>/.tls, removed at the end) on URL_HTTPS_PORT.
# Every URL carries a random per-run token in its path: the URL counts as a secret, so the token
# must appear in no log (`url_leaks`, run at the end of every run). The server logs the route
# and status only, never the path.

URL_HTTP_PORT = 8480
URL_HTTPS_PORT = 8443
# Bytes of the body sent before a stall or a cut (the header and some image).
URL_CUT = 24 * 1024
# How long a stalled response holds its connection silent (the device gives up after 15 s).
URL_STALL_S = 25


class UrlServer:
    """The packages the URL scenarios serve, and the routes that misbehave on purpose.

    Paths are /<token>/<route>/<name>:
        pkg       the file: 200 with Content-Length and a strong ETag; Range with a matching
                  If-Range gets 206
        r1        302 to pkg (an absolute path)
        r2        307 to r1 (an absolute URL)
        loop      302 to loop2, which redirects back
        missing   404
        stall     the first response stops after URL_CUT bytes and stays silent for
                  URL_STALL_S; a resume gets 206
        norange   the first response is cut after URL_CUT bytes; a resume gets the whole file
                  again (200, the same ETag)
        etag      the first response is cut; a resume finds the file changed (200, a new ETag)
        trunc     no ETag; the response is cut after URL_CUT bytes
        badlen    Content-Length 1000 bytes more than the file
    """

    def __init__(self, r, host_ip):
        import http.server
        import secrets
        import socketserver
        import ssl

        self.r = r
        self.ip = host_ip
        self.token = secrets.token_hex(12)
        self.files = {}
        self.seen = []
        self.lock = threading.Lock()
        tls_dir = os.path.join(r.dir, ".tls")
        os.makedirs(tls_dir, mode=0o700, exist_ok=True)
        cert, key = os.path.join(tls_dir, "cert.pem"), os.path.join(tls_dir, "key.pem")
        subprocess.run(
            ["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
             "-nodes", "-days", "2", "-subj", "/CN=tdeck-ota-test", "-keyout", key, "-out",
             cert, "-addext", "subjectAltName=IP:%s" % host_ip],
            check=True, capture_output=True, env=child_env(),
        )
        srv = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_a):  # the path holds the token: never logged
                pass

            def do_GET(self):  # noqa: N802 (the stdlib's name)
                srv.answer(self)

        class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
            daemon_threads = True
            allow_reuse_address = True

        self.http = Server(("0.0.0.0", URL_HTTP_PORT), Handler)
        self.http.scheme = "http"
        self.https = Server(("0.0.0.0", URL_HTTPS_PORT), Handler)
        self.https.scheme = "https"
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(cert, key)
        self.https.socket = ctx.wrap_socket(self.https.socket, server_side=True)
        for s in (self.http, self.https):
            threading.Thread(target=s.serve_forever, daemon=True).start()

    def close(self):
        for s in (self.http, self.https):
            s.shutdown()
            s.server_close()
        tls_dir = os.path.join(self.r.dir, ".tls")
        for f in os.listdir(tls_dir):
            os.unlink(os.path.join(tls_dir, f))
        os.rmdir(tls_dir)

    def url(self, scheme, route, name="f"):
        port = URL_HTTP_PORT if scheme == "http" else URL_HTTPS_PORT
        return "%s://%s:%d/%s/%s/%s" % (scheme, self.ip, port, self.token, route, name)

    def requests(self, route):
        with self.lock:
            return [x for x in self.seen if x[1] == route]

    def answer(self, h):
        scheme = h.server.scheme
        parts = h.path.split("/")
        if len(parts) != 4 or parts[1] != self.token:
            return self.send(h, scheme, "?", 404, b"")
        route, name = parts[2], parts[3]
        rng = h.headers.get("Range")
        if_range = h.headers.get("If-Range")
        with self.lock:
            self.seen.append((scheme, route, rng is not None, if_range is not None))
        here = "%s://%s:%d" % (scheme, self.ip, h.server.server_address[1])
        if route == "r1":
            return self.send(h, scheme, route, 302, b"",
                             {"Location": "/%s/pkg/%s" % (self.token, name)})
        if route == "r2":
            return self.send(h, scheme, route, 307, b"",
                             {"Location": "%s/%s/r1/%s" % (here, self.token, name)})
        if route == "loop":
            return self.send(h, scheme, route, 302, b"", {"Location": "/%s/loop2/%s" % (self.token, name)})
        if route == "loop2":
            return self.send(h, scheme, route, 302, b"", {"Location": "/%s/loop/%s" % (self.token, name)})
        data = self.files.get(name)
        if route == "missing" or data is None:
            return self.send(h, scheme, route, 404, b"not here\n")
        tag = '"%s"' % hashlib.sha256(data).hexdigest()[:16]
        if route == "badlen":
            return self.send(h, scheme, route, 200, data, {"ETag": tag},
                             length=len(data) + 1000)
        if route in ("pkg", "stall", "norange", "etag") and rng and route != "norange":
            m = re.fullmatch(r"bytes=(\d+)-", rng)
            if route == "etag":
                return self.send(h, scheme, route, 200, data, {"ETag": '"changed-0001"'})
            if m and if_range == tag and int(m.group(1)) < len(data):
                start = int(m.group(1))
                return self.send(h, scheme, route, 206, data[start:], {
                    "ETag": tag,
                    "Content-Range": "bytes %d-%d/%d" % (start, len(data) - 1, len(data)),
                })
            return self.send(h, scheme, route, 200, data, {"ETag": tag})
        if route == "norange" and rng:
            return self.send(h, scheme, route, 200, data, {"ETag": tag})
        if route == "stall":
            return self.send(h, scheme, route, 200, data, {"ETag": tag}, cut=URL_CUT,
                             hold=URL_STALL_S)
        if route in ("norange", "etag"):
            return self.send(h, scheme, route, 200, data, {"ETag": tag}, cut=URL_CUT)
        if route == "trunc":
            return self.send(h, scheme, route, 200, data, {}, cut=URL_CUT)
        return self.send(h, scheme, route, 200, data, {"ETag": tag})

    def send(self, h, scheme, route, status, body, headers=None, length=None, cut=None,
             hold=0):
        sent = 0
        try:
            h.send_response(status)
            for k, v in (headers or {}).items():
                h.send_header(k, v)
            h.send_header("Content-Length", str(len(body) if length is None else length))
            h.send_header("Connection", "close")
            h.end_headers()
            out = body if cut is None else body[:cut]
            # Small writes, so a check (which closes after the header) ends the response early.
            for i in range(0, len(out), 4096):
                h.wfile.write(out[i:i + 4096])
                sent += min(4096, len(out) - i)
            h.wfile.flush()
            if hold:
                time.sleep(hold)
        except OSError:
            pass
        h.close_connection = True
        with self.r.log_lock:
            self.r.http_log.write("%s url-server %s %s -> %d (%d of %d body bytes sent)\n" % (
                time.strftime("%H:%M:%S"), scheme, route, status, sent, len(body)))
            self.r.http_log.flush()


def url_server(r):
    """The run's URL server (started on first use): its host address is the one the board's
    network reaches."""
    if getattr(r, "urls", None) is None:
        import socket

        s = wifi_up(r)
        if s is None or not s.get("ip"):
            return None
        u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        u.connect((s["ip"], 9))
        host_ip = u.getsockname()[0]
        u.close()
        r.urls = UrlServer(r, host_ip)
        r.urls_token = r.urls.token
        r.urls.files["custom"] = small_custom(r.pkg, 48)
        with open(os.path.join(r.pkg, "signed-newer.ota"), "rb") as f:
            r.urls.files["signed"] = f.read()
        r.urls.files["junk"] = os.urandom(64 * 1024)
    return r.urls


def wifi_up(r):
    s = r.state()
    if s and s["wifi"] == "Station" and s.get("ip"):
        return s
    r.con.command("wifi sta")
    return r.wait_state(lambda x: x["wifi"] == "Station" and x.get("ip"), 90, 2, "the station")


def set_url(r, url, sha_hex):
    """Saves the update URL and expected hash (or none) through `ota url`; never logged."""
    first = r.con.command("ota url")
    replies = r.con.secret_lines(url.encode(), (sha_hex or "").encode())
    line = r.con.wait(r"ota bench: update URL saved", 10)
    ok = line is not None and "Ok(())" in line
    r.say("url: set (%s / %s / %s) %s" % (first, replies[0], replies[1],
                                          "saved" if ok else "NOT saved: %s" % line))
    time.sleep(1)
    return ok


def url_idle(r):
    """Back to the idle page: OK on a failure, Cancel on a check, Discard on a sheet."""
    for _ in range(4):
        s = r.state()
        if s is None:
            return None
        if s["state"] == "Idle" and s["ui_sheet"] != "true":
            return s
        if s["state"] == "AwaitDecision" and s["ui_decide"] is not None:
            # The sheet starts on Discard.
            r.key("esc")
            r.key("enter")
            time.sleep(2)
            continue
        if s["ui_sheet"] == "true":
            r.key("esc")
            continue
        s = r.page_fresh()
        if s is None:
            return None
        if s["state"] == "Failed":
            r.key("enter")
        elif s["state"] in ("Checked", "Checking", "Receiving"):
            r.key("down", "enter") if s["state"] == "Checked" else r.key("enter")
        time.sleep(1.5)
    s = r.state()
    return s if s and s["state"] == "Idle" else None


def url_check(r, timeout=120):
    """Check for update from the idle page; the state once the check ended."""
    s = r.page_fresh()
    if s is None or s["state"] != "Idle":
        return None
    r.key("enter")
    return r.wait_state(lambda x: x["state"] not in ("Idle", "Checking"), timeout, 2,
                        "the check to end")


def url_install(r, older_ask, timeout):
    """Install (or Install anyway, with its question) from Checked; the state once the download
    ended (a sheet, a failure)."""
    r.page_fresh()
    r.key("enter")
    if older_ask:
        s = r.wait_state(lambda x: x["ui_sheet"] == "true", 10, 1, "the older-version question")
        if s is None:
            return None
        r.key("up", "enter")

    def done(x):
        if x["ui_lit"] == "false":
            r.key("wake")
        return x["state"] in ("Failed", "Idle") or (
            x["state"] == "AwaitDecision" and x["ui_decide"] is not None)

    s = r.wait_state(done, timeout, 3, "the download to end")
    if s and s["state"] == "AwaitDecision":
        time.sleep(2)
        s = r.state() or s
    return s


def failed_with(s, reason, http=None):
    if s is None or s["state"] != "Failed":
        return False
    want = reason if http is None else "%s http=%d" % (reason, http)
    return s["state_args"] == want


def url_battery(r, scheme):
    """The refusals and the resume cases over `scheme` (http or https)."""
    t = "url-%s" % scheme
    if r.bench_ready() is None:
        return r.check(False, "%s: bench running" % t)
    srv = url_server(r)
    if srv is None:
        return r.check(False, "%s: the station is up" % t)
    url_idle(r)
    custom = srv.files["custom"]
    good = image_sha(custom)
    bad = "%064x" % (int(good, 16) ^ 1)

    def rs(s):
        return redact(s["raw"]) if s else "no state"

    # Signed newer, by its header only (the full download is url-signed-<scheme>).
    set_url(r, srv.url(scheme, "pkg", "signed"), None)
    s = url_check(r)
    r.check(s is not None and s["state"] == "Checked" and "signed" in s["state_args"]
            and "Greater" in s["state_args"], "%s: check finds the signed newer image" % t, rs(s))
    url_idle(r)

    # Unsigned with no saved hash, and with a wrong one: refused at the check.
    set_url(r, srv.url(scheme, "pkg", "custom"), None)
    s = url_check(r)
    r.check(failed_with(s, "signature"), "%s: unsigned without a saved hash refused" % t, rs(s))
    url_idle(r)
    set_url(r, srv.url(scheme, "pkg", "custom"), bad)
    s = url_check(r)
    r.check(failed_with(s, "signature"), "%s: unsigned with a wrong hash refused" % t, rs(s))
    url_idle(r)

    # Unsigned with the matching hash: downloads to the custom sheet (discarded).
    set_url(r, srv.url(scheme, "pkg", "custom"), good)
    s = url_check(r)
    ok = r.check(s is not None and s["state"] == "Checked" and "unsigned" in s["state_args"],
                 "%s: unsigned with the matching hash checks" % t, rs(s))
    if ok:
        if scheme == "https":
            r.con.command("wifi mem reset")
        s = url_install(r, True, 400)
        mem = r.con.command("wifi mem") if scheme == "https" else None
        r.check(s is not None and s["state"] == "AwaitDecision" and s["ui_needs_code"] == "true",
                "%s: unsigned with the matching hash reaches the custom sheet" % t, rs(s))
        if mem:
            m = re.search(r"internal free=(\d+) low=(\d+)", mem)
            r.check(m is not None and int(m.group(2)) >= 40 * 1024,
                    "%s: internal heap during the download with BLE up (low >= 40 KiB)" % t, mem)
        r.photo("url-custom-%s" % scheme)
    url_idle(r)

    # Redirects: one hop, two hops, a loop.
    for route, label in (("r1", "1 redirect"), ("r2", "2 redirects")):
        set_url(r, srv.url(scheme, route, "signed"), None)
        s = url_check(r)
        r.check(s is not None and s["state"] == "Checked" and "Greater" in s["state_args"],
                "%s: check through %s" % (t, label), rs(s))
        url_idle(r)
    set_url(r, srv.url(scheme, "loop", "signed"), None)
    s = url_check(r)
    n = len(srv.requests("loop")) + len(srv.requests("loop2"))
    r.check(failed_with(s, "http"), "%s: a redirect loop refused" % t,
            "%s; %d requests" % (rs(s), n))
    url_idle(r)

    # 404.
    set_url(r, srv.url(scheme, "missing", "signed"), None)
    s = url_check(r)
    r.check(failed_with(s, "http", 404), "%s: 404 refused with its status" % t, rs(s))
    url_idle(r)

    # Content-Length that does not match the package.
    set_url(r, srv.url(scheme, "badlen", "custom"), good)
    s = url_check(r)
    r.check(s is not None and s["state"] == "Failed", "%s: Content-Length mismatch refused" % t,
            rs(s))
    url_idle(r)

    # A stall, resumed with 206.
    set_url(r, srv.url(scheme, "stall", "custom"), good)
    s = url_check(r)
    if r.check(s is not None and s["state"] == "Checked", "%s: stall: checked" % t, rs(s)):
        before = len(srv.requests("stall"))
        s = url_install(r, True, 400)
        rq = srv.requests("stall")[before:]
        resumed = [x for x in rq if x[2] and x[3]]
        r.check(s is not None and s["state"] == "AwaitDecision" and s["ui_needs_code"] == "true"
                and resumed, "%s: a stall resumes with Range and If-Range (206) to the sheet" % t,
                "%s; %d requests, %d with Range+If-Range" % (rs(s), len(rq), len(resumed)))
    url_idle(r)

    # A server that ignores Range; a file that changes; a cut without an ETag.
    for route, reason, label in (("norange", "resume_refused", "a server ignoring Range"),
                                 ("etag", "changed", "a changed ETag"),
                                 ("trunc", "stalled", "a cut response without an ETag")):
        set_url(r, srv.url(scheme, route, "custom"), good)
        s = url_check(r)
        if r.check(s is not None and s["state"] == "Checked", "%s: %s: checked" % (t, route),
                   rs(s)):
            s = url_install(r, True, 400)
            r.check(failed_with(s, reason), "%s: %s refused (%s)" % (t, label, reason), rs(s))
        url_idle(r)

    # Not an image at all.
    set_url(r, srv.url(scheme, "pkg", "junk"), None)
    s = url_check(r)
    r.check(s is not None and s["state"] == "Failed", "%s: a file that is not a package" % t,
            rs(s))
    url_idle(r)
    return True


def sc_url_http(r):
    return url_battery(r, "http")


def sc_url_https(r):
    return url_battery(r, "https")


def url_signed(r, scheme):
    """The signed newer image over the URL: check, Install, Restart now, the new image runs;
    then the bench image goes back."""
    t = "url-signed-%s" % scheme
    new_ver = read_version(r.pkg, "newer.version")
    if r.bench_ready() is None:
        return r.check(False, "%s: bench running" % t)
    srv = url_server(r)
    if srv is None:
        return r.check(False, "%s: the station is up" % t)
    url_idle(r)
    s0 = r.state()
    set_url(r, srv.url(scheme, "r1", "signed"), None)
    s = url_check(r)
    if not r.check(s is not None and s["state"] == "Checked" and "Greater" in s["state_args"],
                   "%s: checked" % t, redact(s["raw"]) if s else ""):
        return False
    t0 = time.monotonic()
    r.con.command("wifi mem reset")
    s = url_install(r, False, 1800)
    mem = r.con.command("wifi mem")
    r.say("%s: download took %.0f s; %s" % (t, time.monotonic() - t0, mem))
    if not r.check(s is not None and s["ui_needs_code"] == "false" and "signed" in s["state_args"],
                   "%s: the Update ready sheet" % t, redact(s["raw"]) if s else ""):
        return False
    r.photo("url-signed-%s" % scheme)
    if not r.check(r.focus("RestartNow"), "%s: focus on Restart now" % t):
        return False
    m = r.con.mark()
    r.key("enter")
    slot = boot_slot(r, m)
    r.check(slot is not None and slot != s0.get("slot"), "%s: rebooted into the other slot" % t,
            "booted %s (was %s)" % (slot, s0.get("slot")))
    v = r.ver()
    r.check(v is not None and new_ver in v, "%s: `ver` shows the new image" % t, str(v))
    return r.reflash_bench()


def sc_url_signed_http(r):
    return url_signed(r, "http")


def sc_url_signed_https(r):
    return url_signed(r, "https")


def sc_url_dns(r):
    """A host name that does not resolve."""
    if r.bench_ready() is None:
        return r.check(False, "url-dns: bench running")
    if url_server(r) is None:
        return r.check(False, "url-dns: the station is up")
    url_idle(r)
    for scheme in ("http", "https"):
        set_url(r, "%s://no-such-host.invalid/%s/f.ota" % (scheme, r.urls.token), None)
        s = url_check(r)
        r.check(failed_with(s, "dns"), "url-dns: %s to a bogus host name" % scheme,
                redact(s["raw"]) if s else "")
        url_idle(r)
    return True


def sc_url_github(r):
    """A real fetch: a GitHub releases/latest/download URL redirects to the asset host; the file
    (not an EmberMesh package) is refused."""
    if r.bench_ready() is None:
        return r.check(False, "url-github: bench running")
    if url_server(r) is None:
        return r.check(False, "url-github: the station is up")
    url_idle(r)
    m = r.con.mark()
    set_url(r, "https://github.com/jqlang/jq/releases/latest/download/jq-linux-amd64", None)
    r.con.command("wifi mem reset")
    s = url_check(r, 180)
    mem = r.con.command("wifi mem")
    lo = re.search(r"internal free=(\d+) low=(\d+)", mem or "")
    r.check(lo is not None and int(lo.group(2)) >= 40 * 1024,
            "url-github: internal heap through the TLS fetches with BLE up (low >= 40 KiB)",
            str(mem))
    hops = r.con.wait(r"fetch: hop 2 \(https\)", 1, since=m)
    r.check(s is not None and s["state"] == "Failed" and s["state_args"] in (
        "not_package", "header", "board", "too_large"),
        "url-github: redirects followed over https, the file refused as not a valid image",
        "%s; second hop %s" % (redact(s["raw"]) if s else "", "seen" if hops else "NOT seen"))
    url_idle(r)
    set_url(r, "", None)
    return True


def url_leaks(r):
    """Whether the run's URL token reached any log (it must not)."""
    srv = getattr(r, "urls_token", None)
    if not srv:
        return True
    found = []
    for f in os.listdir(r.dir):
        p = os.path.join(r.dir, f)
        if os.path.isfile(p) and not f.startswith("."):
            with open(p, "rb") as fh:
                if srv.encode() in fh.read():
                    found.append(f)
    return r.check(not found, "the update URL is in no log", ", ".join(found) or "%d files" %
                   len(os.listdir(r.dir)))


SCENARIOS = {"creds": sc_creds, "a": sc_a, "b": sc_b, "c": sc_c, "d": sc_d, "e": sc_e,
             "m": sc_m, "s": sc_s, "f": sc_f, "g": sc_g, "h": sc_h, "qr": sc_qr,
             "url-http": sc_url_http, "url-https": sc_url_https,
             "url-signed-http": sc_url_signed_http, "url-signed-https": sc_url_signed_https,
             "url-dns": sc_url_dns, "url-github": sc_url_github}


def shot_main(args):
    """`shot [--allow-git] <MAC> [file.png]`: one picture of the UI as a PNG."""
    allow_git = "--allow-git" in args
    args = [a for a in args if a != "--allow-git"]
    if not args or len(args) > 2:
        die("usage: tdeck_ota.py shot [--allow-git] <MAC> [file.png]")
    mac = args[0]
    if not MAC_RE.match(mac):
        die("MAC must be AA:BB:CC:DD:EE:FF")
    reserved = None
    try:
        try:
            if len(args) == 2:
                path = tdeck_shot.check_output(args[1], allow_git)
            else:
                reserved = tdeck_shot.default_path()
                path = tdeck_shot.check_output(reserved, allow_git)
        except tdeck_shot.ShotError as e:
            die(str(e))
        except OSError as e:
            die("no place for the picture: %s" % e)
        # No console log: the board's other lines are not needed, and a log would be one more
        # place for a picture to land in.
        con = Console(mac, os.devnull)
        try:
            raw, page = tdeck_shot.take_shot(con, say=lambda t: sys.stderr.write("shot: %s\n" % t))
        except tdeck_shot.ShotRefused as e:
            sys.stderr.write("tdeck_ota.py: shot %s\n" % e)
            return 3
        except tdeck_shot.ShotError as e:
            sys.stderr.write("tdeck_ota.py: shot failed: %s\n" % e)
            return 1
        finally:
            con.close()
        try:
            tdeck_shot.write_png(path, raw)
        except OSError as e:
            sys.stderr.write("tdeck_ota.py: shot: cannot write %s: %s\n" % (path, e))
            return 1
        reserved = None
    finally:
        if reserved is not None:
            try:
                os.unlink(reserved)
            except OSError:
                pass
    print("shot: wrote %s (page %s)" % (path, page))
    return 0


def main(argv):
    global WIFI_SSID, WIFI_PSK
    # Read once, then out of the environment, so no program started here inherits them.
    WIFI_SSID = os.environ.pop("EM_HIL_WIFI_SSID", "").encode()
    WIFI_PSK = os.environ.pop("EM_HIL_WIFI_PSK", "").encode()
    if len(argv) >= 2 and argv[1] == "shot":
        return shot_main(argv[2:])
    if len(argv) < 5:
        die(__doc__)
    mac, run_dir, pkg_dir = argv[1], argv[2], argv[3]
    if not MAC_RE.match(mac):
        die("MAC must be AA:BB:CC:DD:EE:FF")
    os.makedirs(run_dir, exist_ok=True)
    r = Run(mac, run_dir, pkg_dir)
    try:
        for sc in argv[4:]:
            r.say("=== scenario %s ===" % sc)
            if sc == "reflash":
                r.reflash_bench()
                continue
            fn = SCENARIOS.get(sc)
            if fn is None:
                die("unknown scenario %s" % sc)
            try:
                fn(r)
            except Exception as e:  # keep going with the next scenario
                r.check(False, "%s raised %r" % (sc, e))
    finally:
        if getattr(r, "urls", None) is not None:
            r.urls.close()
        url_leaks(r)
        for f in os.listdir(run_dir):
            if f.startswith((".token-header", ".body", ".upload-", ".head")):
                try:
                    os.unlink(os.path.join(run_dir, f))
                except OSError:
                    pass
        r.con.close()
    r.say("done: %d failed checks" % r.fails)
    return 1 if r.fails else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
