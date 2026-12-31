// Exercises every export of the built em-web package (em-web/pkg), with a hostile input per
// parser. Run: .github/scripts/build-em-web.sh && node --test em-web/js-tests/
import assert from "node:assert/strict";
import {
  createHash,
  createPrivateKey,
  createPublicKey,
  randomBytes,
  sign,
} from "node:crypto";
import { readFileSync } from "node:fs";
import test from "node:test";
import { crc32 } from "node:zlib";

import * as em from "../pkg/em_web.js";

em.initSync({ module: readFileSync(new URL("../pkg/em_web_bg.wasm", import.meta.url)) });

const sha256 = (b) => createHash("sha256").update(b).digest();
const cat = (...parts) => Buffer.concat(parts.map((p) => Buffer.from(p)));
const u8 = (b) => new Uint8Array(b);

/** Asserts that `fn` throws an EmError (an Error with a `code`) whose code is `code`. */
function throwsCode(fn, code, why = "") {
  assert.throws(fn, (e) => {
    assert.ok(e instanceof Error, `${why}: not an Error: ${e}`);
    assert.equal(typeof e.code, "string");
    assert.equal(typeof e.message, "string");
    assert.equal(e.code, code, `${why}: ${e.code} ${e.message}`);
    return true;
  });
}

/** Asserts that `fn` throws an EmError with any `E_*` code. */
function throwsEm(fn, why = "") {
  assert.throws(fn, (e) => {
    assert.ok(e instanceof Error, `${why}: not an Error: ${e}`);
    assert.match(e.code, /^E_[A-Z0-9_]+$/, `${why}: ${e.code} ${e.message}`);
    return true;
  });
}

// ---- Ed25519 keys from a seed, for the signature tests ----
function keyPair(seedByte) {
  const seed = Buffer.alloc(32, seedByte);
  const pkcs8 = cat([0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20], seed);
  const priv = createPrivateKey({ key: pkcs8, format: "der", type: "pkcs8" });
  const spki = createPublicKey(priv).export({ format: "der", type: "spki" });
  return { priv, pub: u8(spki.subarray(spki.length - 32)) };
}

// ---- boards ----
test("boards: the twenty-five boards with their windows and backup files", () => {
  const list = em.boards();
  assert.equal(list.length, 25);
  const xiao = list.find((b) => b.name === "xiao-nrf52840");
  assert.equal(xiao.alias, "xiao");
  assert.equal(xiao.chip, "nRF52840");
  assert.deepEqual(xiao.app, { addr: 0x27000, len: 0xd0000 - 0x27000 });
  assert.deepEqual(xiao.data, [
    { addr: 0xd0000, len: 0x4000 },
    { addr: 0xd4000, len: 0x20000 },
  ]);
  assert.deepEqual(xiao.ext, { addr: 0, len: 0x200000 });
  assert.deepEqual(
    xiao.backupFiles.map((f) => [f.name, f.space]),
    [
      ["lfs.bin", "flash"],
      ["bond.bin", "flash"],
      ["app.bin", "flash"],
      ["ext.bin", "qspi"],
    ],
  );
  assert.equal(list.find((b) => b.name === "heltec-t1").ext, null);
  assert.equal(xiao.status, "released");
  assert.equal(list.find((b) => b.name === "rak3112").status, "untested");
  assert.equal(list.find((b) => b.name === "ablabs-xiao-nrf54l15-lr2021").status, "unreleased");
  // The RAK4631 shares the RAK3401's windows and backup files (same bootloader and layout).
  const rak4631 = list.find((b) => b.name === "rak4631");
  const rak3401 = list.find((b) => b.name === "rak3401-1w");
  assert.equal(rak4631.chip, "nRF52840");
  assert.deepEqual(rak4631.app, rak3401.app);
  assert.deepEqual(rak4631.data, rak3401.data);
  assert.deepEqual(rak4631.backupFiles, rak3401.backupFiles);
  // The Heltec T096 shares the T1's windows and backup files (same SoftDevice and layout).
  const t096 = list.find((b) => b.name === "heltec-t096");
  const t1 = list.find((b) => b.name === "heltec-t1");
  assert.equal(t096.alias, "t096");
  assert.equal(t096.chip, "nRF52840");
  assert.deepEqual(t096.app, t1.app);
  assert.deepEqual(t096.data, t1.data);
  assert.equal(t096.ext, null);
  assert.deepEqual(t096.backupFiles, t1.backupFiles);
  // The Seeed T1000-E has the XIAO nRF52840's app base (0x27000) and no external flash.
  const t1000e = list.find((b) => b.name === "seeed-t1000e");
  assert.equal(t1000e.alias, "t1000e");
  assert.equal(t1000e.chip, "nRF52840");
  assert.deepEqual(t1000e.app, xiao.app);
  assert.equal(t1000e.ext, null);
  assert.equal(t1000e.backupFiles.some((f) => f.name === "ext.bin"), false);
  assert.equal(t1000e.status, "released");
  // The SenseCAP Solar Node P1 has the XIAO nRF52840's windows, external flash and backup files.
  const solar = list.find((b) => b.name === "seeed-sensecap-solar");
  assert.equal(solar.alias, "solar-p1");
  assert.equal(solar.chip, "nRF52840");
  assert.deepEqual(solar.app, xiao.app);
  assert.deepEqual(solar.data, xiao.data);
  assert.deepEqual(solar.ext, xiao.ext);
  assert.deepEqual(solar.backupFiles, xiao.backupFiles);
  assert.equal(solar.status, "untested");
  // The Heltec T114 shares the T1's windows and backup files (S140 6.1.1, no external flash).
  const t114 = list.find((b) => b.name === "heltec-t114");
  assert.equal(t114.alias, "t114");
  assert.equal(t114.chip, "nRF52840");
  assert.deepEqual(t114.app, t1.app);
  assert.deepEqual(t114.data, t1.data);
  assert.equal(t114.ext, null);
  assert.deepEqual(t114.backupFiles, t1.backupFiles);
  assert.equal(t114.status, "untested");
  // The Seeed Wio Tracker L1 has the XIAO nRF52840's windows, the RAK WisMesh Tag the RAK4631's.
  for (const [name, alias, sibling] of [
    ["seeed-wio-tracker-l1", "wio-l1", "xiao-nrf52840"],
    ["rak-wismesh-tag", "wismesh-tag", "rak4631"],
  ]) {
    const like = list.find((b) => b.name === sibling);
    const b = list.find((b) => b.name === name);
    assert.equal(b.alias, alias);
    assert.equal(b.chip, "nRF52840");
    assert.deepEqual(b.app, like.app);
    assert.deepEqual(b.data, like.data);
    assert.deepEqual(b.ext, like.ext);
    assert.deepEqual(b.backupFiles, like.backupFiles);
    assert.equal(b.status, "untested");
  }
  // The Elecrow ThinkNode M3 has the RAK4631's windows and backup files.
  const m3 = list.find((b) => b.name === "elecrow-thinknode-m3");
  const m3Like = list.find((b) => b.name === "rak4631");
  assert.equal(m3.alias, "m3");
  assert.equal(m3.chip, "nRF52840");
  assert.deepEqual(m3.app, m3Like.app);
  assert.deepEqual(m3.data, m3Like.data);
  assert.equal(m3.ext, null);
  assert.deepEqual(m3.backupFiles, m3Like.backupFiles);
  assert.equal(m3.status, "untested");
  // The ThinkNode M1 has the T-Echo's windows, external flash and backup files, the T-Echo Lite the T1's.
  for (const [name, alias, sibling] of [
    ["elecrow-thinknode-m1", "m1", "lilygo-techo"],
    ["lilygo-techo-lite", "techo-lite", "heltec-t1"],
  ]) {
    const like = list.find((b) => b.name === sibling);
    const b = list.find((b) => b.name === name);
    assert.equal(b.alias, alias);
    assert.equal(b.chip, "nRF52840");
    assert.deepEqual(b.app, like.app);
    assert.deepEqual(b.data, like.data);
    assert.deepEqual(b.ext, like.ext);
    assert.deepEqual(b.backupFiles, like.backupFiles);
    assert.equal(b.status, "untested");
  }
  const s3 = list.find((b) => b.name === "xiao-esp32s3");
  assert.equal(s3.chip, "ESP32-S3");
  assert.equal(s3.backupFiles.find((f) => f.name === "full.bin").space, "esp-flash");
  assert.equal(list.find((b) => b.name === "xiao-nrf54l15").backupFiles[0].space, "rram");
  // The LilyGo T-Deck (released): an ESP32-S3 with 16 MB flash and the
  // RAK3112's data windows (the app descriptor tells the two apart, not the layout).
  const tdeck = list.find((b) => b.name === "lilygo-tdeck");
  assert.equal(tdeck.status, "released");
  assert.equal(tdeck.alias, "tdeck");
  assert.equal(tdeck.chip, "ESP32-S3");
  assert.equal(tdeck.flashSize, 16 * 1024 * 1024);
  assert.deepEqual(tdeck.data, list.find((b) => b.name === "rak3112").data);
  assert.deepEqual(
    tdeck.backupFiles.map((f) => f.name),
    ["lfs.bin", "bond.bin", "full.bin"],
  );
});

test("boards: every board has a page", () => {
  const list = em.boards();
  assert.equal(new Set(list.map((b) => b.page.title)).size, list.length);
  for (const b of list) {
    const p = b.page;
    assert.ok(p.title && p.maker, b.name);
    assert.equal(typeof p.aliases, "string");
    assert.equal(typeof p.otafixTested, "boolean");
    assert.equal(p.gdfuTested, b.name === "xiao-nrf52840", b.name);
    for (const k of ["check", "antenna", "screen", "connect", "downloadMode"]) {
      assert.ok(p[k] === null || typeof p[k] === "string", `${b.name} ${k}`);
    }
    for (const k of ["app", "bootloader", "serialOnly", "maint"]) {
      assert.ok(Array.isArray(p.ports[k]), `${b.name} ${k}`);
    }
    assert.equal(p.hints === null, b.chip !== "nRF52840", b.name);
    if (b.chip === "ESP32-S3") {
      assert.deepEqual(p.ports.app, b.usbIds, b.name);
      assert.deepEqual(p.ports.bootloader, b.usbIds, b.name);
    }
  }
  const by = (n) => list.find((b) => b.name === n).page;
  assert.deepEqual(by("heltec-t1").ports.bootloader, [
    { vid: 0x239a, pid: 0x0071 },
    { vid: 0x239a, pid: null },
  ]);
  assert.deepEqual(
    list.filter((b) => b.page.screen !== null).map((b) => b.name).sort(),
    [
      "heltec-t114",
      "heltec-v3",
      "heltec-v4",
      "heltec-v4r8",
      "lilygo-tbeam-1w",
      "lilygo-tbeam-supreme",
      "seeed-wio-tracker-l1",
      "station-g2",
    ],
  );
  assert.match(by("heltec-v3").screen, /so it stays dark/);
  assert.match(by("station-g2").screen, /keeps an old picture/);
  assert.equal(by("lilygo-tdeck").screen, null);
  assert.deepEqual(by("xiao-nrf54l15").ports, { app: [], bootloader: [], serialOnly: [], maint: [] });
  assert.deepEqual(by("elecrow-thinknode-m3").hints.reset, null);
  assert.equal(by("elecrow-thinknode-m3").hints.stockDrive, "ELECROWBOOT");
  assert.equal(by("heltec-t1").hints.unknownIdNote, null);
  const m1 = by("elecrow-thinknode-m1").hints;
  assert.deepEqual([m1.bleName, m1.drive, m1.stockDrive], ["TNM1_DFU", "ThinkNodeM1", "ELECROWBOOT"]);
  assert.match(m1.unknownIdNote, /ThinkNode M1/);
  const lite = by("lilygo-techo-lite");
  assert.deepEqual([lite.hints.bleName, lite.hints.drive, lite.hints.stockDrive], ["AdaDFU", "NRF52BOOT", null]);
  assert.deepEqual(lite.ports.bootloader, [{ vid: 0x239a, pid: 0x00da }]);
  assert.equal(lite.otafixTested, false);
});

test("sharedBootloaderWarning: a text or null, hostile input throws", () => {
  const info = { version: "UF2 Bootloader 0.9.2", model: "x", boardId: "nRF52840-SeeedXiao-v1" };
  assert.match(em.sharedBootloaderWarning("xiao-nrf52840", info), /Solar Node/);
  assert.equal(em.sharedBootloaderWarning("heltec-t1", info), null);
  assert.equal(em.sharedBootloaderWarning("xiao-esp32s3", info), null);
  throwsCode(() => em.sharedBootloaderWarning("xiao", info), "E_BOARD_UNKNOWN");
  throwsCode(() => em.sharedBootloaderWarning("xiao-nrf52840", null), "E_INPUT");
  throwsCode(() => em.sharedBootloaderWarning("xiao-nrf52840", { ...info, model: 1 }), "E_INPUT");
});

test("boards: the Heltec WiFi LoRa 32 V3, V4 and V4-R8", () => {
  const list = em.boards();
  const by = (n) => list.find((b) => b.name === n);
  const rak = by("rak3112");
  const xiao = by("xiao-esp32s3");
  const [v3, v4, r8] = ["heltec-v3", "heltec-v4", "heltec-v4r8"].map(by);
  assert.deepEqual([v3.alias, v4.alias, r8.alias], ["hv3", "hv4", "hv4r8"]);
  for (const b of [v3, v4, r8]) {
    assert.equal(b.chip, "ESP32-S3");
    assert.equal(b.status, "untested");
    assert.deepEqual(
      b.backupFiles.map((f) => f.name),
      ["lfs.bin", "bond.bin", "full.bin"],
    );
  }
  // The V3 has its own 8 MB table (ZephCore's V3 map: the bond store and /lfs at the top of the
  // flash, not where the XIAO keeps them); the V4 and V4-R8 the RAK3112's 16 MB table.
  assert.equal(v3.flashSize, xiao.flashSize);
  assert.equal(v3.flashSize, 8 * 1024 * 1024);
  assert.deepEqual(v3.data, [
    { addr: 0x79c000, len: 0x4000 },
    { addr: 0x7a0000, len: 0x60000 },
  ]);
  assert.notDeepEqual(v3.data, xiao.data);
  const at = (b, n) => b.backupFiles.find((f) => f.name === n);
  assert.equal(at(v3, "bond.bin").addr, 0x79c000);
  assert.equal(at(v3, "lfs.bin").addr, 0x7a0000);
  assert.deepEqual(at(v3, "full.bin"), at(xiao, "full.bin"));
  for (const b of [v4, r8]) {
    assert.equal(b.flashSize, 16 * 1024 * 1024);
    assert.deepEqual(b.data, rak.data);
    assert.deepEqual(b.backupFiles, rak.backupFiles);
  }
  // How each board's USB port reaches the chip, the PSRAM in its package and its app marker.
  assert.equal(v3.usb, "uart-bridge");
  assert.deepEqual(v3.usbIds, [{ vid: 0x10c4, pid: 0xea60 }]);
  assert.equal(v3.embeddedPsram, 0);
  assert.equal(v3.appMarker, "embermesh-hv3-");
  for (const b of [v4, r8]) {
    assert.equal(b.usb, "usb-serial-jtag");
    assert.deepEqual(b.usbIds, [{ vid: 0x303a, pid: 0x1001 }]);
  }
  assert.equal(v4.embeddedPsram, 2 * 1024 * 1024);
  assert.equal(r8.embeddedPsram, 8 * 1024 * 1024);
  assert.equal(v4.appMarker, "embermesh-hv4-");
  assert.equal(r8.appMarker, "embermesh-hv4r8-");
  // The nRF boards have no ESP USB link and no marker; the unmarked ESP boards have no marker.
  const t1 = by("heltec-t1");
  assert.equal(t1.usb, null);
  assert.deepEqual(t1.usbIds, []);
  assert.equal(t1.appMarker, null);
  assert.equal(rak.appMarker, null);
  assert.equal(by("lilygo-tdeck").appMarker, "embermesh-tdeck-");
  // The XIAO ESP32-S3 (S3R8) and the T-Deck (S3FN16R8) have 8 MB octal PSRAM; the RAK3112's
  // is not declared.
  assert.equal(xiao.embeddedPsram, 8 * 1024 * 1024);
  assert.equal(by("lilygo-tdeck").embeddedPsram, 8 * 1024 * 1024);
  assert.equal(rak.embeddedPsram, null);
});

test("boards: the Station G2 and the T-Beam Supreme", () => {
  const list = em.boards();
  const by = (name) => list.find((b) => b.name === name);
  for (const [name, alias, flash] of [
    ["station-g2", "g2", 0x1000000],
    ["lilygo-tbeam-supreme", "tbeams3", 0x800000],
  ]) {
    const b = by(name);
    assert.equal(b.alias, alias);
    assert.equal(b.flashSize, flash);
    assert.equal(b.appMarker, `embermesh-${alias}-`);
    assert.equal(em.espBoardGate(name, appHead(`embermesh-${alias}-repeater`)), "pass");
    assert.equal(em.espBoardGate(name, appHead("embermesh-repeater")), "needs-backup");
  }
  assert.equal(em.espBoardGate("heltec-v3", appHead("embermesh-tbeams3-repeater")), "E_ESP_OTHER_BOARD");
  assert.equal(em.espBoardGate("lilygo-tbeam-supreme", appHead("embermesh-hv3-repeater")), "E_ESP_OTHER_BOARD");
  assert.equal(em.espBoardGate("rak3112", appHead("embermesh-g2-repeater")), "E_ESP_OTHER_BOARD");
  assert.equal(em.espPsramCheck("station-g2", 0x108, 0).kind, "match");
  assert.equal(em.espPsramCheck("station-g2", 0, 0).kind, "contradiction");
  assert.equal(em.espPsramCheck("lilygo-tbeam-supreme", 0, 0).kind, "match");
  assert.equal(em.espPsramCheck("lilygo-tbeam-supreme", 0x108, 0).kind, "contradiction");
});

test("boards: the LilyGo T-Beam 1W", () => {
  const list = em.boards();
  const by = (n) => list.find((b) => b.name === n);
  const rak = by("rak3112");
  const tbeam = by("lilygo-tbeam-1w");
  assert.equal(tbeam.alias, "tbeam1w");
  assert.equal(tbeam.chip, "ESP32-S3");
  assert.equal(tbeam.status, "released");
  // The RAK3112's 16 MB table, with a marker of its own.
  assert.equal(tbeam.flashSize, 16 * 1024 * 1024);
  assert.deepEqual(tbeam.data, rak.data);
  assert.deepEqual(tbeam.backupFiles, rak.backupFiles);
  assert.equal(tbeam.appMarker, "embermesh-tbeam1w-");
  assert.equal(tbeam.usb, "usb-serial-jtag");
  assert.deepEqual(tbeam.usbIds, [{ vid: 0x303a, pid: 0x1001 }]);
  assert.equal(tbeam.embeddedPsram, 8 * 1024 * 1024);
  // Its marker refuses other boards' nodes, and theirs refuse it.
  assert.deepEqual(em.espAppBoard(appHead("embermesh-tbeam1w-repeater")), {
    kind: "marked",
    alias: "tbeam1w",
    board: "lilygo-tbeam-1w",
  });
  assert.equal(em.espBoardGate("lilygo-tbeam-1w", appHead("embermesh-tbeam1w-companion")), "pass");
  assert.equal(em.espBoardGate("lilygo-tbeam-1w", appHead("embermesh-hv4r8-repeater")), "E_ESP_OTHER_BOARD");
  assert.equal(em.espBoardGate("rak3112", appHead("embermesh-tbeam1w-repeater")), "E_ESP_OTHER_BOARD");
  assert.equal(em.espBoardGate("lilygo-tbeam-1w", appHead("embermesh-repeater")), "needs-backup");
  // Any octal chip; no PSRAM or quad PSRAM refuses.
  assert.equal(em.espPsramCheck("lilygo-tbeam-1w", 0x108, 0).kind, "match");
  assert.equal(em.espPsramCheck("lilygo-tbeam-1w", 0, 0).kind, "contradiction");
  assert.equal(em.espPsramCheck("lilygo-tbeam-1w", 2 << 3, 0).kind, "contradiction");
});

// ---- ESP32-S3 board marker and PSRAM ----
/** The first 0x70 bytes of an app slot whose descriptor names `project`. */
function appHead(project, magic = true) {
  const h = Buffer.alloc(0x70);
  if (magic) h.writeUInt32LE(0xabcd5432, 0x20);
  h.write(project, 0x50, "latin1");
  return u8(h);
}

test("espAppBoard: none, unmarked, marked (with the canonical board), hostile", () => {
  assert.deepEqual(em.espAppBoard(appHead("embermesh-hv3-repeater")), {
    kind: "marked",
    alias: "hv3",
    board: "heltec-v3",
  });
  assert.deepEqual(em.espAppBoard(appHead("embermesh-tdeck-companion")), {
    kind: "marked",
    alias: "tdeck",
    board: "lilygo-tdeck",
  });
  // The T-Deck's legacy project name.
  assert.equal(em.espAppBoard(appHead("lilygo-tdeck")).board, "lilygo-tdeck");
  assert.deepEqual(em.espAppBoard(appHead("embermesh-repeater")), { kind: "unmarked" });
  // Only the start of a marker, no role after it.
  assert.deepEqual(em.espAppBoard(appHead("embermesh-hv3-")), { kind: "unmarked" });
  assert.deepEqual(em.espAppBoard(appHead("embermesh-hv3-x", false)), { kind: "none" });
  assert.deepEqual(em.espAppBoard(new Uint8Array(0x70).fill(0xff)), { kind: "none" });
  assert.deepEqual(em.espAppBoard(new Uint8Array(0)), { kind: "none" });
  assert.deepEqual(em.espAppBoard(appHead("embermesh-hv3-repeater").subarray(0, 0x60)), { kind: "none" });
});

test("espBoardGate: the XIAO refuses a V3 node; markers pass their own board; unmarked needs a backup only for a marked board", () => {
  const hv3 = appHead("embermesh-hv3-repeater");
  const plain = appHead("embermesh-repeater");
  const blank = new Uint8Array(0x70).fill(0xff);
  // A XIAO image onto a node that runs a V3 image, and the reverse: refused, backup or not.
  assert.equal(em.espBoardGate("xiao-esp32s3", hv3), "E_ESP_OTHER_BOARD");
  assert.equal(em.espBoardGate("rak3112", appHead("embermesh-hv4r8-kiss")), "E_ESP_OTHER_BOARD");
  assert.equal(em.espBoardGate("heltec-v4", appHead("embermesh-hv4r8-kiss")), "E_ESP_OTHER_BOARD");
  assert.equal(em.espBoardGate("heltec-v3", appHead("embermesh-tdeck-companion")), "E_ESP_OTHER_BOARD");
  // Its own marker passes.
  assert.equal(em.espBoardGate("heltec-v3", hv3), "pass");
  assert.equal(em.espBoardGate("lilygo-tdeck", appHead("lilygo-tdeck")), "pass");
  // Unmarked or no app: a board with a marker needs a backup, one without passes.
  for (const head of [plain, blank, new Uint8Array(0)]) {
    assert.equal(em.espBoardGate("heltec-v3", head), "needs-backup");
    assert.equal(em.espBoardGate("lilygo-tdeck", head), "needs-backup");
    assert.equal(em.espBoardGate("xiao-esp32s3", head), "pass");
    assert.equal(em.espBoardGate("rak3112", head), "pass");
  }
  throwsCode(() => em.espBoardGate("hv3", hv3), "E_BOARD_UNKNOWN");
  throwsCode(() => em.espBoardGate("xiao-nrf52840", hv3), "E_INPUT");
});

test("espPsramCheck: a missing word 5 only warns; a definite wrong chip refuses", () => {
  const OCTAL8 = 1 << 3; // PSRAM_CAP = 1 in word 4
  const QUAD2 = 2 << 3;
  const R8 = 0x108; // a real ESP32-S3R8's word 4
  // The V3 has none, the V4 quad, the V4-R8, the XIAO and the T-Deck octal.
  assert.deepEqual(em.espPsramCheck("heltec-v3", 0, 0), { kind: "match", found: "no embedded PSRAM" });
  assert.equal(em.espPsramCheck("heltec-v4", QUAD2, 0).kind, "match");
  assert.equal(em.espPsramCheck("heltec-v4r8", R8, 0).kind, "match");
  for (const board of ["xiao-esp32s3", "lilygo-tdeck"]) {
    assert.equal(em.espPsramCheck(board, OCTAL8, 0).kind, "match");
    // Another octal size is still an octal chip on the same pins.
    assert.equal(em.espPsramCheck(board, 3 << 3, 0).kind, "match");
    assert.deepEqual(em.espPsramCheck(board, 0, 0), {
      kind: "contradiction",
      expected: "8 MB octal PSRAM",
      found: "no embedded PSRAM",
      looksLike: "heltec-v3",
      alsoLooksLike: "lilygo-tbeam-supreme",
    });
    assert.equal(em.espPsramCheck(board, QUAD2, 0).looksLike, "heltec-v4");
    assert.equal(em.espPsramCheck(board, QUAD2, 0).alsoLooksLike, null);
    // The 4 MB part (word 5 bit 19): not octal, refused.
    assert.equal(em.espPsramCheck(board, 0, 1 << 19).kind, "contradiction");
  }
  // An octal chip under a V4 image looks like a V4-R8; a V4 chip under a V3 image like a V4.
  assert.equal(em.espPsramCheck("heltec-v4", R8, 0).looksLike, "heltec-v4r8");
  assert.equal(em.espPsramCheck("heltec-v3", QUAD2, 0).looksLike, "heltec-v4");
  // Word 5 not read: unread (warn), never "no PSRAM", whatever word 4 says.
  for (const w5 of [undefined, null]) {
    for (const board of ["heltec-v3", "heltec-v4", "xiao-esp32s3", "lilygo-tdeck"]) {
      assert.equal(em.espPsramCheck(board, 0, w5).kind, "unread", board);
    }
    assert.deepEqual(em.espPsramCheck("xiao-esp32s3", 0, w5), { kind: "unread", expected: "8 MB octal PSRAM" });
  }
  assert.equal(em.espPsramCheck("xiao-esp32s3", 0).kind, "unread");
  // The RAK3112 is not checked.
  assert.deepEqual(em.espPsramCheck("rak3112", 0, 0), { kind: "notChecked" });
  assert.deepEqual(em.espPsramCheck("rak3112", 0), { kind: "notChecked" });
  // Bad input: every word must be a 32-bit unsigned integer, given as a number.
  for (const bad of [-1, 0.5, NaN, Infinity, 2 ** 32, "0", true, {}]) {
    throwsCode(() => em.espPsramCheck("heltec-v3", bad, 0), "E_INPUT", String(bad));
    throwsCode(() => em.espPsramCheck("heltec-v3", 0, bad), "E_INPUT", String(bad));
  }
  throwsCode(() => em.espPsramCheck("heltec-v3", undefined, 0), "E_INPUT");
  throwsCode(() => em.espPsramCheck("nope", 0, 0), "E_BOARD_UNKNOWN");
  throwsCode(() => em.espPsramCheck("heltec-t1", 0, 0), "E_INPUT");
});

test("errors are Errors with a code; boards are canonical names only", () => {
  throwsCode(() => em.classifyApp("xiao", new Uint8Array(1)), "E_BOARD_UNKNOWN");
  throwsCode(() => em.checkForeign("nope", new Uint8Array(1)), "E_BOARD_UNKNOWN");
  throwsCode(() => em.boardText("", "x", null), "E_BOARD_UNKNOWN");
});

test("decryptBackup: opens an age passphrase file; every failure has a code", () => {
  const file = readFileSync(new URL("../../em-age/tests/fixtures/age-go-logn10.age", import.meta.url));
  const plain = em.decryptBackup(u8(file), "em-age-fixture-passphrase");
  assert.ok(Buffer.from(plain).toString().startsWith("em-age interop fixture\n"));
  throwsCode(() => em.decryptBackup(u8(file), "wrong"), "E_AGE_BAD_PASSPHRASE");
  throwsCode(() => em.decryptBackup(u8(file.subarray(0, 40)), "x"), "E_AGE_FORMAT");
  throwsCode(() => em.decryptBackup(new Uint8Array(0), "x"), "E_AGE_FORMAT");
  throwsCode(() => em.decryptBackup(u8(file.subarray(0, file.length - 3)), "em-age-fixture-passphrase"), "E_AGE_CORRUPT");
});

// ---- ESP32-S3 images, built here ----
function espImage(chip = 9, descriptor = true) {
  // header(24) + one segment (8 + 16 data) + padding + checksum, no appended hash.
  const data = Buffer.alloc(16);
  if (descriptor) data.writeUInt32LE(0xabcd5432, 0); // the app descriptor magic, at 0x20
  const img = Buffer.alloc(24);
  img[0] = 0xe9;
  img[1] = 1;
  img.writeUInt16LE(chip, 12);
  const seg = Buffer.alloc(8);
  seg.writeUInt32LE(0x42000000, 0);
  seg.writeUInt32LE(data.length, 4);
  let body = cat(img, seg, data);
  let sum = 0xef;
  for (const b of data) sum ^= b;
  while (body.length % 16 !== 15) body = cat(body, [0]);
  return cat(body, [sum]);
}
function row(ty, sub, addr, len, label) {
  const e = Buffer.alloc(32);
  e[0] = 0xaa;
  e[1] = 0x50;
  e[2] = ty;
  e[3] = sub;
  e.writeUInt32LE(addr, 4);
  e.writeUInt32LE(len, 8);
  e.write(label, 12, "latin1");
  return e;
}
function espTable(good = true, bonds = 0x39c000) {
  const t = Buffer.alloc(0x1000, 0xff);
  const rows = [
    row(1, 0x00, 0xd000, 0x2000, "otadata"),
    row(0, 0x10, 0x10000, 0x100000, "ota_0"),
    row(1, 0x06, good ? bonds : bonds + 0x1000, 0x4000, "bonds"),
    row(1, 0x83, bonds + 0x4000, 0x60000, "lfs"),
  ];
  rows.forEach((r, i) => r.copy(t, i * 32));
  return t;
}
function merged(good = true) {
  const m = Buffer.alloc(0x10000 + 0x100, 0xff);
  espImage(9, false).copy(m, 0); // the bootloader: no app descriptor
  espTable(good).copy(m, 0x8000);
  const app = espImage();
  app.copy(m, 0x10000);
  return { m, appLen: app.length };
}

test("espTableKind: ours, blank, foreign, hostile", () => {
  assert.deepEqual(em.espTableKind("xiao-esp32s3", espTable()), { kind: "ours" });
  assert.deepEqual(em.espTableKind("xiao-esp32s3", new Uint8Array(0x1000).fill(0xff)), { kind: "blank" });
  assert.equal(em.espTableKind("xiao-esp32s3", espTable(false)).kind, "foreign");
  assert.equal(em.espTableKind("xiao-esp32s3", randomBytes(0x1000)).kind, "foreign");
  assert.equal(em.espTableKind("xiao-esp32s3", new Uint8Array(0)).kind, "foreign");
  assert.equal(em.espTableKind("xiao-nrf52840", espTable()).kind, "foreign");
  // The Heltec V3's table (ZephCore's V3 windows) is ours for the V3 only, the XIAO's for the
  // XIAO only, though both have 8 MB.
  const v3 = espTable(true, 0x79c000);
  assert.deepEqual(em.espTableKind("heltec-v3", v3), { kind: "ours" });
  assert.equal(em.espTableKind("xiao-esp32s3", v3).kind, "foreign");
  assert.equal(em.espTableKind("heltec-v3", espTable()).kind, "foreign");
});

test("espReleaseLayout: a merged EmberMesh image, and refusals", () => {
  const { m, appLen } = merged();
  const l = em.espReleaseLayout("xiao-esp32s3", m);
  assert.deepEqual(l.boot, { addr: 0, len: 0x9000 });
  assert.deepEqual(l.appSlot, { addr: 0x10000, len: 0x100000 });
  assert.deepEqual(l.appInMerged, { addr: 0x10000, len: appLen });
  assert.deepEqual(l.otadata, { addr: 0xd000, len: 0x2000 });
  throwsCode(() => em.espReleaseLayout("xiao-esp32s3", new Uint8Array(0)), "E_EMPTY");
  // Random bytes, but never the ESP image magic 0xE9 at offset 0: with it (1 run in 256) the
  // chip-id check refuses first, with E_ESP_CHIP_ID.
  const junk = randomBytes(0x20000);
  junk[0] = 0;
  throwsCode(() => em.espReleaseLayout("xiao-esp32s3", junk), "E_ESP_APP_HEADER");
  throwsCode(() => em.espReleaseLayout("xiao-esp32s3", merged(false).m), "E_ESP_TABLE");
  throwsCode(() => em.espReleaseLayout("xiao-esp32s3", m.subarray(0, 0x8800)), "E_ESP_TABLE");
  const cut = Buffer.from(m);
  cut[0x10000 + 40] ^= 1; // a data byte of the app: the checksum fails
  throwsCode(() => em.espReleaseLayout("xiao-esp32s3", cut), "E_ESP_IMAGE_CORRUPT");
  throwsCode(() => em.espReleaseLayout("xiao-nrf52840", m), "E_WRONG_CHIP");
});

test("checkForeign: a verdict, refusals, hostile input", () => {
  const v = em.checkForeign("xiao-esp32s3", merged().m, undefined);
  assert.equal(v.format, "EspMerged");
  assert.equal(Array.isArray(v.warnings), true);
  assert.ok(v.warnings.every((w) => /^W_/.test(w.code) && typeof w.detail === "string"));
  // An ESP app image alone wants the node's table.
  const app = em.checkForeign("xiao-esp32s3", espImage());
  assert.equal(typeof v.needsNodeTable, "boolean");
  assert.ok(app.format === "EspApp" || app.refusals.length > 0);
  const withTable = em.checkForeign("xiao-esp32s3", espImage(), espTable());
  assert.ok(Array.isArray(withTable.confirm));
  // Hostile: empty, garbage, truncated, wrong family.
  assert.equal(em.checkForeign("xiao-nrf52840", new Uint8Array(0)).refusals[0].code, "E_EMPTY");
  const g = em.checkForeign("xiao-nrf52840", randomBytes(5000));
  assert.equal(g.plan, null);
  assert.ok(g.refusals.length > 0 && g.refusals.every((r) => /^E_/.test(r.code)));
  assert.equal(em.checkForeign("xiao-nrf52840", new Uint8Array([0xe9])).plan, null);
  assert.equal(em.checkForeign("xiao-nrf54l15", new TextEncoder().encode(":00000001FF\n")).format, "IntelHex");
  for (const bad of [new Uint8Array(512).fill(0x55), cat("UF2\n", randomBytes(508))]) {
    assert.equal(em.checkForeign("heltec-t1", bad).plan, null);
  }
});

// ---- OTA package and manifest ----
function otaPackage(kp, { board = "xiao-esp32s3", role = "repeater", body } = {}) {
  body ??= (() => {
    const b = Buffer.alloc(64);
    b[0] = 0xe9;
    b.writeUInt16LE(9, 12);
    return b;
  })();
  const h = Buffer.alloc(160);
  h.write("EMBEROTA", 0, "latin1");
  h.writeUInt16LE(1, 8);
  h.write(board, 12, "latin1");
  h.write(role, 28, "latin1");
  h.write("1.19.0.2", 44, "latin1");
  h.writeUInt32LE(body.length, 60);
  sha256(body).copy(h, 64);
  sign(null, h.subarray(0, 96), kp.priv).copy(h, 96);
  return cat(h, body);
}

test("inspectOta: everything but the signature", () => {
  const kp = keyPair(7);
  const pkg = otaPackage(kp, { board: "lilygo-tdeck", role: "companion" });
  const body = pkg.subarray(160);
  assert.deepEqual(em.inspectOta(pkg, "lilygo-tdeck", "companion"), {
    board: "lilygo-tdeck",
    role: "companion",
    version: "1.19.0.2",
    bodyOffset: 160,
    bodyLen: 64,
    sha256: sha256(body).toString("hex"),
    unsigned: false,
  });
  // A bad signature is the device's to refuse; the unsigned flag is reported.
  const forged = Buffer.from(pkg);
  forged[100] ^= 1;
  assert.equal(em.inspectOta(forged, "lilygo-tdeck", "companion").unsigned, false);
  const unsigned = Buffer.from(pkg);
  unsigned[10] |= 1;
  assert.equal(em.inspectOta(unsigned, "lilygo-tdeck", "companion").unsigned, true);
  assert.match(em.inspectOta(pkg, "lilygo-tdeck", "companion").sha256, /^[0-9a-f]{64}$/);
  throwsCode(() => em.inspectOta(pkg, "lilygo-tdeck", "repeater"), "E_OTA_ROLE");
  throwsCode(() => em.inspectOta(pkg, "xiao-esp32s3", "companion"), "E_OTA_BOARD");
  throwsCode(() => em.inspectOta(new Uint8Array(0), "lilygo-tdeck", "companion"), "E_OTA_MAGIC");
  throwsCode(() => em.inspectOta(pkg.subarray(0, 200), "lilygo-tdeck", "companion"), "E_OTA_LENGTH");
  const flipped = Buffer.from(pkg);
  flipped[flipped.length - 1] ^= 1;
  throwsCode(() => em.inspectOta(flipped, "lilygo-tdeck", "companion"), "E_OTA_HASH");
  const notApp = otaPackage(kp, { board: "lilygo-tdeck", role: "companion", body: Buffer.alloc(64) });
  throwsCode(() => em.inspectOta(notApp, "lilygo-tdeck", "companion"), "E_OTA_NOT_APP");
});

test("verifyOta: a signed package, and every refusal", () => {
  const kp = keyPair(7);
  const pkg = otaPackage(kp);
  assert.deepEqual(em.verifyOta(pkg, "xiao-esp32s3", "repeater", kp.pub), {
    board: "xiao-esp32s3",
    role: "repeater",
    version: "1.19.0.2",
    bodyOffset: 160,
    bodyLen: 64,
  });
  assert.equal(em.verifyOta(pkg, "xiao-esp32s3", "repeater-uplink", kp.pub).role, "repeater");
  throwsCode(() => em.verifyOta(pkg, "xiao-esp32s3", "sensor", kp.pub), "E_OTA_ROLE");
  throwsCode(() => em.verifyOta(pkg, "rak3112", "repeater", kp.pub), "E_OTA_BOARD");
  throwsCode(() => em.verifyOta(pkg, "xiao-esp32s3", "repeater", keyPair(8).pub), "E_OTA_SIGNATURE");
  throwsCode(() => em.verifyOta(pkg, "xiao-esp32s3", "repeater", kp.pub.subarray(1)), "E_INPUT");
  throwsCode(() => em.verifyOta(pkg, "xiao-esp32s3", "bringup", kp.pub), "E_INPUT");
  // Hostile packages.
  throwsCode(() => em.verifyOta(new Uint8Array(0), "xiao-esp32s3", "repeater", kp.pub), "E_OTA_MAGIC");
  throwsCode(() => em.verifyOta(pkg.subarray(0, 159), "xiao-esp32s3", "repeater", kp.pub), "E_OTA_MAGIC");
  throwsCode(() => em.verifyOta(pkg.subarray(0, 200), "xiao-esp32s3", "repeater", kp.pub), "E_OTA_LENGTH");
  throwsCode(() => em.verifyOta(randomBytes(4096), "xiao-esp32s3", "repeater", kp.pub), "E_OTA_MAGIC");
  const flipped = Buffer.from(pkg);
  flipped[flipped.length - 1] ^= 1;
  throwsCode(() => em.verifyOta(flipped, "xiao-esp32s3", "repeater", kp.pub), "E_OTA_HASH");
  const unsigned = Buffer.from(pkg);
  unsigned[10] |= 1;
  throwsCode(() => em.verifyOta(unsigned, "xiao-esp32s3", "repeater", kp.pub), "E_OTA_UNSIGNED");
  const notApp = otaPackage(kp, { body: Buffer.alloc(64) });
  throwsCode(() => em.verifyOta(notApp, "xiao-esp32s3", "repeater", kp.pub), "E_OTA_NOT_APP");
  const text = Buffer.from(pkg);
  text[12 + 13] = 0x01; // a control character in the board field
  throwsEm(() => em.verifyOta(text, "xiao-esp32s3", "repeater", kp.pub));
});

test("inspectOta and verifyOta: the T-Beam Supreme's short header name", () => {
  const kp = keyPair(7);
  const supreme = "lilygo-tbeam-supreme";
  const pkg = otaPackage(kp, { board: "tbeam-supreme" });
  // The result names the board canonically, as boards() does.
  assert.equal(em.inspectOta(pkg, supreme, "repeater").board, supreme);
  assert.equal(em.verifyOta(pkg, supreme, "repeater", kp.pub).board, supreme);
  // Refused for another board, and another board's package is refused for the Supreme.
  const other = otaPackage(kp, { board: "heltec-v3" });
  for (const [p, board] of [
    [pkg, "heltec-v3"],
    [pkg, "tbeam-supreme"],
    [other, supreme],
  ]) {
    throwsCode(() => em.inspectOta(p, board, "repeater"), "E_OTA_BOARD");
    throwsCode(() => em.verifyOta(p, board, "repeater", kp.pub), "E_OTA_BOARD");
  }
});

test("verifyManifest: one key per call, domain separated, strict lengths", () => {
  const kp = keyPair(3);
  const manifest = new TextEncoder().encode('{"format":1}');
  const sig = sign(null, cat("EMBERMESH-MANIFEST-1\0", manifest), kp.priv);
  assert.equal(em.verifyManifest(kp.pub, manifest, u8(sig)), true);
  assert.equal(em.verifyManifest(kp.pub, new TextEncoder().encode('{"format":2}'), u8(sig)), false);
  assert.equal(em.verifyManifest(keyPair(4).pub, manifest, u8(sig)), false);
  assert.equal(em.verifyManifest(kp.pub, manifest, u8(sign(null, manifest, kp.priv))), false);
  assert.equal(em.verifyManifest(new Uint8Array(32), manifest, u8(sig)), false);
  assert.equal(em.verifyManifest(new Uint8Array(32).fill(0xff), manifest, u8(sig)), false);
  assert.equal(em.verifyManifest(kp.pub, new Uint8Array(0), randomBytes(64)), false);
  throwsCode(() => em.verifyManifest(kp.pub, manifest, u8(sig).subarray(1)), "E_INPUT");
  throwsCode(() => em.verifyManifest(kp.pub.subarray(1), manifest, u8(sig)), "E_INPUT");
});

// ---- nRF52 bootloader drive ----
const INFO =
  "UF2 Bootloader 0.6.1 lib/nrfx (v2.0.0) lib/tinyusb\nModel: Seeed XIAO nRF52840 Sense\nBoard-ID: Seeed_XIAO_nRF52840_Sense\nSoftDevice: S140 version 6.1.1\n";

test("checkBootInfo keeps the Wio Tracker L1 and WisMesh Tag ids to their own boards", () => {
  const info = (model, boardId) => ({ version: "UF2 Bootloader 0.9.2", model, boardId });
  const l1 = info("Seeed TRACKER L1", "TRACKER L1");
  const tag = info("WisMesh Tag", "WisMesh-Tag");
  assert.equal(em.checkBootInfo("seeed-wio-tracker-l1", l1), "match");
  assert.equal(em.checkBootInfo("rak-wismesh-tag", tag), "match");
  for (const board of ["xiao-nrf52840", "seeed-sensecap-solar", "rak-wismesh-tag"]) {
    throwsCode(() => em.checkBootInfo(board, l1), "E_BOOT_OTHER_BOARD");
  }
  for (const board of ["rak4631", "rak3401-1w", "seeed-wio-tracker-l1"]) {
    throwsCode(() => em.checkBootInfo(board, tag), "E_BOOT_OTHER_BOARD");
  }
  const rak = info("WisBlock RAK4631", "WisBlock-RAK4631-Board");
  // A factory Tag has the RAK4631's bootloader. The unsupported L1 1W is refused by name.
  assert.equal(em.checkBootInfo("rak-wismesh-tag", rak), "match");
  throwsCode(() => em.checkBootInfo("seeed-wio-tracker-l1", rak), "E_BOOT_OTHER_BOARD");
  throwsCode(() => em.checkBootInfo("seeed-wio-tracker-l1", info("", "TRACKER L1 1W")), "E_BOOT_OTHER_BOARD");
});

test("checkBootInfo keeps the ThinkNode ids apart", () => {
  const info = (model, boardId) => ({ version: "UF2 Bootloader 0.9.2", model, boardId });
  const m3 = info("ELECROW ThinkNode-M3", "nRF52840-ThinkNode-M3-v1");
  assert.equal(em.checkBootInfo("elecrow-thinknode-m3", m3), "match");
  for (const board of ["rak4631", "heltec-t114", "seeed-t1000e", "rak-wismesh-tag"]) {
    throwsCode(() => em.checkBootInfo(board, m3), "E_BOOT_OTHER_BOARD");
  }
  for (const n of ["1", "6"]) {
    const other = info(`ELECROW ThinkNodeM${n}`, `nRF52840-ThinkNodeM${n}-v1`);
    throwsCode(() => em.checkBootInfo("elecrow-thinknode-m3", other), "E_BOOT_OTHER_BOARD");
  }
  const m1 = info("ELECROW ThinkNodeM1", "nRF52840-ThinkNodeM1-v1");
  assert.equal(em.checkBootInfo("elecrow-thinknode-m1", m1), "match");
  assert.equal(em.checkBootInfo("elecrow-thinknode-m1", info("?", "Mystery")), "unknown");
  for (const board of ["lilygo-techo", "rak4631"]) {
    throwsCode(() => em.checkBootInfo(board, m1), "E_BOOT_OTHER_BOARD");
  }
  const m6 = info("ELECROW ThinkNodeM6", "nRF52840-ThinkNodeM6-v1");
  for (const other of [m3, m6]) {
    throwsCode(() => em.checkBootInfo("elecrow-thinknode-m1", other), "E_BOOT_OTHER_BOARD");
  }
});

test("checkBootInfo keeps the T-Echo and the T-Echo Lite apart", () => {
  const info = (model, boardId) => ({ version: "UF2 Bootloader 0.6.1", model, boardId });
  const lite = info("Lilygo", "T-Echo-Lite-nRF52840");
  assert.equal(em.checkBootInfo("lilygo-techo-lite", lite), "match");
  for (const board of ["lilygo-techo", "elecrow-thinknode-m1", "xiao-nrf52840"]) {
    throwsCode(() => em.checkBootInfo(board, lite), "E_BOOT_OTHER_BOARD");
  }
  for (const id of ["nRF52840-TEcho-v1", "LilyGo-T-Echo-v1"]) {
    const techo = info("LilyGo T-Echo", id);
    assert.equal(em.checkBootInfo("lilygo-techo", techo), "match");
    throwsCode(() => em.checkBootInfo("lilygo-techo-lite", techo), "E_BOOT_OTHER_BOARD");
  }
});

test("the T-Echo Lite takes no OTAFIX build, the T-Echo's included", () => {
  const { pinned } = LOCK.find((e) => e.board === "lilygo-techo");
  const lite = "UF2 Bootloader 0.6.1\nModel: Lilygo\nBoard-ID: T-Echo-Lite-nRF52840\nSoftDevice: S140 version 6.1.1\n";
  throwsCode(() => em.otafixCheck("lilygo-techo-lite", lite, JSON.stringify(pinned)), "E_OTAFIX_BOARD");
  assert.equal(LOCK.some((e) => e.board === "lilygo-techo-lite"), false);
});

test("parseBootInfo and checkBootInfo", () => {
  const i = em.parseBootInfo(INFO);
  assert.deepEqual(i, {
    version: "UF2 Bootloader 0.6.1",
    model: "Seeed XIAO nRF52840 Sense",
    boardId: "Seeed_XIAO_nRF52840_Sense",
    softdevice: "S140 version 6.1.1",
  });
  assert.equal(em.checkBootInfo("xiao-nrf52840", i), "match");
  assert.equal(em.parseBootInfo("UF2 Bootloader 0.9.0\nModel: mesh-node-t1\nBoard-ID: mesh-node-t1\n").softdevice, null);
  assert.equal(em.checkBootInfo("lilygo-techo", { version: "v", model: "?", boardId: "Mystery" }), "unknown");
  throwsCode(() => em.checkBootInfo("rak3401-1w", i), "E_BOOT_OTHER_BOARD");
  // Hostile text: empty, not a bootloader, too long, control characters.
  throwsCode(() => em.parseBootInfo(""), "E_BOOT_INFO");
  throwsCode(() => em.parseBootInfo("hello\nworld\n"), "E_BOOT_INFO");
  throwsCode(() => em.parseBootInfo("Model: x\n".repeat(20000)), "E_BOOT_INFO");
  const ctl = em.parseBootInfo("UF2\nBoard-ID: a\u001b[2Jb\n\ud800");
  assert.ok(!/[\u0000-\u001f]/.test(ctl.boardId));
  // Hostile objects.
  throwsCode(() => em.checkBootInfo("xiao-nrf52840", null), "E_INPUT");
  throwsCode(() => em.checkBootInfo("xiao-nrf52840", { version: 1, model: "", boardId: "" }), "E_INPUT");
  throwsCode(() => em.checkBootInfo("xiao-nrf52840", {}), "E_INPUT");
  throwsCode(() => em.checkBootInfo("xiao", i), "E_BOARD_UNKNOWN");
});

function uf2(base, limit, fill = (n) => (n * 7) & 0xff, family = 0xada52840) {
  const blocks = (limit - base) / 256;
  const out = Buffer.alloc(blocks * 512);
  for (let n = 0; n < blocks; n++) {
    const b = out.subarray(n * 512, (n + 1) * 512);
    b.writeUInt32LE(0x0a324655, 0);
    b.writeUInt32LE(0x9e5d5157, 4);
    b.writeUInt32LE(0x2000, 8);
    b.writeUInt32LE(base + n * 256, 12);
    b.writeUInt32LE(256, 16);
    b.writeUInt32LE(n, 20);
    b.writeUInt32LE(blocks, 24);
    b.writeUInt32LE(family, 28);
    b.fill(fill(n), 32, 288);
    b.writeUInt32LE(0x0ab16f30, 508);
  }
  return out;
}

test("appFromCurrentUf2 and classifyApp", () => {
  const cur = uf2(0x27000, 0xd0000);
  const app = em.appFromCurrentUf2("xiao-nrf52840", u8(cur));
  assert.equal(app.length, 0xd0000 - 0x27000);
  assert.equal(app[256], (1 * 7) & 0xff);
  assert.equal(em.classifyApp("xiao-nrf52840", app), "foreign");
  assert.equal(em.classifyApp("xiao-nrf52840", new Uint8Array(app.length).fill(0xff)), "blank");
  throwsCode(() => em.classifyApp("xiao-nrf52840", app.subarray(1)), "E_SIZE");
  throwsCode(() => em.classifyApp("xiao-esp32s3", app), "E_LAYOUT");
  // Hostile UF2: empty, odd size, random, short (missing blocks), wrong magic, wrong board.
  throwsCode(() => em.appFromCurrentUf2("xiao-nrf52840", new Uint8Array(0)), "E_UF2");
  throwsCode(() => em.appFromCurrentUf2("xiao-nrf52840", cur.subarray(0, 511)), "E_UF2");
  throwsCode(() => em.appFromCurrentUf2("xiao-nrf52840", randomBytes(512 * 4)), "E_UF2");
  throwsCode(() => em.appFromCurrentUf2("xiao-nrf52840", u8(uf2(0x27000, 0x28000))), "E_UF2");
  throwsCode(() => em.appFromCurrentUf2("heltec-t1", u8(uf2(0x27000, 0xd0000))), "E_UF2");
  throwsCode(() => em.appFromCurrentUf2("xiao-nrf54l15", u8(cur)), "E_LAYOUT");
  const big = new Uint8Array(9 * 1024 * 1024);
  throwsCode(() => em.appFromCurrentUf2("xiao-nrf52840", big), "E_UF2");
});

test("bondFromCurrentUf2: the bond window, any single family", () => {
  // The whole flash from 0x1000 up to the end of /lfs, in the stock T1 bootloader's family.
  const cur = uf2(0x1000, 0xf4000, (n) => (n * 3) & 0xff, 0x239a0071);
  const bond = em.bondFromCurrentUf2("heltec-t1", u8(cur));
  assert.equal(bond.length, 0x4000);
  const at = (0xd0000 - 0x1000) / 256;
  assert.equal(bond[0], (at * 3) & 0xff);
  assert.equal(bond[0x3f00], ((at + 63) * 3) & 0xff);
  // The usual family too, and the same window on the other nRF52840 boards.
  const own = uf2(0xd0000, 0xd4000);
  assert.equal(em.bondFromCurrentUf2("xiao-nrf52840", u8(own)).length, 0x4000);
  assert.equal(em.bondFromCurrentUf2("lilygo-techo", u8(own))[256], 7);
  // Does not cover the window: short at either end, absent, empty.
  throwsCode(() => em.bondFromCurrentUf2("heltec-t1", u8(uf2(0xd0000, 0xd3f00))), "E_UF2");
  throwsCode(() => em.bondFromCurrentUf2("heltec-t1", u8(uf2(0xd0100, 0xd4000))), "E_UF2");
  throwsCode(() => em.bondFromCurrentUf2("heltec-t1", u8(uf2(0x26000, 0xd0000))), "E_UF2");
  throwsCode(() => em.bondFromCurrentUf2("heltec-t1", new Uint8Array(0)), "E_UF2");
  throwsCode(() => em.bondFromCurrentUf2("heltec-t1", cur.subarray(0, 511)), "E_UF2");
  throwsCode(() => em.bondFromCurrentUf2("heltec-t1", randomBytes(512 * 4)), "E_UF2");
  const mixed = Buffer.from(own);
  mixed.writeUInt32LE(0x239a0071, 512 * 5 + 28);
  throwsCode(() => em.bondFromCurrentUf2("heltec-t1", u8(mixed)), "E_UF2");
  throwsCode(() => em.bondFromCurrentUf2("xiao-nrf54l15", u8(own)), "E_LAYOUT");
  throwsCode(() => em.bondFromCurrentUf2("xiao-esp32s3", u8(own)), "E_LAYOUT");
  throwsCode(() => em.bondFromCurrentUf2("xiao", u8(own)), "E_BOARD_UNKNOWN");
  throwsCode(() => em.bondFromCurrentUf2("heltec-t1", new Uint8Array(9 * 1024 * 1024)), "E_UF2");
});

// ---- OTAFIX ----
const T1_STOCK =
  "UF2 Bootloader 0.9.0-2-g836c8dc-dirty lib/nrfx (v2.0.0) lib/tinyusb (0.10.1-293-gaf8e5a90)\nModel: mesh-node-t1\nBoard-ID: mesh-node-t1\nDate: Jan  1 2025\nSoftDevice: S140 version 6.1.1\n";
const OTAFIX_VERSION = "0.9.2-OTAFIX2.3-BP1.4";
const info = (version, id, sd = "S140 version 6.1.1") =>
  `UF2 Bootloader ${version} lib/nrfx (v2.0.0)\nModel: m\nBoard-ID: ${id}\n${sd ? `SoftDevice: ${sd}\n` : ""}`;
const SEEED_SENSE_STOCK_611 =
  "UF2 Bootloader 0.6.1 lib/nrfx (v2.0.0)\nModel: Seeed XIAO nRF52840 Sense\nBoard-ID: Seeed_XIAO_nRF52840_Sense\nSoftDevice: S140 version 6.1.1\nDate: Sep  2 2020\n";
const XIAO_STOCK_730 =
  "UF2 Bootloader 0.6.1 lib/nrfx (v2.0.0) lib/tinyusb (0.10.1-293-gaf8e5a90) lib/uf2 (remotes/origin/configupdate-9-gadbb8c7)\nModel: Seeed XIAO nRF52840\nBoard-ID: Seeed_XIAO_nRF52840_Sense\nSoftDevice: S140 version 7.3.0\nDate: Nov 12 2021\n";
// The entries of .github/otafix.lock, as the manifest's `bootloader` object has them.
const LOCK = [
  ["xiao-nrf52840", "nRF52840-SeeedXiao-v1", [], "S140 7.3.0"],
  ["xiao-nrf52840", "nRF52840-SeeedXiaoSense-v1", ["Seeed_XIAO_nRF52840_Sense"], "S140 7.3.0"],
  ["heltec-t1", "Heltec-T1", ["mesh-node-t1"], "S140 6.1.1"],
  ["lilygo-techo", "nRF52840-TEcho-v1", [], "S140 6.1.1"],
  ["rak3401-1w", "WisBlock-RAK3401-Board", ["WisBlock-RAK4631-Board"], "S140 6.1.1"],
].map(([board, boardId, replacesBoardIds, softdevice]) => ({
  board,
  pinned: {
    name: "OTAFIX",
    version: OTAFIX_VERSION,
    boardId,
    softdevice,
    replacesBoardIds,
    upstreamUrl: "https://example.invalid/x.uf2",
    upstreamSha256: "00",
  },
}));

test("otafixCheck and otafixAfterCheck: every lock entry", () => {
  for (const { board, pinned } of LOCK) {
    const json = JSON.stringify(pinned);
    const stockId = pinned.replacesBoardIds[0] ?? pinned.boardId;
    const plan = em.otafixCheck(board, info("0.6.1", stockId, pinned.softdevice), json);
    assert.deepEqual(plan, {
      stock: pinned.replacesBoardIds.length > 0,
      from: "UF2 Bootloader 0.6.1",
      to: OTAFIX_VERSION,
      appBase: pinned.softdevice === "S140 7.3.0" ? 0x27000 : 0x26000,
    });
    const after = info(OTAFIX_VERSION, pinned.boardId);
    em.otafixAfterCheck(after, json);
    throwsCode(() => em.otafixCheck(board, after, json), "E_OTAFIX_NOT_NEWER");
    // The old text after the update means it did not take.
    throwsCode(() => em.otafixAfterCheck(info("0.6.1", stockId), json), "E_OTAFIX_NOT_APPLIED");
    // The pinned SoftDevice of another family is refused on this board.
    const swapped = { ...pinned, softdevice: pinned.softdevice === "S140 7.3.0" ? "S140 6.1.1" : "S140 7.3.0" };
    throwsCode(() => em.otafixCheck(board, info("0.6.1", stockId), JSON.stringify(swapped)), "E_OTAFIX_SD");
  }
});

test("otafixCheck: the installed SoftDevice must be the pinned one", () => {
  const sense = JSON.stringify(LOCK[1].pinned);
  throwsCode(() => em.otafixCheck("xiao-nrf52840", SEEED_SENSE_STOCK_611, sense), "E_OTAFIX_SD");
  assert.equal(em.otafixCheck("xiao-nrf52840", XIAO_STOCK_730, sense).appBase, 0x27000);
  // Unknown SoftDevice (no line, as the stock T1 prints): allowed as before.
  const t1 = "UF2 Bootloader 0.9.0-2-g836c8dc-dirty\nModel: mesh-node-t1\nBoard-ID: mesh-node-t1\n";
  assert.equal(em.parseBootInfo(t1).softdevice, null);
  em.otafixCheck("heltec-t1", t1, JSON.stringify(LOCK[2].pinned));
  // RAK and T-Echo with a matching SoftDevice.
  for (const i of [3, 4]) {
    const { board, pinned } = LOCK[i];
    em.otafixCheck(board, info("0.6.1", pinned.replacesBoardIds[0] ?? pinned.boardId, "S140 version 6.1.1"), JSON.stringify(pinned));
  }
});

test("otafixCheck: the stock T1 and the refusals", () => {
  const t1 = JSON.stringify(LOCK[2].pinned);
  const plan = em.otafixCheck("heltec-t1", T1_STOCK, t1);
  assert.equal(plan.stock, true);
  assert.equal(plan.appBase, 0x26000);
  // replacesBoardIds is optional.
  const { replacesBoardIds, ...noReplaces } = LOCK[2].pinned;
  throwsCode(() => em.otafixCheck("heltec-t1", T1_STOCK, JSON.stringify(noReplaces)), "E_OTAFIX_BOARD");
  throwsCode(() => em.otafixCheck("heltec-t1", info("0.9.0", "nRF52840-TEcho-v1"), t1), "E_OTAFIX_BOARD");
  for (const v of [OTAFIX_VERSION, "0.9.2-OTAFIX2.4-BP1.0", "0.9.3", "1.0.0"]) {
    throwsCode(() => em.otafixCheck("heltec-t1", info(v, "Heltec-T1"), t1), "E_OTAFIX_NOT_NEWER", v);
  }
  for (const v of ["0.9.2", "0.9.2-OTAFIX2.2-BP1.4", "0.9.1"]) {
    em.otafixCheck("heltec-t1", info(v, "Heltec-T1"), t1);
  }
  // An unreadable version: only from a stock Board-ID.
  throwsCode(() => em.otafixCheck("heltec-t1", "UF2 Bootloader\nModel: m\nBoard-ID: Heltec-T1\n", t1), "E_OTAFIX_VERSION");
  em.otafixCheck("heltec-t1", "UF2 Bootloader\nModel: m\nBoard-ID: mesh-node-t1\n", t1);
  // Boards that are not nRF52840, unknown names, hostile info text and pins.
  throwsCode(() => em.otafixCheck("xiao-esp32s3", T1_STOCK, t1), "E_LAYOUT");
  throwsCode(() => em.otafixCheck("t1", T1_STOCK, t1), "E_BOARD_UNKNOWN");
  throwsCode(() => em.otafixCheck("heltec-t1", "", t1), "E_BOOT_INFO");
  throwsCode(() => em.otafixAfterCheck("", t1), "E_BOOT_INFO");
  for (const bad of [
    "",
    "{",
    "null",
    "5",
    "[]",
    "{}",
    JSON.stringify({ ...LOCK[2].pinned, version: 5 }),
    JSON.stringify({ ...LOCK[2].pinned, version: "latest" }),
    JSON.stringify({ ...LOCK[2].pinned, boardId: "" }),
    JSON.stringify({ ...LOCK[2].pinned, replacesBoardIds: "mesh-node-t1" }),
    JSON.stringify({ ...LOCK[2].pinned, replacesBoardIds: [1] }),
    JSON.stringify({ ...LOCK[2].pinned, softdevice: "x".repeat(300) }),
    "x".repeat(20000),
  ]) {
    throwsEm(() => em.otafixCheck("heltec-t1", T1_STOCK, bad), bad.slice(0, 40));
    throwsEm(() => em.otafixAfterCheck(info(OTAFIX_VERSION, "Heltec-T1"), bad), bad.slice(0, 40));
  }
  throwsCode(() => em.otafixCheck("heltec-t1", T1_STOCK, "x".repeat(20000)), "E_INPUT");
});

// ---- GDFU ----
const GDFU_VERSION = "gdfu-2026.12.3-em1";
// The boards of .github/gdfu.lock, as the manifest's `bootloader` object has them.
const GDFU_LOCK = [
  ["xiao-nrf52840", "nRF52840-SeeedXiao-v1", [], "S140 7.3.0"],
  ["xiao-nrf52840", "nRF52840-SeeedXiaoSense-v1", ["Seeed_XIAO_nRF52840_Sense"], "S140 7.3.0"],
  ["rak3401-1w", "WisBlock-RAK3401-Board", ["WisBlock-RAK4631-Board"], "S140 6.1.1"],
  ["rak4631", "WisBlock-RAK4631-Board", [], "S140 6.1.1"],
  ["heltec-t114", "HT-n5262", [], "S140 6.1.1"],
  ["seeed-sensecap-solar", "nRF52840-SeeedSenseCAPSolarP1-v1", [], "S140 7.3.0"],
].map(([board, boardId, replacesBoardIds, softdevice]) => ({
  board,
  pinned: { name: "GDFU", version: GDFU_VERSION, boardId, softdevice, replacesBoardIds, band: "915" },
}));

test("gdfuCheck and gdfuAfterCheck: every board", () => {
  for (const { board, pinned } of GDFU_LOCK) {
    const json = JSON.stringify(pinned);
    const sd = pinned.softdevice;
    const appBase = sd === "S140 7.3.0" ? 0x27000 : 0x26000;
    const stock = info("0.6.1", pinned.replacesBoardIds[0] ?? pinned.boardId, sd);
    assert.deepEqual(em.gdfuCheck(board, stock, json, false), {
      from: "UF2 Bootloader 0.6.1",
      to: GDFU_VERSION,
      appBase,
      switching: true,
      reinstall: false,
    });
    const after = info(GDFU_VERSION, pinned.boardId, sd);
    em.gdfuAfterCheck(after, json);
    throwsCode(() => em.gdfuCheck(board, after, json, false), "E_GDFU_NOT_NEWER");
    const again = em.gdfuCheck(board, after, json, true);
    assert.equal(again.reinstall, true);
    assert.equal(again.switching, false);
    throwsCode(() => em.gdfuAfterCheck(stock, json), "E_GDFU_NOT_APPLIED");
    throwsCode(() => em.gdfuCheck(board, info("gdfu-2027.1.1", pinned.boardId, sd), json, true), "E_GDFU_NOT_NEWER");
    throwsCode(() => em.gdfuCheck(board, info("gdfu-x", pinned.boardId, sd), json, true), "E_GDFU_VERSION");
    throwsCode(() => em.gdfuCheck(board, info("0.6.1", pinned.boardId, ""), json, false), "E_GDFU_SD");
    throwsCode(() => em.gdfuCheck(board, info("0.6.1", "nope", sd), json, false), "E_GDFU_BOARD");
  }
});

test("gdfuCheck and otafixCheck: a stock id under GDFU is another board", () => {
  const rak = GDFU_LOCK[2];
  const drive = info("gdfu-2026.12.2", "WisBlock-RAK4631-Board", "S140 6.1.1");
  throwsCode(() => em.gdfuCheck(rak.board, drive, JSON.stringify(rak.pinned), false), "E_GDFU_BOARD");
  const otafix = { ...rak.pinned, name: "OTAFIX", version: "0.9.2-OTAFIX2.3-BP1.4" };
  throwsCode(() => em.otafixCheck(rak.board, drive, JSON.stringify(otafix)), "E_OTAFIX_BOARD");
});

test("gdfuCheck: hostile pins, boards and text", () => {
  const { pinned } = GDFU_LOCK[0];
  const json = JSON.stringify(pinned);
  const stock = info("0.6.1", pinned.boardId, pinned.softdevice);
  throwsCode(() => em.gdfuCheck("xiao-esp32s3", stock, json, false), "E_LAYOUT");
  throwsCode(() => em.gdfuCheck("nope", stock, json, false), "E_BOARD_UNKNOWN");
  throwsCode(() => em.gdfuCheck("xiao-nrf52840", "", json, false), "E_BOOT_INFO");
  throwsCode(() => em.gdfuCheck("xiao-nrf52840", stock, JSON.stringify({ ...pinned, name: "OTAFIX" }), false), "E_GDFU_INPUT");
  throwsCode(() => em.gdfuCheck("xiao-nrf52840", stock, JSON.stringify({ ...pinned, version: "latest" }), false), "E_GDFU_INPUT");
  throwsCode(() => em.gdfuCheck("xiao-nrf52840", stock, "x".repeat(20000), false), "E_INPUT");
  for (const bad of ["", "{", "null", "[]", "{}"]) {
    throwsEm(() => em.gdfuCheck("xiao-nrf52840", stock, bad, false), bad);
    throwsEm(() => em.gdfuAfterCheck(stock, bad), bad);
  }
});

test("otafixCheck: the way back from GDFU needs the SoftDevice line", () => {
  for (const { board, pinned } of LOCK) {
    const json = JSON.stringify(pinned);
    const plan = em.otafixCheck(board, info(GDFU_VERSION, pinned.boardId, pinned.softdevice), json);
    assert.equal(plan.to, OTAFIX_VERSION);
    throwsCode(() => em.otafixCheck(board, info(GDFU_VERSION, pinned.boardId, ""), json), "E_OTAFIX_SD");
  }
});

// ---- maint ----
function response(status, seq, payload) {
  const head = Buffer.from([0x5a, status, seq, payload.length & 0xff, payload.length >> 8]);
  const body = cat(head, payload);
  const c = Buffer.alloc(4);
  c.writeUInt32LE(crc32(body));
  return cat(body, c);
}

test("maint: encode, args and the receiver", () => {
  const f = em.maintEncode(1, 9, new Uint8Array(0));
  assert.deepEqual([...f.subarray(0, 5)], [0xa5, 1, 9, 0, 0]);
  assert.equal(f.length, 9);
  assert.equal(Buffer.from(f).readUInt32LE(5), crc32(f.subarray(0, 5)));
  assert.equal(em.maintReadArgs(2, 0x1000, 4096).length, 7);
  assert.equal(em.maintShaArgs(3, 0, 0x200000).length, 9);
  const sector = new Uint8Array(4096).fill(0xab);
  const w = em.maintWriteArgs(2, 0x1000, sector);
  assert.equal(w.length, 5 + 4096);
  assert.equal(em.maintEncode(3, 0, w).length, 9 + w.length);
  // Strict numbers and sizes.
  for (const bad of [0, 6, 1.5, -1, NaN, Infinity, "1"]) throwsCode(() => em.maintEncode(bad, 0, new Uint8Array(0)), "E_INPUT", `cmd ${bad}`);
  throwsCode(() => em.maintEncode(1, 256, new Uint8Array(0)), "E_INPUT");
  throwsCode(() => em.maintEncode(1, 0, new Uint8Array(5000)), "E_INPUT");
  throwsCode(() => em.maintReadArgs(2, 0, 4097), "E_INPUT");
  throwsCode(() => em.maintReadArgs(4, 0, 1), "E_INPUT");
  throwsCode(() => em.maintReadArgs(2, 2 ** 32, 1), "E_INPUT");
  throwsCode(() => em.maintShaArgs(1, 4294967295, 2), "E_INPUT");
  throwsCode(() => em.maintWriteArgs(2, 1, sector), "E_INPUT");
  throwsCode(() => em.maintWriteArgs(2, 0, sector.subarray(1)), "E_INPUT");

  const rx = new em.MaintReceiver();
  assert.equal(rx.next(), null);
  const r1 = response(0, 9, Buffer.from("hello"));
  assert.equal(rx.push(r1.subarray(0, 4)), 4);
  assert.equal(rx.next(), null);
  assert.equal(rx.push(r1.subarray(4)), r1.length - 4);
  const got = rx.next();
  assert.deepEqual({ status: got.status, seq: got.seq, payload: Buffer.from(got.payload).toString() }, { status: 0, seq: 9, payload: "hello" });
  assert.equal(rx.next(), null);
  rx.clear();
  // Hostile: a bad CRC throws and the receiver then drops input until the gap.
  const bad = Buffer.from(r1);
  bad[bad.length - 1] ^= 1;
  rx.push(bad);
  throwsCode(() => rx.next(), "E_MAINT_CRC");
  assert.equal(rx.push(r1), r1.length);
  assert.equal(rx.next(), null);
  rx.gap();
  rx.push(r1);
  assert.equal(rx.next().seq, 9);
  // A request magic, an oversize length, an unknown status, random bytes.
  rx.clear();
  rx.push(Uint8Array.of(0xa5, 1, 0, 0, 0));
  throwsCode(() => rx.next(), "E_MAINT_MAGIC");
  rx.clear();
  rx.push(Uint8Array.of(0x5a, 0, 0, 0xff, 0xff));
  throwsCode(() => rx.next(), "E_MAINT_OVERSIZE");
  rx.clear();
  rx.push(response(99, 1, Buffer.alloc(0)));
  throwsCode(() => rx.next(), "E_MAINT_UNKNOWN");
  for (let i = 0; i < 200; i++) {
    rx.clear();
    rx.push(randomBytes(1 + (i % 64) * 70));
    try {
      rx.next();
    } catch (e) {
      assert.match(e.code, /^E_MAINT_/);
    }
  }
  // More than a frame at once: the rest is left for the caller.
  rx.clear();
  assert.equal(rx.push(new Uint8Array(100000)), 4110);
  rx.free();
});

function infoPayload({ protocol = 1, flags = 0, id = [1, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef], wdt = 0, regions, name = "test board" }) {
  const head = Buffer.alloc(18);
  head[0] = protocol;
  head[1] = flags;
  Buffer.from(id).copy(head, 2);
  head.writeUInt32LE(wdt, 13);
  head[17] = regions.length;
  const parts = [head];
  for (const [r, base, len] of regions) {
    const e = Buffer.alloc(9);
    e[0] = r;
    e.writeUInt32LE(base, 1);
    e.writeUInt32LE(len, 5);
    parts.push(e);
  }
  parts.push([name.length], Buffer.from(name));
  return u8(cat(...parts));
}

test("maintCheckInfo: the INFO reply against the layout", () => {
  const regions = [
    [1, 0xd0000, 0x4000],
    [2, 0xd4000, 0x20000],
    [3, 0, 0x200000],
  ];
  const ok = em.maintCheckInfo("xiao-nrf52840", infoPayload({ regions, wdt: 100, flags: 2 }), "0123456789abcdef");
  assert.deepEqual(ok, {
    deviceId: "0123456789ABCDEF",
    board: "test board",
    files: [
      { file: "bond.bin", region: 1, len: 0x4000 },
      { file: "lfs.bin", region: 2, len: 0x20000 },
      { file: "ext.bin", region: 3, len: 0x200000 },
    ],
    writeDisabled: true,
    wdtMs: 100,
  });
  assert.equal(em.maintCheckInfo("xiao-nrf52840", infoPayload({ regions }), null).deviceId, "0123456789ABCDEF");
  throwsCode(() => em.maintCheckInfo("xiao-nrf52840", infoPayload({ regions }), "FEDCBA9876543210"), "E_MAINT");
  throwsCode(() => em.maintCheckInfo("heltec-t1", infoPayload({ regions }), null), "E_MAINT");
  throwsCode(() => em.maintCheckInfo("xiao-nrf52840", infoPayload({ regions: regions.slice(0, 2) }), null), "E_MAINT");
  throwsCode(() => em.maintCheckInfo("xiao-nrf52840", infoPayload({ regions, protocol: 2 }), null), "E_MAINT");
  throwsCode(() => em.maintCheckInfo("xiao-nrf52840", infoPayload({ regions: [[1, 0xd0000, 0x8000], regions[1], regions[2]] }), null), "E_MAINT");
  // Hostile: empty, truncated, random, bad region code, a bad expectDevice.
  throwsCode(() => em.maintCheckInfo("xiao-nrf52840", new Uint8Array(0), null), "E_MAINT_INFO");
  throwsCode(() => em.maintCheckInfo("xiao-nrf52840", infoPayload({ regions }).subarray(0, 30), null), "E_MAINT_INFO");
  throwsCode(() => em.maintCheckInfo("xiao-nrf52840", infoPayload({ regions: [[9, 0, 1]] }), null), "E_MAINT_INFO");
  throwsCode(() => em.maintCheckInfo("xiao-nrf52840", randomBytes(60), null), "E_MAINT_INFO");
  throwsCode(() => em.maintCheckInfo("xiao-nrf52840", infoPayload({ regions }), "xyz"), "E_INPUT");
  const ctl = em.maintCheckInfo("rak3401-1w", infoPayload({ regions: regions.slice(0, 2), name: "a\u001b[2Jb" }), null);
  assert.ok(!/[\u0000-\u001f]/.test(ctl.board));
});

// ---- backup archive and envelope ----
function backupFiles(board = "xiao-nrf52840") {
  return {
    "board.txt": new TextEncoder().encode(em.boardText(board, "test", "0123456789ABCDEF")),
    "lfs.bin": new Uint8Array(0x20000).fill(0x11),
    "bond.bin": new Uint8Array(0x4000).fill(0x22),
  };
}

test("parseManifestSig: 128 lowercase hex and at most one newline, else E_SIG", () => {
  const hex = "0123456789abcdef".repeat(8);
  assert.deepEqual(Buffer.from(em.parseManifestSig(hex)), Buffer.from(hex, "hex"));
  assert.deepEqual(Buffer.from(em.parseManifestSig(hex + "\n")), Buffer.from(hex, "hex"));
  for (const bad of [hex + "\n\n", hex + "\r\n", " " + hex, hex.toUpperCase(), hex.slice(1), hex + "0", hex.slice(1) + "g", "é".repeat(64), "", "\n"]) {
    throwsCode(() => em.parseManifestSig(bad), "E_SIG");
  }
});

test("unpackArchive leaves the caller's tar alone (its copy is wiped, not the original)", () => {
  const tar = em.packArchive("xiao-nrf52840", backupFiles());
  const before = Buffer.from(tar);
  em.unpackArchive("xiao-nrf52840", tar);
  assert.deepEqual(Buffer.from(tar), before);
  assert.ok(Buffer.from(em.unpackArchive("xiao-nrf52840", tar).files["lfs.bin"]).length > 0);
  throwsCode(() => em.unpackArchive("xiao-nrf52840", tar.subarray(0, 700)), "E_TAR");
});

test("boardText, packArchive, unpackArchive round trip", () => {
  assert.equal(
    em.boardText("xiao-nrf52840", "a\nb", "0123456789ABCDEF"),
    "format=1\nboard=xiao-nrf52840\nchip=nRF52840\nsource=a?b\ndevice=0123456789ABCDEF\n",
  );
  assert.ok(!em.boardText("xiao-nrf52840", "x", "nope").includes("device="));
  const files = backupFiles();
  const tar = em.packArchive("xiao-nrf52840", files);
  assert.equal(tar.length % 512, 0);
  const u = em.unpackArchive("xiao-nrf52840", tar);
  assert.deepEqual(u.meta, {
    board: "xiao-nrf52840",
    chip: "nRF52840",
    source: "test",
    device: "0123456789ABCDEF",
    files: ["lfs.bin", "bond.bin"],
  });
  assert.deepEqual(Object.keys(u.files).sort(), ["board.txt", "bond.bin", "lfs.bin"].sort());
  assert.deepEqual(Buffer.from(u.files["lfs.bin"]), Buffer.from(files["lfs.bin"]));
});

test("packArchive and unpackArchive refuse hostile input", () => {
  const files = backupFiles();
  throwsCode(() => em.packArchive("xiao-nrf52840", { ...files, "evil.bin": new Uint8Array(4) }), "E_ARCHIVE");
  throwsCode(() => em.packArchive("xiao-nrf52840", { ...files, "../lfs.bin": new Uint8Array(4) }), "E_ARCHIVE");
  throwsCode(() => em.packArchive("xiao-nrf52840", { ...files, ".crc": new Uint8Array(4) }), "E_ARCHIVE");
  throwsCode(() => em.packArchive("xiao-nrf52840", { ...files, "lfs.bin": new Uint8Array(5) }), "E_MANIFEST");
  throwsCode(() => em.packArchive("xiao-nrf52840", { "lfs.bin": files["lfs.bin"] }), "E_ARCHIVE");
  throwsCode(() => em.packArchive("heltec-t1", files), "E_BOARD_TXT");
  throwsCode(() => em.packArchive("xiao-nrf52840", { ...files, "lfs.bin": "text" }), "E_INPUT");
  throwsCode(() => em.packArchive("xiao-nrf52840", { ...files, "lfs.bin": [1, 2] }), "E_INPUT");
  throwsCode(() => em.packArchive("xiao-nrf52840", null), "E_INPUT");
  throwsCode(() => em.packArchive("xiao-nrf52840", Object.fromEntries(Array.from({ length: 40 }, (_, i) => [`f${i}`, new Uint8Array(1)]))), "E_INPUT");

  const tar = Buffer.from(em.packArchive("xiao-nrf52840", files));
  throwsCode(() => em.unpackArchive("xiao-nrf52840", new Uint8Array(0)), "E_ARCHIVE");
  throwsCode(() => em.unpackArchive("xiao-nrf52840", u8(tar.subarray(0, 700))), "E_TAR");
  throwsCode(() => em.unpackArchive("xiao-nrf52840", u8(tar.subarray(0, 512))), "E_TAR");
  throwsEm(() => em.unpackArchive("xiao-nrf52840", randomBytes(4096)));
  throwsEm(() => em.unpackArchive("xiao-nrf52840", new Uint8Array(1024).fill(0xff)));
  const flipped = Buffer.from(tar);
  flipped[512 + 5] ^= 1; // a data byte of the first file
  throwsEm(() => em.unpackArchive("xiao-nrf52840", u8(flipped)));
  throwsEm(() => em.unpackArchive("heltec-t1", u8(tar)));
  const header = Buffer.from(tar);
  header[100] = 0x31; // the mode field: the header checksum no longer matches
  throwsCode(() => em.unpackArchive("xiao-nrf52840", u8(header)), "E_TAR");
  throwsCode(() => em.unpackArchive("xiao-nrf52840", new Uint8Array(65 * 1024 * 1024)), "E_TAR");
});

test("envelopeHeader and envelopeParse", () => {
  const params = { kdf: 1, mKib: 65536, t: 3, p: 1, salt: u8(randomBytes(16)), iv: u8(randomBytes(12)) };
  const h = em.envelopeHeader(params);
  assert.equal(h.length, 48);
  assert.equal(Buffer.from(h.subarray(0, 4)).toString(), "EMBK");
  const file = cat(h, randomBytes(64));
  const back = em.envelopeParse(u8(file));
  assert.deepEqual({ ...back, salt: [...back.salt], iv: [...back.iv] }, { ...params, salt: [...params.salt], iv: [...params.iv], ciphertextOffset: 48 });
  // Hostile parameters.
  throwsCode(() => em.envelopeHeader({ ...params, kdf: 2 }), "E_INPUT");
  throwsCode(() => em.envelopeHeader({ ...params, mKib: 1024 }), "E_ENVELOPE");
  throwsCode(() => em.envelopeHeader({ ...params, t: 2 }), "E_ENVELOPE");
  throwsCode(() => em.envelopeHeader({ ...params, p: 5 }), "E_ENVELOPE");
  throwsCode(() => em.envelopeHeader({ ...params, mKib: 2 ** 32 }), "E_INPUT");
  throwsCode(() => em.envelopeHeader({ ...params, t: 1.5 }), "E_INPUT");
  throwsCode(() => em.envelopeHeader({ ...params, salt: new Uint8Array(15) }), "E_INPUT");
  throwsCode(() => em.envelopeHeader({ ...params, iv: [1] }), "E_INPUT");
  throwsCode(() => em.envelopeHeader(undefined), "E_INPUT");
  // Hostile files.
  throwsCode(() => em.envelopeParse(new Uint8Array(0)), "E_ENVELOPE");
  throwsCode(() => em.envelopeParse(u8(file.subarray(0, 47))), "E_ENVELOPE");
  throwsCode(() => em.envelopeParse(u8(file.subarray(0, 60))), "E_ENVELOPE");
  throwsCode(() => em.envelopeParse(randomBytes(200)), "E_ENVELOPE");
  for (const [at, v] of [[4, 2], [5, 2], [6, 1], [7, 1], [11, 0xff], [15, 0xff], [19, 0xff]]) {
    const m = Buffer.from(file);
    m[at] = v;
    throwsCode(() => em.envelopeParse(u8(m)), "E_ENVELOPE", `byte ${at}`);
  }
});

test("no export panics on random or mutated input (a panic is a RuntimeError, not an EmError)", () => {
  const seeds = [
    em.packArchive("xiao-nrf52840", backupFiles()),
    otaPackage(keyPair(1)),
    merged().m,
    uf2(0x27000, 0x28000),
    em.envelopeHeader({ kdf: 1, mKib: 65536, t: 3, p: 1, salt: new Uint8Array(16), iv: new Uint8Array(12) }),
    response(0, 1, Buffer.from("x")),
    infoPayload({ regions: [[1, 0xd0000, 0x4000], [2, 0xd4000, 0x20000]] }),
  ];
  const kp = keyPair(1);
  const calls = [
    (b) => em.checkForeign("xiao-esp32s3", b, b.subarray(0, 0x1000)),
    (b) => em.checkForeign("xiao-nrf52840", b),
    (b) => em.checkForeign("xiao-nrf54l15", b),
    (b) => em.espTableKind("xiao-esp32s3", b),
    (b) => em.espAppBoard(b),
    (b) => em.espBoardGate("xiao-esp32s3", b),
    (b) => em.espBoardGate("heltec-v3", b),
    (b) => em.espReleaseLayout("xiao-esp32s3", b),
    (b) => em.verifyOta(b, "xiao-esp32s3", "repeater", kp.pub),
    (b) => em.verifyManifest(kp.pub, b, b.subarray(0, 64)),
    (b) => em.parseBootInfo(Buffer.from(b).toString("latin1")),
    (b) => em.appFromCurrentUf2("xiao-nrf52840", b),
    (b) => em.bondFromCurrentUf2("xiao-nrf52840", b),
    (b) => em.otafixCheck("heltec-t1", Buffer.from(b).toString("latin1"), Buffer.from(b).toString("latin1")),
    (b) => em.otafixAfterCheck(Buffer.from(b).toString("latin1"), Buffer.from(b).toString("latin1")),
    (b) => em.gdfuCheck("heltec-t114", Buffer.from(b).toString("latin1"), Buffer.from(b).toString("latin1"), true),
    (b) => em.gdfuAfterCheck(Buffer.from(b).toString("latin1"), Buffer.from(b).toString("latin1")),
    (b) => em.classifyApp("xiao-nrf52840", b),
    (b) => em.maintCheckInfo("xiao-nrf52840", b, null),
    (b) => em.unpackArchive("xiao-nrf52840", b),
    (b) => em.envelopeParse(b),
    (b) => {
      const rx = new em.MaintReceiver();
      try {
        for (let i = 0; i < 4; i++) {
          rx.push(b);
          rx.next();
        }
      } finally {
        rx.free();
      }
    },
  ];
  const rnd = (n) => u8(randomBytes(n));
  const inputs = [];
  for (let i = 0; i < 40; i++) inputs.push(rnd(i * 37));
  for (const seed of seeds) {
    inputs.push(u8(seed));
    for (let i = 0; i < 40; i++) {
      const m = Buffer.from(seed);
      for (let k = 0; k < 1 + (i % 4); k++) m[randomBytes(4).readUInt32LE() % m.length] = randomBytes(1)[0];
      inputs.push(u8(i % 5 === 0 ? m.subarray(0, randomBytes(4).readUInt32LE() % m.length) : m));
    }
  }
  for (const input of inputs) {
    for (const call of calls) {
      try {
        call(input);
      } catch (e) {
        assert.ok(e instanceof Error && /^E_[A-Z0-9_]+$/.test(e.code), `not an EmError: ${e?.constructor?.name} ${e}`);
      }
    }
  }
});
