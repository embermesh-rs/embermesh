#!/usr/bin/env node
// The T-Deck upload page's behaviour as an old tab: runs the page's own script (from the HTML
// file given) in node, against a stand-in DOM and a stand-in device, and checks that the page
// stops reading the status after a few failed reads or any 403, and asks for the code again
// instead of going on with the old one. No board, no browser, no network.
//
//   node page_old_tab.js fw-esp/web/handheld-update.html
//
// Prints PASS and FAIL lines; exits 1 on a failure.
"use strict";

const fs = require("fs");
const vm = require("vm");

const html = fs.readFileSync(process.argv[2], "utf8");
const script = html.slice(html.indexOf("<script>") + 8, html.indexOf("</script>"));
const CODE = "K7QM2XPA";

function element(id) {
  return {
    id, hidden: true, textContent: "", value: "", disabled: false, files: [],
    classList: { add() {}, remove() {}, toggle() {} },
    listeners: {},
    addEventListener(ev, f) { this.listeners[ev] = f; },
    focus() {}, append() {}, appendChild() {},
  };
}

// One page load: `device(path, token)` answers each request ({status, body} or "error").
function load(device) {
  const els = {};
  const timers = [];
  const requests = [];
  const ctx = {
    document: {
      getElementById: (id) => (els[id] = els[id] || element(id)),
      createElement: () => element(""),
    },
    location: { hash: "#K7QM-2XPA", pathname: "/u", search: "" },
    history: { replaceState() {} },
    window: {},
    crypto: {},
    setTimeout: (f) => { timers.push(f); return timers.length; },
    clearTimeout: () => { timers.length = 0; },
    fetch: async (path, opt) => {
      const token = opt.headers["X-EM-Token"];
      requests.push({ path, token });
      const a = device(path, token);
      if (a === "error") throw new TypeError("Failed to fetch");
      return {
        status: a.status, ok: a.status >= 200 && a.status < 300,
        text: async () => a.body, json: async () => JSON.parse(a.body),
      };
    },
    Object, String, Math, JSON, Array, Uint8Array, DataView, Error, TypeError, Promise,
    decodeURIComponent,
  };
  vm.createContext(ctx);
  vm.runInContext(script, ctx);
  return { els, timers, requests };
}

const settle = () => new Promise((r) => setImmediate(r));

// Runs the page's pending timer (one status read) and lets its promises settle.
async function step(p) {
  for (let i = 0; i < 5; i++) await settle();
  const t = p.timers.splice(0);
  for (const f of t) f();
  for (let i = 0; i < 5; i++) await settle();
}

const INFO = { status: 200, body: JSON.stringify({ board: "t", role: "c", version: "1", key: null, policy: "dev", slot_max: 9e6, wifi: "up" }) };
const RECEIVING = { status: 200, body: JSON.stringify({ state: "receiving", got: 1, total: 2 }) };

let fails = 0;
function check(ok, what, evidence) {
  console.log((ok ? "PASS " : "FAIL ") + what + (evidence ? ": " + evidence : ""));
  if (!ok) fails++;
}

async function scenario(name, statusAnswers, want) {
  let n = 0;
  const p = load((path) => {
    if (path === "/api/info") return INFO;
    const a = statusAnswers[Math.min(n, statusAnswers.length - 1)];
    n++;
    return a;
  });
  for (let i = 0; i < 12; i++) await step(p);
  const reads = p.requests.filter((r) => r.path === "/api/status").length;
  const asking = p.els.cc && p.els.cc.hidden === false;
  check(reads === want.reads, name + ": status reads", reads + " (want " + want.reads + ")");
  const going = want.going === true;
  check(p.timers.length === (going ? 1 : 0),
    name + (going ? ": the next read is scheduled" : ": no read left scheduled"));
  check(asking === want.asks, name + ": " + (want.asks ? "asks for the code" : "keeps going"),
    JSON.stringify(p.els.cerr ? p.els.cerr.textContent : ""));
  if (want.text) {
    check((p.els.cerr.textContent || "").includes(want.text), name + ": says " + JSON.stringify(want.text));
  }
  if (want.asks) {
    // Later answers (a new window) get nothing from this tab until a code is typed.
    const before = p.requests.length;
    for (let i = 0; i < 5; i++) await step(p);
    check(p.requests.length === before, name + ": nothing more sent with the old code");
  }
  check(p.requests.every((r) => r.token === CODE), name + ": only the code from the address was sent");
}

(async () => {
  // The device restarted or left the network mid-upload: five failed reads and it stops.
  await scenario("network errors",
    [RECEIVING, "error", "error", "error", "error", "error", RECEIVING],
    { reads: 6, asks: true, text: "Lost contact with the device" });
  // Four failures then an answer: it keeps going (13 reads in 12 steps plus the first).
  await scenario("four errors then answers",
    [RECEIVING, "error", "error", "error", "error", RECEIVING],
    { reads: 13, asks: false, going: true });
  // A server error counts as a failed read too.
  await scenario("server errors", [RECEIVING, { status: 500, body: "x" }],
    { reads: 6, asks: true });
  // Any 403 stops at once.
  await scenario("wrong code", [RECEIVING, { status: 403, body: "Wrong code" }],
    { reads: 2, asks: true, text: "not the one on the device" });
  await scenario("address locked out",
    [RECEIVING, { status: 403, body: "Locked out: too many wrong codes from this address" }],
    { reads: 2, asks: true, text: "Too many wrong codes from this computer" });
  await scenario("window closed by the network",
    [RECEIVING, { status: 403, body: "Upload window closed: too many wrong codes on this network" }],
    { reads: 2, asks: true, text: "Someone on this network may be trying codes." });
  await scenario("window closed", [RECEIVING, { status: 403, body: "Upload window closed" }],
    { reads: 2, asks: true, text: "Web upload is closed on the device" });
  await scenario("forbidden", [RECEIVING, { status: 403, body: "Forbidden" }],
    { reads: 2, asks: false });
  console.log("done: " + fails + " failed checks");
  process.exit(fails ? 1 : 0);
})();
