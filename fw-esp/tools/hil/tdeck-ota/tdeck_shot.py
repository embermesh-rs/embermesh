#!/usr/bin/env python3
"""The host side of `ui shot` of the T-Deck's `ota-bench` image: takes the picture of what the UI
draws from the USB console and writes it as a PNG. Standard library only. `tdeck_ota.py shot`
runs it on the board's port (through `tdeck-ota.sh shot`); this file holds what can be tested
without a board (`test_shot.py`).

    tdeck_shot.py decode [--allow-git] <transcript.txt> <out.png>   a saved console capture

What the picture is: the UI's own drawing (`Ui::draw`), not the panel, the backlight or the
keyboard light. The device refuses, with a reply that says why, the pages and dialogs that can
show a secret (the backup passphrase, the update page with its web upload code, hotspot key and
Wi-Fi password form, the QR code, the Bluetooth PIN), and says "not available" when an app has
the display. The picture shows whatever the allowed pages show: messages, contact names and
positions, and anything typed or received, a password somebody wrote in a chat included. Keep it
out of shared logs, issues and commits (a path inside a git work tree is refused unless
`--allow-git` is given). This code never prints, logs or returns the picture data except into
the PNG file, which is created with mode 600.

The lines (format in `em-ui/src/shot.rs`):

    EMSHOT <seq:4 hex> <kind> <body> *<crc32:8 hex>

The CRC-32 covers everything before ` *`, from the mark on. Log lines of other tasks can land in
front of a line (the text is taken from the last mark) or in the middle of it (the checksum
fails and the line is asked for again). A transfer is a header (0), data lines (1..n) with the
run-length coded picture in Base64 chunks, and an end line (n+1) with a CRC-32 of the decoded
picture. Missing or damaged lines are asked for with `ui shot resend <list>`; a picture whose
CRC is wrong is taken again from the start.
"""

import base64
import binascii
import os
import re
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib

MARK = "EMSHOT"
WIDTH = 320
HEIGHT = 240
MAX_RLE = 96 * 1024  # the most coded bytes of a picture (`em_ui::shot::MAX_RLE`)
CHUNK = 72  # coded bytes in a data line
# `ui shot resend` takes at most this many ranges (the device's limit).
RANGES_MAX = 16

_ID = re.compile(r"[a-z0-9/_-]{1,40}")
_HEAD = re.compile(
    r"w=320 h=240 fmt=rle565 page=([a-z0-9/_-]{1,40}) bytes=([0-9]{1,6}) lines=([0-9]{1,4}) chunk=72"
)
_END = re.compile(r"lines=([0-9]{1,4}) bytes=([0-9]{1,6}) px_crc=([0-9A-F]{8})")
_B64 = re.compile(r"[A-Za-z0-9+/]{2,96}={0,2}")

# What each refusal id means, in the host's own words: nothing the device sends is shown as it
# came.
REASONS = {
    "passphrase": "the backup passphrase page can show the words",
    "ble-pin": "the Bluetooth PIN can be on this page",
    "update-page": "the update page can show the web upload code, the hotspot key or the Wi-Fi password",
    "qr-code": "the QR code carries the web upload code",
    "update-sheet": "the update sheet shows the update host or the uploader's address",
    "app": "an app has the display",
    "failed": "the picture could not be made",
}

_LINE = re.compile(r"EMSHOT ([0-9A-F]{4}) ([A-Z]) (.*?) \*([0-9A-F]{8})(?![0-9A-Fa-f])")


class ShotError(Exception):
    """The picture could not be taken."""


class ShotRefused(ShotError):
    """The device refused: `kind` is `R` (a page that can show a secret, also when the screen
    moved to one while the picture was being sent) or `N` (an app has the display, or no picture
    could be made). `reason` and `text` are safe to print: the id of a known reason and the
    host's own words for it, else the device's text through `ascii()`."""

    def __init__(self, kind, reason, text):
        super().__init__(text)
        self.kind = kind
        self.reason = reason
        self.text = text

    def __str__(self):
        if self.kind == "N":
            return "not available: %s" % self.text
        return "refused (%s): %s" % (self.reason, self.text)


_TAIL = re.compile(r" \*[0-9A-F]{8}\s*$")


def is_shot_line(text):
    """Whether a console line is part of a picture (it must never reach a log): it holds the
    mark, or it ends like a line of a picture whose start was spliced over. The device's replies
    to the `ui shot` commands never hold the mark."""
    return MARK + " " in text or _TAIL.search(text) is not None


def parse_line(text):
    """`(seq, kind, body)` of a console line that holds a good shot line, else None: the mark
    is missing, the line is cut or spliced, or the checksum does not hold."""
    at = text.rfind(MARK + " ")
    if at < 0:
        return None
    m = _LINE.match(text, at)
    if m is None:
        return None
    head = text[at : m.end(3)]
    if zlib.crc32(head.encode("ascii", "replace")) != int(m.group(4), 16):
        return None
    return int(m.group(1), 16), m.group(2), m.group(3)


def ranges_text(seqs):
    """`3,5-9` for a sorted list of sequence numbers (decimal), at most RANGES_MAX ranges: when
    there are more, the rest is left for the next round."""
    out = []
    i = 0
    while i < len(seqs) and len(out) < RANGES_MAX:
        j = i
        while j + 1 < len(seqs) and seqs[j + 1] == seqs[j] + 1:
            j += 1
        out.append(str(seqs[i]) if i == j else "%d-%d" % (seqs[i], seqs[j]))
        i = j + 1
    return ",".join(out)


def _fields(body):
    return dict(w.split("=", 1) for w in body.split() if "=" in w)


class Assembler:
    """Collects the lines of one picture, in any order, with repeats and damage."""

    def __init__(self):
        self.reset()
        self.damaged = 0

    def reset(self):
        self.head = None  # the header's fields
        self.head_body = None
        self.chunks = {}
        self.end = None  # the end line's fields
        self.denied = None  # (kind, reason, text) of an R or N line
        self.page = None

    def lines_expected(self):
        """The number of data lines, from the header or the end line, else None."""
        return None if self.head is None else self.head["lines"]

    def feed(self, text):
        """Takes a console line; True when it held a good line of a picture. Lines of the
        picture before its header are ignored (they are lost and asked for again). A line that
        has a good checksum and is wrong all the same is a ShotError."""
        got = parse_line(text)
        if got is None:
            if is_shot_line(text):
                self.damaged += 1
            return False
        seq, kind, body = got
        if kind in ("R", "N") and seq == 0:
            reason, _, words = body.partition(" ")
            if _ID.fullmatch(reason) and reason in REASONS:
                self.denied = (kind, reason, REASONS[reason])
            else:
                self.denied = (kind, ascii(reason)[:42], ascii(words)[:100])
            return True
        if kind == "H" and seq == 0:
            if self.head is not None and self.head_body != body:
                # Another picture began: the earlier lines are of an older request.
                self.reset()
            m = _HEAD.fullmatch(body)
            if m is None:
                raise ShotError("bad header line: %s" % ascii(body)[:100])
            page, nbytes, nlines = m.group(1), int(m.group(2)), int(m.group(3))
            if not 1 <= nbytes <= MAX_RLE or nlines != -(-nbytes // CHUNK):
                raise ShotError("bad header line: size %d bytes in %d lines" % (nbytes, nlines))
            self.head_body = body
            self.head = {"page": page, "bytes": nbytes, "lines": nlines}
            self.page = page
            return True
        if self.head is None:
            # Not the start of this attempt: an older picture's line, or the header was lost.
            return False
        n = self.head["lines"]
        if kind == "E":
            m = _END.fullmatch(body)
            if m is None:
                raise ShotError("bad end line: %s" % ascii(body)[:100])
            if (int(m.group(1)), int(m.group(2))) != (n, self.head["bytes"]) or seq != n + 1:
                raise ShotError("the end line does not match the header")
            self.end = {"lines": n, "bytes": self.head["bytes"], "px_crc": m.group(3)}
            return True
        if kind == "D":
            if not 1 <= seq <= n:
                raise ShotError("data line %d out of 1..%d" % (seq, n))
            if len(body) > 4 * (-(-CHUNK // 3)) or len(body) % 4 or _B64.fullmatch(body) is None:
                raise ShotError("data line %d is not Base64 of at most %d bytes" % (seq, CHUNK))
            self.chunks[seq] = body
            return True
        self.damaged += 1
        return False

    def complete(self):
        return self.head is not None and self.end is not None and not self.missing()

    def missing(self):
        """The sequence numbers still to get, sorted; None when the size is not known yet (no
        header)."""
        n = self.lines_expected()
        if n is None:
            return None
        miss = [s for s in range(1, n + 1) if s not in self.chunks]
        if self.end is None:
            miss.append(n + 1)
        return miss

    def resend_arg(self):
        """What follows `ui shot resend ` to get what is missing."""
        miss = self.missing()
        if not miss:
            return "all"
        return ranges_text(miss)

    def picture(self):
        """The decoded picture as RGB565 bytes (two per pixel, high byte first). Checks the
        header, the byte count and the picture's CRC-32; ShotError when anything is wrong."""
        if not self.complete():
            raise ShotError("the picture is not complete")
        h = self.head
        n = h["lines"]
        try:
            coded = b"".join(base64.b64decode(self.chunks[s], validate=True) for s in range(1, n + 1))
        except (binascii.Error, ValueError) as e:
            raise ShotError("a data line is not Base64: %s" % e)
        if len(coded) != h["bytes"]:
            raise ShotError("the coded picture has %d bytes, expected %d" % (len(coded), h["bytes"]))
        raw = decode_rle(coded)
        if zlib.crc32(raw) != int(self.end["px_crc"], 16):
            raise ShotError("the picture's CRC does not match")
        return raw


def decode_rle(coded):
    """The run-length coding of `em-ui/src/shot.rs`: a first byte below 0x80 starts `c+1`
    literal pixels, 0x80 and above one pixel repeated `c-0x80+2` times. Pixels are two bytes."""
    want = WIDTH * HEIGHT * 2
    out = bytearray()
    i = 0
    n = len(coded)
    while i < n:
        c = coded[i]
        i += 1
        if c < 0x80:
            k = (c + 1) * 2
            if i + k > n:
                raise ShotError("the coded picture is cut")
            out += coded[i : i + k]
            i += k
        else:
            if i + 2 > n:
                raise ShotError("the coded picture is cut")
            out += coded[i : i + 2] * (c - 0x80 + 2)
            i += 2
        if len(out) > want:
            raise ShotError("the coded picture has too many pixels")
    if len(out) != want:
        raise ShotError("the coded picture has %d pixels, expected %d" % (len(out) // 2, WIDTH * HEIGHT))
    return bytes(out)


def rgb565_to_rgb8(raw):
    """RGB565 (high byte first) to RGB888, with the same expansion as the simulator's."""
    r5 = [(v << 3) | (v >> 2) for v in range(32)]
    g6 = [(v << 2) | (v >> 4) for v in range(64)]
    out = bytearray(len(raw) // 2 * 3)
    j = 0
    for i in range(0, len(raw), 2):
        v = (raw[i] << 8) | raw[i + 1]
        out[j] = r5[v >> 11]
        out[j + 1] = g6[(v >> 5) & 63]
        out[j + 2] = r5[v & 31]
        j += 3
    return bytes(out)


def png_bytes(width, height, rgb):
    """A PNG (8-bit RGB, no filter) of `rgb` pixels."""
    assert len(rgb) == width * height * 3

    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))

    rows = b"".join(b"\x00" + rgb[y * width * 3 : (y + 1) * width * 3] for y in range(height))
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(rows, 6))
        + chunk(b"IEND", b"")
    )


def resolve_path(path):
    """`path` with its folder resolved once: the folder's links are followed (a `..` after a link
    is taken in the folder the link leads to), the file name is kept as given. A link as the
    last component is not followed: the file replaces it. ShotError for a name that is no file."""
    name = os.path.basename(path)
    if name in ("", ".", ".."):
        raise ShotError("%r is not a file name" % path)
    return os.path.join(os.path.realpath(os.path.dirname(path) or "."), name)


def write_png(path, raw565):
    """Writes the picture to `path` (mode 600: it may show messages and names), through a
    temporary file in the same, once resolved, folder, so a cut run leaves no half file. A link
    at `path` is replaced, not followed."""
    data = png_bytes(WIDTH, HEIGHT, rgb565_to_rgb8(raw565))
    path = resolve_path(path)
    fd, tmp = tempfile.mkstemp(prefix=".shot-", suffix=".tmp", dir=os.path.dirname(path))
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


class ShotLines:
    """The picture lines the console reader takes out of the stream: kept in memory only, never
    in the console log. One reader thread puts, the shot taker gets."""

    def __init__(self):
        self.cv = threading.Condition()
        self.items = []
        self.count = 0

    def put(self, text):
        with self.cv:
            self.items.append(text)
            self.count += 1
            self.cv.notify_all()

    def clear(self):
        with self.cv:
            self.items = []

    def take(self, timeout):
        """All lines now queued, waiting up to `timeout` seconds for the first."""
        end = time.monotonic() + timeout
        with self.cv:
            while not self.items:
                left = end - time.monotonic()
                if left <= 0:
                    return []
                self.cv.wait(left)
            out, self.items = self.items, []
            return out


def take_shot(con, say=None, tries=3, rounds=4, idle=1.5, first=6.0, total=45.0):
    """Takes one picture over `con` (a console with `command(line, timeout)`, `shots` (a
    ShotLines) and nothing else needed). Returns `(rgb565 bytes, page id)`.

    Raises ShotRefused when the device refuses or cuts the transfer (never retried: the screen is
    a page that can show a secret), ShotError when no good picture came after `tries` tries.
    Lines that are lost or damaged are asked for again, `rounds` times; a picture whose CRC is
    wrong is taken again from the start. The device starts within about half a second of the
    request (`first` seconds are waited for the first line, `idle` between lines).
    """
    say = say or (lambda text: None)
    why = "no answer"
    for attempt in range(1, tries + 1):
        con.shots.clear()
        reply = con.command("ui shot", 5)
        if reply is None or not reply.startswith("OK"):
            why = "the console answered %r" % (reply,)
            say("shot try %d: %s" % (attempt, why))
            continue
        asm = Assembler()
        began = time.monotonic()
        end = began + total
        asked = 0
        while True:
            got = con.shots.take(idle)
            for text in got:
                asm.feed(text)
            if asm.denied is not None:
                kind, reason, text = asm.denied
                raise ShotRefused(kind, reason, text)
            if asm.complete():
                break
            if got and asm.end is None:
                # Still flowing.
                if time.monotonic() < end:
                    continue
            if asm.missing() is None and time.monotonic() < began + first:
                # Nothing yet: the device has not started (the UI takes a request within half a
                # second, and renders the strips before the first line).
                continue
            if asked >= rounds or time.monotonic() >= end:
                break
            asked += 1
            arg = asm.resend_arg()
            say("shot try %d: asking again for %s (%d damaged so far)" % (attempt, arg, asm.damaged))
            r = con.command("ui shot resend " + arg, 5)
            if r is not None and r.startswith("ERR"):
                # The device holds no picture (it timed out, or a refused page dropped it).
                # Lines that came before the answer go first: a refusal among them is final.
                for text in con.shots.take(0.3):
                    asm.feed(text)
                if asm.denied is not None:
                    kind, reason, text = asm.denied
                    raise ShotRefused(kind, reason, text)
                break
        if not asm.complete():
            why = "lost lines: %s" % (asm.resend_arg() if asm.missing() is not None else "no header")
            say("shot try %d: %s" % (attempt, why))
            continue
        try:
            raw = asm.picture()
        except ShotError as e:
            why = str(e)
            say("shot try %d: %s" % (attempt, why))
            continue
        # The picture is in hand; a `done` that is lost only leaves it to the device's own timer.
        for k in range(3):
            r = con.command("ui shot done", 5)
            if r is not None and r.startswith("OK"):
                break
            time.sleep(0.2)
        else:
            say("warning: `ui shot done` was not answered with OK (%r); the device drops the picture itself" % (r,))
        say("shot: %d data lines, %d damaged lines seen, page %s" % (asm.lines_expected(), asm.damaged, asm.page))
        return raw, asm.page
    raise ShotError("no picture after %d tries (%s)" % (tries, why))


def default_dir():
    """The directory for pictures when the caller gives none: a private folder of the user's own
    (not a link, not somebody else's), else a new one from `mkdtemp`. Outside any git work tree
    (a picture may show messages and names, and must not end up in a commit). OSError when no
    folder can be had."""
    base = os.environ.get("XDG_RUNTIME_DIR") or tempfile.gettempdir()
    d = os.path.join(base, "embermesh-shots-%d" % os.getuid())
    try:
        os.mkdir(d, 0o700)
    except FileExistsError:
        pass
    except OSError:
        d = None
    if d is not None:
        try:
            st = os.lstat(d)
            ok = stat.S_ISDIR(st.st_mode) and st.st_uid == os.getuid()
        except OSError:
            ok = False
        if ok:
            os.chmod(d, 0o700)
        else:
            d = None
    if d is None:
        d = tempfile.mkdtemp(prefix="embermesh-shots-")
    if inside_git(d):
        raise ShotError("%s is inside a git work tree; give a file outside it" % d)
    return d


def _git_env():
    """The environment for git: the user's language and `GIT_*` variables (a `GIT_DIR` would
    point it somewhere else) do not count."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env["LC_ALL"] = "C"
    env["GIT_OPTIONAL_LOCKS"] = "0"
    return env


def inside_git(path):
    """Whether `path` is inside a git work tree. A folder with no `.git` in it or above it is
    not, and git is not asked (so a missing git does not matter there). Otherwise git decides;
    ShotError when it cannot (git missing, no answer, an unreadable repository, dubious
    ownership): the answer is not "no"."""
    here = os.path.realpath(path)
    while True:
        if os.path.lexists(os.path.join(here, ".git")):
            break
        up = os.path.dirname(here)
        if up == here:
            return False
        here = up
    try:
        r = subprocess.run(
            ["git", "-C", path, "rev-parse", "--is-inside-work-tree"],
            capture_output=True,
            text=True,
            timeout=10,
            env=_git_env(),
        )
    except (OSError, subprocess.SubprocessError) as e:
        raise ShotError("cannot tell whether %s is inside a git work tree (git: %s)" % (path, e))
    if r.returncode == 0:
        # `true`: in the work tree; `false`: inside the git directory itself. Neither is a place.
        return True
    if "not a git repository" in r.stderr:
        return False
    raise ShotError(
        "cannot tell whether %s is inside a git work tree (git: %s); give --allow-git to go on"
        % (path, ascii(r.stderr.strip())[:100])
    )


def check_output(path, allow_git=False):
    """Checks where a picture is going before the board is asked: the folder exists, and is not
    inside a git work tree unless `allow_git`. Returns the path with its folder resolved: use
    that one from here on. ShotError says what is wrong."""
    path = resolve_path(path)
    folder = os.path.dirname(path)
    if not os.path.isdir(folder):
        raise ShotError("no folder %s" % folder)
    if not allow_git and inside_git(folder):
        raise ShotError(
            "%s is inside a git work tree and the picture can show messages and names; "
            "give a file outside it, or --allow-git" % folder
        )
    return path


def default_path():
    """A new name in the default folder, reserved (created empty, mode 600, never an existing
    file) so two captures in one second do not meet. The caller removes it if no picture comes."""
    d = default_dir()
    base = time.strftime("tdeck-%Y%m%d-%H%M%S")
    for k in range(1000):
        path = os.path.join(d, "%s%s.png" % (base, "" if k == 0 else "-%d" % k))
        try:
            os.close(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
        except FileExistsError:
            continue
        return path
    raise ShotError("no free name in %s" % d)


def decode_transcript(text_lines, say=None):
    """The picture of saved console lines (the whole capture, other lines allowed)."""
    asm = Assembler()
    for t in text_lines:
        asm.feed(t)
    if asm.denied is not None:
        raise ShotRefused(*asm.denied)
    if not asm.complete():
        raise ShotError("the capture is not a whole picture (missing: %s)" % (asm.resend_arg(),))
    return asm.picture(), asm.page


def main(argv):
    args = [a for a in argv[1:] if a != "--allow-git"]
    if len(args) == 3 and args[0] == "decode":
        try:
            out = check_output(args[2], allow_git=len(args) != len(argv) - 1)
            with open(args[1], "r", encoding="utf-8", errors="replace") as f:
                raw, page = decode_transcript(f.read().splitlines())
            write_png(out, raw)
        except ShotError as e:
            sys.stderr.write("tdeck_shot.py: %s\n" % e)
            return 3 if isinstance(e, ShotRefused) else 1
        except OSError as e:
            sys.stderr.write("tdeck_shot.py: %s\n" % e)
            return 1
        print("wrote %s (page %s)" % (out, page))
        return 0
    sys.stderr.write(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
