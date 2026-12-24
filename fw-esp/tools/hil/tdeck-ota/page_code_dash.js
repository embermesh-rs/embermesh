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
  box.selectionEnd = 0;
  box.setSelectionRange = (a, z) => { box.selectionStart = a; box.selectionEnd = z === undefined ? a : z; };
  return box;
}

// The browser's own edit, then the page's `input` handler.
function pre(box) { box.listeners.beforeinput({ target: box }); }
function fire(box, inputType, composing) {
  box.selectionEnd = box.selectionStart;
  box.listeners.input({ target: box, inputType, isComposing: !!composing });
}
function type(box, text) {
  for (const ch of text) {
    pre(box);
    const p = box.selectionStart;
    box.value = box.value.slice(0, p) + ch + box.value.slice(p);
    box.selectionStart = p + 1;
    fire(box, "insertText");
  }
}
function back(box) {
  const p = box.selectionStart;
  if (p === 0) return;
  pre(box);
  box.value = box.value.slice(0, p - 1) + box.value.slice(p);
  box.selectionStart = p - 1;
  fire(box, "deleteContentBackward");
}
function del(box) {
  const p = box.selectionStart;
  pre(box);
  box.value = box.value.slice(0, p) + box.value.slice(p + 1);
  fire(box, "deleteContentForward");
}
function paste(box, text) {
  pre(box);
  box.value = text;
  box.selectionStart = text.length;
  fire(box, "insertFromPaste");
}
function caret(box, p) { box.setSelectionRange(p, p); }
// Removes the selected range [a, z) the way a browser does, for the given input type.
function cut(box, a, z, inputType) {
  box.setSelectionRange(a, z);
  pre(box);
  box.value = box.value.slice(0, a) + box.value.slice(z);
  box.selectionStart = a;
  fire(box, inputType);
}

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

// Only the dash selected: Backspace, Delete and Cut take no symbol nobody selected.
for (const type of ["deleteContentBackward", "deleteContentForward", "deleteByCut"]) {
  b = load();
  paste(b, "K7QM-2XPA");
  cut(b, 4, 5, type);
  is(b, "K7QM-2XPA", 5, "only the dash selected, " + type + ": the dash is restored, no symbol lost");
}
b = load();
paste(b, "K7QM-2XPA");
cut(b, 2, 7, "deleteByCut");
is(b, "K7PA", 2, "a cut across the dash");
b = load();
paste(b, "K7QM-2XPA");
cut(b, 1, 3, "deleteContentBackward");
is(b, "KM2X-PA", 1, "a selection over symbols deleted by Backspace");

// A keyboard that deletes the dash during composition: it does not come back to be deleted again.
b = load();
type(b, "K7QM");
for (const [from, want, at] of [["K7QM-", "K7Q", 3], ["K7Q", "K7", 2]]) {
  b.value = from;
  b.setSelectionRange(from.length, from.length);
  pre(b);
  b.value = from.slice(0, -1);
  b.selectionStart = b.value.length;
  fire(b, "deleteContentBackward", true);
  b.listeners.compositionend({ target: b });
  is(b, want, at, "composed Backspace from " + JSON.stringify(from));
}
process.exit(fails ? 1 : 0);
