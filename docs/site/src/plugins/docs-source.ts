import { readFileSync } from "node:fs";
import { basename, dirname, join, posix, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { slug as githubSlug } from "github-slugger";
import type { Definition, Image, Link, LinkReference, Root } from "mdast";
import { toString } from "mdast-util-to-string";
import remarkParse from "remark-parse";
import { unified } from "unified";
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

/** Removes a leading YAML front-matter block, which is not Markdown content. */
function stripFrontMatter(markdown: string): string {
  return markdown.replace(/^\uFEFF?---[ \t]*\r?\n[\s\S]*?\r?\n---[ \t]*(?:\r?\n|$)/, "");
}

const parser = unified().use(remarkParse);

/**
 * Plain text of the first top-level `# Heading` (ATX or setext), or undefined. It is the same
 * heading that remarkDropFirstH1 removes from the page body, and it is read from the parsed
 * tree, so inline code, emphasis and links lose their markup and underscores stay.
 */
export function firstHeading(markdown: string): string | undefined {
  const tree = parser.parse(stripFrontMatter(markdown));
  const heading = tree.children.find((n) => n.type === "heading" && n.depth === 1);
  if (heading === undefined) return undefined;
  const text = toString(heading).trim();
  return text === "" ? undefined : text;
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

/**
 * Route of a Markdown file inside docs/, e.g. docs/guides/a.md -> /guides/a/ (no base path).
 * Same rule as the content collection: every path segment is slugified with github-slugger
 * (lower case, spaces become "-", most punctuation is dropped; "_" stays), and `index.md` is
 * the page of its folder. Astro derives the page id the same way (getContentEntryIdAndSlug).
 */
export function routeFor(file: string, root: string = docsRoot): string {
  const rel = relative(root, file).split(sep).join("/").replace(/\.md$/, "");
  const segments = rel.split("/").map((segment) => githubSlug(segment));
  if (segments[segments.length - 1] === "index") segments.pop();
  return segments.length === 0 ? "/" : `/${segments.join("/")}/`;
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

/** What to do with one URL: leave it, replace it, or (private repository) drop the link. */
type Rewrite = { kind: "keep" } | { kind: "url"; url: string } | { kind: "drop" };

function rewriteUrl(url: string, filePath: string, base: string): Rewrite {
  if (url === "" || url.startsWith("#") || isExternal(url)) return { kind: "keep" };
  const match = /^([^#?]*)([?#].*)?$/.exec(url);
  const pathPart = decodeURI(match?.[1] ?? url);
  const suffix = match?.[2] ?? "";
  const target = resolve(dirname(filePath), pathPart);
  if (relative(repoRoot, target).startsWith("..")) {
    throw new Error(`${filePath}: link "${url}" leaves the repository`);
  }
  const insideDocs = !relative(docsRoot, target).startsWith("..");
  const insideSite = !relative(join(docsRoot, "site"), target).startsWith("..");
  if (insideDocs && !insideSite && target.endsWith(".md") && basename(target) !== "README.md") {
    return { kind: "url", url: base + routeFor(target) + suffix };
  }
  if (REPO_URL === "") return { kind: "drop" };
  const rel = posix.normalize(relative(repoRoot, target).split(sep).join("/"));
  return {
    kind: "url",
    url: REPO_URL + rel + (url.endsWith("/") && !rel.endsWith("/") ? "/" : "") + suffix,
  };
}

/**
 * Rewrites relative links in the Markdown sources so one set of files works on GitHub and on the
 * site:
 * - `other.md#anchor` -> the route of that page (`/other/#anchor`);
 * - any other relative path (../README.md, ../fw-nrf/): REPO_URL + the path from the repo root,
 *   or plain text when REPO_URL is empty.
 * This covers inline links and reference-style definitions (`[x]: other.md`).
 * Absolute URLs, `#anchors` and mailto: links are left alone. A link that leaves the repository
 * fails the build, and so does a relative image: images are not supported (see the README).
 */
export function remarkRewriteLinks(options: Options = {}) {
  const base = (options.base ?? "/").replace(/\/$/, "");
  return (tree: Root, file: { path?: string }): void => {
    const filePath = file.path;
    if (!filePath) return;
    const noRelativeImages = (url: string): void => {
      if (url !== "" && !url.startsWith("#") && !url.startsWith("/") && !isExternal(url)) {
        throw new Error(
          `${filePath}: relative image "${url}" is not supported; ` +
            "use an absolute URL or put the file in docs/site/public/ and link /name.png (docs/site/README.md)",
        );
      }
    };

    // Reference-style: rewrite each definition once, and remember the ones to drop.
    const dropped = new Set<string>();
    const imageRefs = new Set<string>();
    visit(tree, "imageReference", (node) => {
      imageRefs.add(node.identifier);
    });
    visit(tree, "definition", (node: Definition, index, parent) => {
      if (imageRefs.has(node.identifier)) {
        noRelativeImages(node.url);
        return;
      }
      const result = rewriteUrl(node.url, filePath, base);
      if (result.kind === "url") node.url = result.url;
      else if (result.kind === "drop" && parent && index !== undefined) {
        dropped.add(node.identifier);
        parent.children.splice(index, 1);
        return [SKIP, index];
      }
      return;
    });

    visit(tree, "image", (node: Image) => {
      noRelativeImages(node.url);
    });

    visit(tree, "linkReference", (node: LinkReference, index, parent) => {
      if (dropped.has(node.identifier) && parent && index !== undefined) {
        parent.children.splice(index, 1, ...node.children);
        return [SKIP, index];
      }
      return;
    });

    visit(tree, "link", (node: Link, index, parent) => {
      const result = rewriteUrl(node.url, filePath, base);
      if (result.kind === "url") node.url = result.url;
      else if (result.kind === "drop" && parent && index !== undefined) {
        // Private repository: keep the words, drop the link.
        parent.children.splice(index, 1, ...node.children);
        return [SKIP, index];
      }
      return;
    });
  };
}
