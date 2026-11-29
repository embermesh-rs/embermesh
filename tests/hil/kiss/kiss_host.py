#!/usr/bin/env python3
"""Minimal KISS-modem host for the EmberMesh / ZephCore KISS firmware (termios, no pyserial).

Usage:  python3 -I kiss_host.py [--port /dev/ttyACM0 | --serial-substr <SERIAL>] [--advert-name NAME]
                                [--rx-seconds N] [--test-radio FREQ_MHZ,BW_KHZ,SF,CR] [tests...]
Test channel: required (except for `touch`), from --test-radio or the environment variable
EMBERMESH_TEST_RADIO, e.g. EMBERMESH_TEST_RADIO="<freq MHz>,<bw kHz>,<sf>,<cr>". There is no
default: choose a channel that is legal in your region and not the live mesh.
Tests (default: all but touch): ping identity radio rx tx crypto recover touch
Never prints private data: only public key prefixes, lengths and pass/fail.
The `touch` test performs a 1200-baud touch (device drops into the UF2 bootloader).
"""
import glob, hashlib, os, select, struct, sys, termios, time

FEND, FESC, TFEND, TFESC = 0xC0, 0xDB, 0xDC, 0xDD
CMD_DATA, CMD_HW = 0x00, 0x06
HW = dict(IDENTITY=1, RANDOM=2, VERIFY=3, SIGN=4, ENCRYPT=5, DECRYPT=6, KEYEX=7, HASH=8, SET_RADIO=9,
          SET_TXP=10, GET_RADIO=11, GET_TXP=12, RSSI=13, BUSY=14, AIRTIME=15, NOISE=16, VERSION=17,
          STATS=18, BATT=19, TEMP=20, SENSORS=21, NAME=22, PING=23, REBOOT=24)
# The only radio preset the harness ever sets: the user-chosen test channel (never the live mesh
# preset). No default: set by set_test_radio() from --test-radio or EMBERMESH_TEST_RADIO.
TEST_FREQ = TEST_BW = TEST_SF = TEST_CR = TEST_PRESET = None


def parse_test_radio(spec):
    """Parses "freq_mhz,bw_khz,sf,cr" into (freq_hz, bw_hz, sf, cr); exits on a bad spec."""
    try:
        f, b, sf, cr = spec.split(",")
        out = (round(float(f) * 1e6), round(float(b) * 1e3), int(sf), int(cr))
    except ValueError:
        sys.exit(f"bad test radio {spec!r}: expected FREQ_MHZ,BW_KHZ,SF,CR")
    if out[0] <= 0 or out[1] <= 0 or not 5 <= out[2] <= 12 or not 5 <= out[3] <= 8:
        sys.exit(f"bad test radio {spec!r}: out of range")
    return out


def set_test_radio(spec):
    global TEST_FREQ, TEST_BW, TEST_SF, TEST_CR, TEST_PRESET
    if not spec:
        sys.exit("no test radio channel given. Choose a test channel that is legal in your region "
                 "(not the live mesh) and pass --test-radio FREQ_MHZ,BW_KHZ,SF,CR or set "
                 "EMBERMESH_TEST_RADIO to the same.")
    TEST_PRESET = parse_test_radio(spec)
    TEST_FREQ, TEST_BW, TEST_SF, TEST_CR = TEST_PRESET
RESP_OK, RESP_ERR, RESP_TXDONE, RESP_RXMETA = 0xF0, 0xF1, 0xF8, 0xF9
ERR = dict(INVALID_LENGTH=1, INVALID_PARAM=2, NO_CALLBACK=3, MAC_FAILED=4, UNKNOWN_CMD=5,
           ENCRYPT_FAILED=6, TX_BUSY=7)


def esc(b):
    out = bytearray()
    for x in b:
        if x == FEND: out += bytes([FESC, TFEND])
        elif x == FESC: out += bytes([FESC, TFESC])
        else: out.append(x)
    return bytes(out)


def frame(ftype, data=b""):
    return bytes([FEND]) + esc(bytes([ftype]) + data) + bytes([FEND])


def hwframe(sub, data=b""):
    return frame(CMD_HW, bytes([sub]) + data)


class Modem:
    def __init__(self, path):
        self.fd = os.open(path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
        a = termios.tcgetattr(self.fd)
        a[0] = a[1] = a[3] = 0
        a[2] |= termios.CLOCAL | termios.CREAD
        a[4] = a[5] = termios.B115200
        termios.tcsetattr(self.fd, termios.TCSANOW, a)
        self.buf = bytearray(); self.inframe = False; self.cur = bytearray(); self.esc = False
        self.queue = []  # decoded (type, data)

    def close(self): os.close(self.fd)

    def send_raw(self, b):
        while b:
            try:
                n = os.write(self.fd, b); b = b[n:]
            except BlockingIOError:
                select.select([], [self.fd], [], 0.5)

    def pump(self, timeout=0.2):
        r, _, _ = select.select([self.fd], [], [], timeout)
        if not r: return
        try: d = os.read(self.fd, 4096)
        except BlockingIOError: return
        for x in d:
            if x == FEND:
                if self.inframe and self.cur: self.queue.append((self.cur[0], bytes(self.cur[1:])))
                self.inframe = True; self.cur = bytearray(); self.esc = False
            elif not self.inframe: continue
            elif self.esc:
                self.cur.append({TFEND: FEND, TFESC: FESC}.get(x, x)); self.esc = False
            elif x == FESC: self.esc = True
            else: self.cur.append(x)

    def next(self, pred=None, timeout=3.0):
        end = time.time() + timeout
        while True:
            for i, f in enumerate(self.queue):
                if pred is None or pred(f): return self.queue.pop(i)
            left = end - time.time()
            if left <= 0: return None
            self.pump(min(left, 0.2))

    def hw(self, sub, data=b"", timeout=3.0):
        """Send a hardware command, return (resp_sub, data) of the matching reply."""
        self.send_raw(hwframe(sub, data))
        f = self.next(lambda f: f[0] == CMD_HW and len(f[1]) >= 1 and f[1][0] in (sub | 0x80, RESP_OK, RESP_ERR), timeout)
        return None if f is None else (f[1][0], f[1][1:])

    def drain(self): self.pump(0.3); self.queue.clear()


def find_port(substr):
    p = glob.glob(f"/dev/serial/by-id/*{substr}*")
    if not p: sys.exit(f"no port matching {substr}")
    return p[0]


results = []
def check(name, ok, info=""):
    results.append((name, ok)); print(("PASS " if ok else "FAIL ") + name + (f"  [{info}]" if info else ""))
    return ok


def build_advert(pub, sign, name, ts):
    """Zero-hop (route DIRECT) ADVERT, type chat with name. sign(msg)->64 bytes."""
    app = bytes([0x81]) + name.encode()  # ADV_TYPE_CHAT | HAS_NAME
    msg = pub + struct.pack("<I", ts) + app
    sig = sign(msg)
    payload = pub + struct.pack("<I", ts) + sig + app
    header = (4 << 2) | 2  # payload ADVERT, route DIRECT
    return bytes([header, 0]) + payload


def t_ping(m):
    r = m.hw(HW["PING"]); check("PING", r == (HW["PING"] | 0x80, b""), str(r and r[0]))
    r = m.hw(HW["VERSION"]); check("GET_VERSION", r is not None and len(r[1]) == 2, str(r and r[1].hex()))
    r = m.hw(HW["NAME"]); check("GET_DEVICE_NAME", r is not None and r[0] == (HW["NAME"] | 0x80), str(r and r[1][:24]))
    r = m.hw(HW["BATT"]); check("GET_BATTERY", r is not None and len(r[1]) == 2, str(r and struct.unpack('<H', r[1])))
    r = m.hw(HW["TEMP"]); check("GET_MCU_TEMP", r is not None and len(r[1]) == 2, str(r and struct.unpack('<h', r[1])))
    r = m.hw(HW["STATS"]); check("GET_STATS", r is not None and len(r[1]) == 12, str(r and struct.unpack('<3I', r[1])))
    r = m.hw(HW["RANDOM"], b"\x10"); check("GET_RANDOM 16", r is not None and len(r[1]) == 16)
    r = m.hw(HW["RANDOM"], b"\x00"); check("GET_RANDOM 0 -> INVALID_PARAM", r == (RESP_ERR, bytes([ERR["INVALID_PARAM"]])), str(r))
    r = m.hw(HW["RSSI"]); check("GET_CURRENT_RSSI answers", r is not None, str(r and (r[0], r[1].hex())))
    r = m.hw(HW["NOISE"]); check("GET_NOISE_FLOOR", r is not None and len(r[1]) == 2, str(r and struct.unpack('<h', r[1])))
    r = m.hw(HW["BUSY"]); check("IS_CHANNEL_BUSY", r is not None and len(r[1]) == 1)
    r = m.hw(HW["AIRTIME"], b"\x20"); check("GET_AIRTIME", r is not None and len(r[1]) == 4, str(r and struct.unpack('<I', r[1])))
    r = m.hw(0x7E); check("unknown hw cmd -> UNKNOWN_CMD", r == (RESP_ERR, bytes([ERR["UNKNOWN_CMD"]])), str(r))


def get_identity(m):
    r = m.hw(HW["IDENTITY"])
    return r[1] if r and len(r[1]) == 32 else None


def t_identity(m, expect_not=None):
    pub = get_identity(m)
    check("GET_IDENTITY 32 bytes", pub is not None, pub and pub[:4].hex() + "..")
    if pub and expect_not:
        check("identity differs from server key", pub.hex() != expect_not.lower())
    return pub


def t_radio(m):
    r = m.hw(HW["SET_RADIO"], struct.pack("<IIBB", *TEST_PRESET))
    check("SET_RADIO mesh preset", r == (RESP_OK, b""), str(r))
    r = m.hw(HW["GET_RADIO"])
    check("GET_RADIO round trip", r is not None and struct.unpack("<IIBB", r[1]) == TEST_PRESET,
          str(r and struct.unpack("<IIBB", r[1])))
    for label, a in [("sf 4", (TEST_FREQ, TEST_BW, 4, TEST_CR)), ("sf 13", (TEST_FREQ, TEST_BW, 13, TEST_CR)),
                     ("cr 4", (TEST_FREQ, TEST_BW, TEST_SF, 4)), ("cr 9", (TEST_FREQ, TEST_BW, TEST_SF, 9)),
                     ("freq 0", (0, TEST_BW, TEST_SF, TEST_CR)), ("bw 0", (TEST_FREQ, 0, TEST_SF, TEST_CR)),
                     ("freq max", (0xFFFFFFFF, TEST_BW, TEST_SF, TEST_CR))]:
        r = m.hw(HW["SET_RADIO"], struct.pack("<IIBB", *a))
        check(f"SET_RADIO {label} -> INVALID_PARAM", r == (RESP_ERR, bytes([ERR["INVALID_PARAM"]])), str(r))
    r = m.hw(HW["SET_RADIO"], b"\x01\x02")
    check("SET_RADIO short -> INVALID_LENGTH", r == (RESP_ERR, bytes([ERR["INVALID_LENGTH"]])), str(r))
    r = m.hw(HW["GET_RADIO"])
    check("GET_RADIO unchanged after bad sets", r is not None and struct.unpack("<IIBB", r[1]) == TEST_PRESET)


def t_rx(m, seconds):
    print(f"-- waiting up to {seconds}s for a DATA frame (trigger an advert from the app now)")
    f = m.next(lambda f: f[0] == CMD_DATA, seconds)
    if not check("RX DATA frame received", f is not None): return
    pkt = f[1]
    meta = m.next(lambda f: f[0] == CMD_HW and f[1][:1] == bytes([RESP_RXMETA]), 2.0)
    check("RX_META follows DATA", meta is not None and len(meta[1]) == 3,
          meta and f"snr_q4={struct.unpack('b', meta[1][1:2])[0]} rssi={struct.unpack('b', meta[1][2:3])[0]}")
    ptype = (pkt[0] >> 2) & 0xF
    print(f"   packet len={len(pkt)} header=0x{pkt[0]:02x} payload_type={ptype}")


def t_crypto(m, own_pub):
    sig_msg = b"hil-kiss-sign-test"
    r = m.hw(HW["SIGN"], sig_msg)
    sig = r[1] if r and len(r[1]) == 64 else None
    check("SIGN 64 bytes", sig is not None)
    if sig:
        r = m.hw(HW["VERIFY"], own_pub + sig + sig_msg); check("VERIFY good sig -> 1", r is not None and r[1] == b"\x01", str(r and r[1].hex()))
        bad = bytes([sig[0] ^ 1]) + sig[1:]
        r = m.hw(HW["VERIFY"], own_pub + bad + sig_msg); check("VERIFY bad sig -> 0", r is not None and r[1] == b"\x00")
        r = m.hw(HW["VERIFY"], own_pub + sig + sig_msg + b"x"); check("VERIFY wrong msg -> 0", r is not None and r[1] == b"\x00")
    data = b"hil-kiss-hash"
    r = m.hw(HW["HASH"], data); check("HASH == sha256", r is not None and r[1] == hashlib.sha256(data).digest())
    # KEY_EXCHANGE with own key: shared secret with itself (ECDH of own pub); both directions must agree
    r = m.hw(HW["KEYEX"], own_pub); secret = r[1] if r and len(r[1]) == 32 else None
    check("KEY_EXCHANGE 32 bytes", secret is not None)
    plain = b"hil-kiss-plaintext-0123456789"
    r = m.hw(HW["ENCRYPT"], own_pub + plain)
    ct = r[1] if r and r[0] == (HW["ENCRYPT"] | 0x80) else None
    check("ENCRYPT ok", ct is not None, ct and f"len={len(ct)}")
    if ct:
        r = m.hw(HW["DECRYPT"], own_pub + ct)
        got = r[1] if r else b""
        check("DECRYPT round trip (zero padded to 16)", got.rstrip(b"\x00") == plain, f"len={len(got)}")
        tam = ct[:-1] + bytes([ct[-1] ^ 1])
        r = m.hw(HW["DECRYPT"], own_pub + tam)
        check("DECRYPT tampered -> MAC_FAILED", r == (RESP_ERR, bytes([ERR["MAC_FAILED"]])), str(r))
        tam = bytes([ct[0] ^ 1]) + ct[1:]
        r = m.hw(HW["DECRYPT"], own_pub + tam)
        check("DECRYPT tampered MAC -> MAC_FAILED", r == (RESP_ERR, bytes([ERR["MAC_FAILED"]])), str(r))
    r = m.hw(HW["KEYEX"], b"\xff" * 32); check("KEY_EXCHANGE non-point -> INVALID_PARAM or secret", r is not None, str(r and r[0]))
    r = m.hw(HW["SIGN"], b""); check("SIGN empty -> INVALID_LENGTH", r == (RESP_ERR, bytes([ERR["INVALID_LENGTH"]])), str(r))


def t_tx(m, pub, name):
    ts = int(time.time())
    def sign(msg):
        r = m.hw(HW["SIGN"], msg)
        assert r and len(r[1]) == 64
        return r[1]
    pkt = build_advert(pub, sign, name, ts)
    m.drain()
    m.send_raw(frame(CMD_DATA, pkt))
    f = m.next(lambda f: f[0] == CMD_HW and f[1][:1] == bytes([RESP_TXDONE]), 10.0)
    check("TX advert -> TX_DONE 1", f is not None and f[1][1:] == b"\x01", f and f[1].hex())
    # DATA while a TX is pending -> TX_BUSY
    m.send_raw(frame(CMD_DATA, pkt)); m.send_raw(frame(CMD_DATA, pkt))
    e = m.next(lambda f: f[0] == CMD_HW and f[1][:2] == bytes([RESP_ERR, ERR["TX_BUSY"]]), 3.0)
    check("DATA while TX pending -> TX_BUSY", e is not None)
    m.next(lambda f: f[0] == CMD_HW and f[1][:1] == bytes([RESP_TXDONE]), 10.0)


def t_xcheck(m, own_pub):
    """Independent cross-check with the openssl CLI + hmac: Ed25519 verify, SHA-256, AES-128-ECB + HMAC-SHA256[:2]."""
    import hmac, subprocess, tempfile
    msg = b"hil-xcheck-message"
    r = m.hw(HW["SIGN"], msg); sig = r[1]
    with tempfile.TemporaryDirectory() as d:
        open(f"{d}/pub.der", "wb").write(bytes.fromhex("302a300506032b6570032100") + own_pub)
        open(f"{d}/msg", "wb").write(msg); open(f"{d}/sig", "wb").write(sig)
        p = subprocess.run(["openssl", "pkeyutl", "-verify", "-pubin", "-inkey", f"{d}/pub.der", "-keyform", "DER",
                            "-rawin", "-in", f"{d}/msg", "-sigfile", f"{d}/sig"], capture_output=True, text=True)
        check("SIGN verifies with openssl Ed25519 (own pubkey)", "Successfully" in p.stdout, p.stdout.strip() or p.stderr.strip()[:60])
        open(f"{d}/msg", "wb").write(msg + b"x")
        p = subprocess.run(["openssl", "pkeyutl", "-verify", "-pubin", "-inkey", f"{d}/pub.der", "-keyform", "DER",
                            "-rawin", "-in", f"{d}/msg", "-sigfile", f"{d}/sig"], capture_output=True, text=True)
        check("openssl rejects sig over other message", "Successfully" not in p.stdout)
        secret = hashlib.sha256(b"hil-secret").digest()
        for n in (1, 15, 16, 17, 33):
            plain = bytes((i * 7 + n) & 0xFF for i in range(n))
            pad = plain + b"\x00" * (-len(plain) % 16)
            open(f"{d}/p", "wb").write(pad)
            c = subprocess.run(["openssl", "enc", "-aes-128-ecb", "-nopad", "-K", secret[:16].hex(), "-in", f"{d}/p"],
                               capture_output=True).stdout
            mac = hmac.new(secret, c, hashlib.sha256).digest()[:2]
            r = m.hw(HW["ENCRYPT"], secret + plain)
            check(f"ENCRYPT({n} B) == openssl AES-128-ECB + HMAC[:2]", r is not None and r[1] == mac + c)
            r2 = m.hw(HW["DECRYPT"], secret + mac + c)
            check(f"DECRYPT(host-built {n} B) ok", r2 is not None and r2[1][:n] == plain, str(r2 and r2[0]))


def t_recover(m):
    m.drain()
    # oversize frame (> 512) then valid ping
    m.send_raw(bytes([FEND, CMD_HW, HW["PING"]]) + b"\xAA" * 700 + bytes([FEND]))
    m.send_raw(hwframe(HW["PING"]))
    r = m.next(lambda f: f[0] == CMD_HW and f[1][:1] == bytes([HW["PING"] | 0x80]), 3.0)
    check("recovers after oversize frame", r is not None)
    m.drain()
    # bad escape: FESC followed by a non-TFEND/TFESC byte, then valid ping
    m.send_raw(bytes([FEND, CMD_HW, HW["PING"], FESC, 0x55, FEND]))
    m.send_raw(hwframe(HW["PING"]))
    r = m.next(lambda f: f[0] == CMD_HW and f[1][:1] == bytes([HW["PING"] | 0x80]), 3.0)
    check("recovers after bad escape", r is not None)
    m.drain()
    # garbage without a leading FEND, truncated frame, FEND flood. The junk starts with an unknown
    # hardware sub-command so the modem rejects it; a DATA type byte would queue it as a real TX.
    m.send_raw(bytes([CMD_HW, 0xEE]) + b"\x01\x02\x03" * 50 + bytes([FEND] * 20))
    m.send_raw(hwframe(HW["PING"]))
    r = m.next(lambda f: f[0] == CMD_HW and f[1][:1] == bytes([HW["PING"] | 0x80]), 3.0)
    check("recovers after garbage + FEND flood", r is not None)
    m.drain()
    # oversize DATA (> 255 packet bytes, <= 512), rejected before it reaches the radio
    m.send_raw(frame(CMD_DATA, b"\x11" * 300))
    m.send_raw(hwframe(HW["PING"]))
    r = m.next(lambda f: f[0] == CMD_HW and f[1][:1] == bytes([HW["PING"] | 0x80]), 3.0)
    check("alive after oversize DATA (300 B)", r is not None)
    m.drain()  # the oversize-DATA rejection must not linger as a stale ERR for the next command


def t_touch(path):
    import subprocess
    subprocess.run(["stty", "-F", path, "1200"], check=False)
    t0 = time.time()
    while time.time() - t0 < 20:
        out = subprocess.run(["lsblk", "-rno", "NAME,LABEL"], capture_output=True, text=True).stdout
        if "mesh-node-t" in out: return check("1200-baud touch -> UF2 drive", True, f"{time.time()-t0:.1f}s")
        time.sleep(0.5)
    check("1200-baud touch -> UF2 drive", False)


def main():
    args = sys.argv[1:]
    port = None; substr = None; radio = os.environ.get("EMBERMESH_TEST_RADIO"); name = "hil-kiss"; rx_s = 60; server_key = None; tests = []
    while args:
        a = args.pop(0)
        if a == "--port": port = args.pop(0)
        elif a == "--serial-substr": substr = args.pop(0)
        elif a == "--advert-name": name = args.pop(0)
        elif a == "--rx-seconds": rx_s = int(args.pop(0))
        elif a == "--test-radio": radio = args.pop(0)
        elif a == "--server-key": server_key = args.pop(0)
        else: tests.append(a)
    tests = tests or ["ping", "identity", "radio", "crypto", "recover", "rx", "tx"]
    if port is None and substr is None:
        sys.exit("pass --port or --serial-substr <SERIAL> (part of the /dev/serial/by-id name)")
    port = port or find_port(substr)
    if "touch" in tests:
        return t_touch(port)
    set_test_radio(radio)
    m = Modem(port); m.drain()
    pub = None
    for t in tests:
        print(f"== {t}")
        if t == "ping": t_ping(m)
        elif t == "identity": pub = t_identity(m, server_key)
        elif t == "radio": t_radio(m)
        elif t == "crypto": t_crypto(m, pub or get_identity(m))
        elif t == "recover": t_recover(m)
        elif t == "xcheck": t_xcheck(m, pub or get_identity(m))
        elif t == "rx": t_rx(m, rx_s)
        elif t == "tx": t_tx(m, pub or get_identity(m), name)
    bad = [n for n, ok in results if not ok]
    print(f"{len(results)-len(bad)}/{len(results)} passed" + (f"; failed: {bad}" if bad else ""))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
