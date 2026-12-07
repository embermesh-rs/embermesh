// Compares the API declared by the generated pkg/em_web.d.ts with the site's types.ts.
//
//   node em-web/js-tests/dts-diff.mjs <path to flasher/src/wasm/types.ts> [em-web/pkg/em_web.d.ts]
//
// Both files are cut into top-level declarations (comments and `declare` removed, whitespace
// ignored) and compared by name. The wasm-bindgen plumbing (init, InitOutput, `free`,
// `[Symbol.dispose]`) is not part of the API. Exit code 1 if anything differs.
import { readFileSync } from "node:fs";

function strip(text) {
  return text.replace(/\/\*[\s\S]*?\*\//g, "").replace(/^\s*\/\/.*$/gm, "");
}

function statements(text) {
  const out = [];
  let depth = 0;
  let start = 0;
  const s = strip(text);
  for (let i = 0; i < s.length; i++) {
    const c = s[i];
    if ("{([".includes(c)) depth++;
    else if ("})]".includes(c)) {
      depth--;
      // `interface X { ... }` and `class X { ... }` end at their closing brace.
      if (depth === 0 && c === "}" && /^\s*(export\s+)?(declare\s+)?(interface|class)\b/.test(s.slice(start, i))) {
        out.push(s.slice(start, i + 1));
        start = i + 1;
      }
    } else if (c === ";" && depth === 0) {
      out.push(s.slice(start, i + 1));
      start = i + 1;
    }
  }
  return out.map((t) => t.trim()).filter(Boolean);
}

// wasm-bindgen types an optional parameter `x?: T | null` (null is accepted as "absent"); the
// site writes `x?: T`. That is a wider input, so it is not an API difference.
function widenOptional(t) {
  return t.replace(/\?:([A-Za-z0-9_]+)\|null/g, "?:$1");
}

// A class body is compared as a set of members (wasm-bindgen sorts them).
function sortMembers(t) {
  const m = /^(.*?class[A-Za-z0-9_]+\{)(.*)(\})$/.exec(t);
  if (!m) return t;
  return m[1] + m[2].split(";").filter(Boolean).sort().join(";") + m[3];
}

function canon(stmt) {
  return sortMembers(widenOptional(stmt
    .replace(/\bdeclare\s+/g, "")
    .replace(/\s+/g, "")
    .replace(/free\(\):void;/g, "")
    .replace(/\[Symbol\.dispose\]\(\):void;/g, "")
    .replace(/;}/g, "}")
    .replace(/,([}\])])/g, "$1")
    .replace(/=\|/g, "=")
    .replace(/\(\|/g, "(")
    .replace(/;$/, "")));
}

function table(path, skip) {
  const m = new Map();
  for (const st of statements(readFileSync(path, "utf8"))) {
    const name = /^(?:export\s+)?(?:declare\s+)?(?:default\s+)?(?:function|interface|type|class|const)\s+([A-Za-z0-9_$]+)/.exec(st)?.[1];
    if (!name || skip(name)) continue;
    if (m.has(name)) m.set(name, m.get(name) + "\n" + st);
    else m.set(name, st);
  }
  return m;
}

const [site, gen = new URL("../pkg/em_web.d.ts", import.meta.url).pathname] = process.argv.slice(2);
if (!site) {
  console.error("usage: dts-diff.mjs <types.ts> [em_web.d.ts]");
  process.exit(2);
}
const plumbing = new Set(["InitInput", "InitOutput", "SyncInitInput", "initSync", "__wbg_init"]);
const a = table(site, () => false);
const b = table(gen, (n) => plumbing.has(n));
let bad = 0;
for (const [name, st] of a) {
  if (!b.has(name)) {
    console.log(`only in the site's types: ${name}`);
    bad++;
  } else if (canon(st) !== canon(b.get(name))) {
    console.log(`DIFFERENT ${name}\n  site: ${st.replace(/\s+/g, " ")}\n  wasm: ${b.get(name).replace(/\s+/g, " ")}`);
    bad++;
  }
}
for (const name of b.keys()) {
  if (!a.has(name)) {
    console.log(`only in the generated types: ${name}`);
    bad++;
  }
}
console.log(bad === 0 ? `no API differences (${a.size} declarations)` : `${bad} difference(s)`);
process.exit(bad === 0 ? 0 : 1);
