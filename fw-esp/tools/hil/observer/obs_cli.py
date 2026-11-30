#!/usr/bin/env python3
"""Talks to an observer's (or any EmberMesh/ZephCore server's) USB console for the hardware tests.

    obs_cli.py cmd   <MAC> <log> <command>...     run commands, print each reply
    obs_cli.py creds <MAC> <log> <broker-dir> <tls> [port]
                                                  set the WiFi and MQTT credentials
    obs_cli.py ca    <MAC> <log> <pem>            paste a CA with `set mqtt.ca begin`
    obs_cli.py watch <MAC> <log> <seconds>        only capture the console

The board is addressed by its MAC (/dev/serial/by-id/...<MAC>-if00), never by /dev/ttyACMn.
Everything the board prints is appended to <log>; what is sent is not logged.

`creds` takes the WiFi SSID and PSK from the environment (EM_HIL_WIFI_SSID, EM_HIL_WIFI_PSK: the
runner sources the env file) and the MQTT user and password from the broker directory of
`broker.sh gen` (mqtt.user, mqtt.pass). The secrets are never printed, logged or passed on a
command line; the board echoes `*` for them. The broker host is <broker-dir>/host.

Run with `python3 -I`; the serial port needs the dialout group (`sg dialout -c ...`).
"""

import os
import re
import sys
import time

import serial

PORT_FMT = "/dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_{}-if00"
MAC_RE = re.compile(r"^([0-9A-F]{2}:){5}[0-9A-F]{2}$")
# A reply ends with "\r\n  -> <text>\r\n\r\n" (the banner of `help` ends with "\r\n\r\n" too).
REPLY_RE = re.compile(rb"\r\n  -> (.*?)\r\n")


def die(msg):
    sys.stderr.write("obs_cli.py: %s\n" % msg)
    sys.exit(1)


class Console:
    """One open console; every byte read is appended to the log."""

    def __init__(self, mac, log):
        if not MAC_RE.match(mac):
            die("MAC must be AA:BB:CC:DD:EE:FF")
        path = PORT_FMT.format(mac)
        if not os.path.exists(path):
            die("no board with MAC %s" % mac)
        self.ser = serial.Serial()
        self.ser.port = os.path.realpath(path)
        self.ser.baudrate = 115200
        self.ser.timeout = 0.05
        # A console that does not read must not hang the tests.
        self.ser.write_timeout = 2
        # DTR and RTS stay as the open sets them (both asserted): on the USB-Serial-JTAG, RTS
        # asserted with DTR released resets the chip, so neither is touched.
        self.ser.open()
        self.log = open(log, "ab")
        self.pending = b""

    def close(self):
        self.ser.close()
        self.log.close()

    def pump(self, secs):
        """Reads for `secs` seconds; returns what came in."""
        end = time.monotonic() + secs
        got = b""
        while time.monotonic() < end:
            b = self.ser.read(4096)
            if b:
                self.log.write(b)
                self.log.flush()
                got += b
        return got

    def write(self, data):
        for i in range(0, len(data), 32):
            try:
                self.ser.write(data[i : i + 32])
                self.ser.flush()
            except serial.SerialTimeoutException:
                die("the console does not take input")
            time.sleep(0.01)

    def command(self, line, timeout=5.0, show=True):
        """Sends one line and returns the reply text (None on timeout)."""
        self.pending += self.pump(0.05)
        self.pending = b""
        self.write(line + b"\r")
        buf = b""
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            buf += self.pump(0.1)
            m = REPLY_RE.search(buf)
            if m:
                buf += self.pump(0.15)
                reply = m.group(1).decode("utf-8", "replace")
                if show:
                    print(reply)
                return reply
        if show:
            print("(no reply)")
        return None


def read_file(path):
    with open(path, "rb") as f:
        return f.read().strip()


def cmd_creds(con, broker, tls, port):
    ssid = os.environ.get("EM_HIL_WIFI_SSID", "").encode()
    psk = os.environ.get("EM_HIL_WIFI_PSK", "").encode()
    if not ssid:
        die("EM_HIL_WIFI_SSID is not set (source the WiFi env file in the runner)")
    host = read_file(os.path.join(broker, "host"))
    user = read_file(os.path.join(broker, "mqtt.user"))
    password = read_file(os.path.join(broker, "mqtt.pass"))
    if port is None:
        port = b"1883" if tls == "0" else b"8883"
    steps = [
        (b"set wifi.ssid " + ssid, "set wifi.ssid <test SSID>"),
        (b"set wifi.psk " + psk, "set wifi.psk <test PSK>"),
        (b"set mqtt.host " + host, None),
        (b"set mqtt.port " + port, None),
        (b"set mqtt.tls " + tls.encode(), None),
        (b"set mqtt.user " + user, None),
        (b"set mqtt.password " + password, "set mqtt.password <test password>"),
    ]
    ok = True
    for line, label in steps:
        shown = label if label else line.decode()
        reply = con.command(line, show=False)
        # The replies to the secret commands are `***`-masked by the firmware; the SSID's
        # reply may carry it, so it is not printed either.
        if label:
            print("%s: %s" % (shown, "replied" if reply is not None else "(no reply)"))
        else:
            print("%s: %s" % (shown, reply))
        ok = ok and reply is not None
    del ssid, psk, password
    return ok


def cmd_ca(con, pem_path):
    with open(pem_path, "rb") as f:
        lines = f.read().splitlines()
    con.command(b"set mqtt.ca begin")
    for l in lines:
        con.write(l + b"\r\n")
        time.sleep(0.03)
    return con.command(b"", timeout=5.0, show=False)


def main(argv):
    if len(argv) < 4:
        die(__doc__)
    sub, mac, log = argv[1], argv[2], argv[3]
    rest = argv[4:]
    con = Console(mac, log)
    try:
        if sub == "cmd":
            for c in rest:
                if c.startswith("@sleep:"):
                    con.pump(float(c[7:]))
                    continue
                print("%s: " % c, end="")
                con.command(c.encode())
        elif sub == "creds":
            if len(rest) not in (2, 3):
                die("creds <MAC> <log> <broker-dir> <tls> [port]")
            port = rest[2].encode() if len(rest) == 3 else None
            if not cmd_creds(con, rest[0], rest[1], port):
                sys.exit(1)
        elif sub == "ca":
            if len(rest) != 1:
                die("ca <MAC> <log> <pem>")
            print(cmd_ca(con, rest[0]))
        elif sub == "watch":
            if len(rest) != 1:
                die("watch <MAC> <log> <seconds>")
            con.pump(float(rest[0]))
        else:
            die(__doc__)
    finally:
        con.close()


if __name__ == "__main__":
    main(sys.argv)
