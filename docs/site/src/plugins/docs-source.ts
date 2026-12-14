import { readFileSync } from "node:fs";
import { basename, dirname, join, posix, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";
import type { Link, Root } from "mdast";
import { visit, SKIP } from "unist-util-visit";
import type { Loader } from "astro/loaders";
import { glob } from "astro/loaders";
import { DOCS_DIR_FROM_PROJECT, EDIT_URL, REPO_URL } from "../config";

/** docs/ on disk (the Markdown sources) and the repository root above it. */
const siteRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");
export const docsRoot = resolve(siteRoot, DOCS_DIR_FROM_PROJECT);
const repoRoot = resolve(docsRoot, "..");

/** The folder of the site itself is not content. README.md files are GitHub landing pages. */
const IGNORE = ["site/**", "**/README.md", "**/_*"];

/** Plain text of a heading: inline code and emphasis lose their markup. */
function plainHeading(raw: string): string {
  return raw
    .replace(/`([^`]*)`/g, "$1")
    .replace(/\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/[*_]{1,2}([^*_]+)[*_]{1,2}/g, "$1")
    .trim();
}

/** First `# Heading` outside code fences, or undefined. */
export function firstHeading(markdown: string): string | undefined {
  let fenced = false;
  for (const line of markdown.split("\n")) {
    if (/^\s{0,3}(```|~~~)/.test(line)) fenced = !fenced;
    if (fenced) continue;
    const m = /^# +(.+?)\s*#*\s*$/.exec(line);
    if (m?.[1]) return plainHeading(m[1]);
  }
  return undefined;
}

/**
 * Content loader for the docs collection. It is the stock glob loader pointed at docs/, with two
 * additions so the files stay plain Markdown that reads well on GitHub:
 * - a missing front-matter `title` is taken from the first `# Heading`;
 * - the "Edit page" link points at the file in the repository (Starlight's own default would
 *   build a wrong path, because the files are outside src/content).
 */
export function docsSourceLoader(): Loader {
  const inner = glob({
    base: DOCS_DIR_FROM_PROJECT,
    pattern: ["**/*.md", ...IGNORE.map((p) => `!${p}`)],
  });
  return {
    name: "embermesh-docs-loader",
    load: (context) =>
      inner.load({
        ...context,
        parseData: (entry) => {
          const extra: Record<string, unknown> = {};
          const file = entry.filePath;
          if (file) {
            if (!("title" in entry.data)) {
              const title = firstHeading(readFileSync(file, "utf8"));
              if (title === undefined) {
                throw new Error(`${file}: no front-matter title and no "# Heading" to use as one`);
              }
              extra["title"] = title;
            }
            if (!("editUrl" in entry.data)) {
              const rel = relative(repoRoot, file).split(sep).join("/");
              extra["editUrl"] = EDIT_URL === "" ? false : EDIT_URL + rel;
            }
          }
          return context.parseData({ ...entry, data: { ...entry.data, ...extra } });
        },
      }),
  };
}

/** Drops the first `# Heading`: Starlight prints the page title as the h1 itself. */
export function remarkDropFirstH1() {
  return (tree: Root): void => {
    const index = tree.children.findIndex((n) => n.type === "heading" && n.depth === 1);
    if (index !== -1) tree.children.splice(index, 1);
  };
}

/** Route of a Markdown file inside docs/, e.g. docs/guides/a.md -> /guides/a/ (no base path). */
function routeFor(file: string): string {
  const rel = relative(docsRoot, file).split(sep).join("/").replace(/\.md$/, "");
  return `/${rel}/`;
}

/**
 * starlight-links-validator names a page after its path under src/content/docs, which does not
 * hold for sources in docs/. It honours a `slug` in the frontmatter that the Markdown processor
 * hands to rehype, so set that to the page's real slug (the file is not changed; this is only
 * the in-memory copy). Without this every internal link is reported as invalid.
 */
export function remarkExposeSlug() {
  return (
    _tree: Root,
    file: { path?: string; data: { astro?: { frontmatter?: Record<string, unknown> } } },
  ): void => {
    const frontmatter = file.data.astro?.frontmatter;
    if (!file.path || !frontmatter || relative(docsRoot, file.path).startsWith("..")) return;
    frontmatter["slug"] = routeFor(file.path).slice(1, -1);
  };
}

function isExternal(url: string): boolean {
  return /^[a-z][a-z0-9+.-]*:/i.test(url) || url.startsWith("//");
}

interface Options {
  base?: string;
}

/**
 * Rewrites relative links in the Markdown sources so one set of files works on GitHub and on the
 * site:
 * - `other.md#anchor` -> the route of that page (`/other/#anchor`);
 * - any other relative path (../README.md, ../fw-nrf/): REPO_URL + the path from the repo root,
 *   or plain text when REPO_URL is empty.
 * Absolute URLs, `#anchors` and mailto: links are left alone. A link that leaves the repository
 * fails the build.
 */
export function remarkRewriteLinks(options: Options = {}) {
  const base = (options.base ?? "/").replace(/\/$/, "");
  return (tree: Root, file: { path?: string }): void => {
    if (!file.path) return;
    const from = dirname(file.path);
    visit(tree, "link", (node: Link, index, parent) => {
      const url = node.url;
      if (url === "" || url.startsWith("#") || isExternal(url)) return;
      const match = /^([^#?]*)([?#].*)?$/.exec(url);
      const pathPart = decodeURI(match?.[1] ?? url);
      const suffix = match?.[2] ?? "";
      const target = resolve(from, pathPart);
      if (relative(repoRoot, target).startsWith("..")) {
        throw new Error(`${file.path}: link "${url}" leaves the repository`);
      }
      const insideDocs = !relative(docsRoot, target).startsWith("..");
      const insideSite = !relative(join(docsRoot, "site"), target).startsWith("..");
      if (insideDocs && !insideSite && target.endsWith(".md") && basename(target) !== "README.md") {
        node.url = base + routeFor(target) + suffix;
        return;
      }
      if (REPO_URL === "") {
        // Private repository: keep the words, drop the link.
        if (parent && index !== undefined) {
          parent.children.splice(index, 1, ...node.children);
          return [SKIP, index];
        }
        return;
      }
      const rel = posix.normalize(relative(repoRoot, target).split(sep).join("/"));
      node.url = REPO_URL + rel + (url.endsWith("/") && !rel.endsWith("/") ? "/" : "") + suffix;
    });
  };
}
