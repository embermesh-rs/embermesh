#!/usr/bin/env node
// The code box of the T-Deck upload page: the dash of XXXX-XXXX comes by itself. Runs the page's
// own script (from the HTML file given) in node against a stand-in code box that edits the way a
// browser does (typing, Backspace, Delete, paste; a caret; `input` events), and checks the value
// and the caret after each. No board, no browser, no network.
//
//   node page_code_dash.js fw-esp/web/handheld-update.html
//
// Prints PASS and FAIL lines; exits 1 on a failure.
"use strict";

const fs = require("fs");
const vm = require("vm");

const html = fs.readFileSync(process.argv[2], "utf8");
const script = html.slice(html.indexOf("<script>") + 8, html.indexOf("</script>"));

function element(id) {
  return {
    id, hidden: true, textContent: "", value: "", disabled: false, files: [],
    classList: { add() {}, remove() {}, toggle() {} },
    listeners: {},
    addEventListener(ev, f) { this.listeners[ev] = f; },
    focus() {}, append() {}, appendChild() {},
  };
}

// A page with no code in its address, so it asks for one; returns the code box.
function load() {
  const els = {};
  const ctx = {
    document: {
      getElementById: (id) => (els[id] = els[id] || element(id)),
      createElement: () => element(""),
    },
    location: { hash: "", pathname: "/u", search: "" },
    history: { replaceState() {} },
    window: {},
    crypto: {},
    setTimeout: () => 1,
    clearTimeout() {},
    fetch: async () => { throw new TypeError("no network"); },
    Object, String, Math, JSON, Array, Uint8Array, DataView, Error, TypeError, Promise,
    decodeURIComponent,
  };
  vm.createContext(ctx);
  vm.runInContext(script, ctx);
  const box = els.code;
  box.selectionStart = 0;
  box.setSelectionRange = (a) => { box.selectionStart = a; };
  return box;
}

// The browser's own edit, then the page's `input` handler.
function fire(box, inputType, composing) {
  box.listeners.input({ target: box, inputType, isComposing: !!composing });
}
function type(box, text) {
  for (const ch of text) {
    const p = box.selectionStart;
    box.value = box.value.slice(0, p) + ch + box.value.slice(p);
    box.selectionStart = p + 1;
    fire(box, "insertText");
  }
}
function back(box) {
  const p = box.selectionStart;
  if (p === 0) return;
  box.value = box.value.slice(0, p - 1) + box.value.slice(p);
  box.selectionStart = p - 1;
  fire(box, "deleteContentBackward");
}
function del(box) {
  const p = box.selectionStart;
  box.value = box.value.slice(0, p) + box.value.slice(p + 1);
  fire(box, "deleteContentForward");
}
function paste(box, text) {
  box.value = text;
  box.selectionStart = text.length;
  fire(box, "insertFromPaste");
}
function caret(box, p) { box.selectionStart = p; }

let fails = 0;
function is(box, value, at, what) {
  const ok = box.value === value && box.selectionStart === at;
  console.log((ok ? "PASS " : "FAIL ") + what + (ok ? "" : ": " + JSON.stringify(box.value) + " caret " + box.selectionStart + " (want " + JSON.stringify(value) + " caret " + at + ")"));
  if (!ok) fails++;
}

let b = load();
type(b, "K7Q");
is(b, "K7Q", 3, "three symbols, no dash yet");
type(b, "M");
is(b, "K7QM-", 5, "the fourth symbol brings the dash, caret after it");
type(b, "2XPA");
is(b, "K7QM-2XPA", 9, "eight symbols");

b = load();
type(b, "K7QM");
back(b);
is(b, "K7Q", 3, "Backspace over the dash takes the symbol before it, not stuck");
back(b);
is(b, "K7", 2, "and goes on");
type(b, "QM2");
is(b, "K7QM-2", 6, "typing again brings the dash back");

b = load();
paste(b, "K7QM-2XPA");
is(b, "K7QM-2XPA", 9, "pasted with the dash");
paste(b, "k7qm 2xpa");
is(b, "k7qm-2xpa", 9, "pasted lower case with a space: one dash, case left to code()");
paste(b, "K7QM2XPA");
is(b, "K7QM-2XPA", 9, "pasted without the dash");
paste(b, "K7QM");
is(b, "K7QM-", 5, "four pasted symbols");

b = load();
type(b, "K7QM-");
is(b, "K7QM-", 5, "a typed dash is not doubled");
type(b, "-2");
is(b, "K7QM-2", 6, "nor a second one");
b = load();
type(b, "K7-");
is(b, "K7", 2, "a dash typed early is dropped");

// Edits in the middle keep the caret by the same symbol.
b = load();
paste(b, "K7QM-2XPA");
caret(b, 6); // K7QM-2|XPA
back(b);
is(b, "K7QM-XPA", 5, "Backspace in the second group");
caret(b, 2); // K7|QM-XPA
type(b, "Z");
is(b, "K7ZQ-MXPA", 3, "a symbol typed in the first group moves the rest over the dash");
caret(b, 3);
del(b);
is(b, "K7ZM-XPA", 3, "Delete in the first group");
paste(b, "K7QM-2XPA");
caret(b, 4); // K7QM|-2XPA
del(b);
is(b, "K7QM-XPA", 5, "Delete before the dash takes the symbol after it");

// Characters that are no symbols are left for code() to refuse.
b = load();
type(b, "K7QM!");
is(b, "K7QM-!", 6, "a stray character stays in the box");

// No reformatting while an IME composes; at its end the value is formatted.
b = load();
b.value = "K7QM2";
b.selectionStart = 5;
fire(b, "insertCompositionText", true);
is(b, "K7QM2", 5, "not touched during composition");
b.listeners.compositionend({ target: b });
is(b, "K7QM-2", 6, "formatted when the composition ends");

process.exit(fails ? 1 : 0);
