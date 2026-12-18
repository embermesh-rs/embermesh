// Lists what a strict Content-Security-Policy has to allow for the built site (dist/):
// the sha256 of every distinct inline <script> body, the inline <style> elements, and the
// style="" attributes. Run after `npm run build`: `node scripts/csp-report.mjs`.
import { createHash } from "node:crypto";
import { readdir, readFile } from "node:fs/promises";
import { join } from "node:path";

const dist = new URL("../dist/", import.meta.url).pathname;

async function* htmlFiles(dir) {
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) yield* htmlFiles(path);
    else if (entry.name.endsWith(".html")) yield path;
  }
}

const scripts = new Map();
const styles = new Map();
let styleAttrs = 0;
for await (const file of htmlFiles(dist)) {
  const html = await readFile(file, "utf8");
  for (const [, attrs, body] of html.matchAll(/<script([^>]*)>([\s\S]*?)<\/script>/g)) {
    if (/\ssrc=/.test(attrs) || body === "") continue;
    const hash = `'sha256-${createHash("sha256").update(body).digest("base64")}'`;
    scripts.set(hash, body.slice(0, 70).replace(/\s+/g, " "));
  }
  for (const [, , body] of html.matchAll(/<style([^>]*)>([\s\S]*?)<\/style>/g)) {
    const hash = `'sha256-${createHash("sha256").update(body).digest("base64")}'`;
    styles.set(hash, body.slice(0, 70).replace(/\s+/g, " "));
  }
  styleAttrs += (html.match(/\sstyle="/g) ?? []).length;
}
console.log(`inline <script> bodies (script-src hashes): ${scripts.size}`);
for (const [hash, preview] of scripts) console.log(`  ${hash}  ${preview}`);
console.log(`inline <style> elements (style-src hashes): ${styles.size}`);
for (const [hash, preview] of styles) console.log(`  ${hash}  ${preview}`);
console.log(`style="" attributes (need style-src-attr 'unsafe-inline'): ${styleAttrs}`);
