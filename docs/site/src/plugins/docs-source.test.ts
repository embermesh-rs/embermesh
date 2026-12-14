import { join } from "node:path";
import type { Root } from "mdast";
import { toString } from "mdast-util-to-string";
import remarkParse from "remark-parse";
import { unified } from "unified";
import { afterEach, describe, expect, it, vi } from "vitest";

type Plugin = typeof import("./docs-source");

async function load(repoUrl?: string): Promise<Plugin> {
  vi.resetModules();
  if (repoUrl === undefined) vi.unstubAllEnvs();
  else vi.stubEnv("DOCS_REPO_URL", repoUrl);
  return import("./docs-source");
}

afterEach(() => {
  vi.unstubAllEnvs();
});

describe("firstHeading", () => {
  it("keeps underscores in code and in words", async () => {
    const { firstHeading } = await load();
    expect(firstHeading("# `set_prv_key`\n")).toBe("set_prv_key");
    expect(firstHeading("# foo_bar_baz command\n")).toBe("foo_bar_baz command");
  });

  it("drops emphasis and link markup", async () => {
    const { firstHeading } = await load();
    expect(firstHeading("# A *very* __bold__ `code` title\n")).toBe("A very bold code title");
    expect(firstHeading("# Read [the guide](guide.md#x) now\n")).toBe("Read the guide now");
    expect(firstHeading("# Closed ATX #\n")).toBe("Closed ATX");
  });

  it("reads a setext heading", async () => {
    const { firstHeading } = await load();
    expect(firstHeading("Setext_title\n============\n\ntext\n")).toBe("Setext_title");
  });

  it("skips code fences, deeper headings and front matter", async () => {
    const { firstHeading } = await load();
    expect(firstHeading("```\n# not a title\n```\n\n## sub\n\n# Real\n")).toBe("Real");
    expect(firstHeading("---\ndescription: x\n---\n\n# After front matter\n")).toBe(
      "After front matter",
    );
  });

  it("returns undefined without a level-1 heading", async () => {
    const { firstHeading } = await load();
    expect(firstHeading("")).toBeUndefined();
    expect(firstHeading("Just text.\n\n## Only h2\n")).toBeUndefined();
  });
});

describe("routeFor", () => {
  const root = "/r/docs";
  it("slugifies each segment like the content collection", async () => {
    const { routeFor } = await load();
    expect(routeFor("/r/docs/flashing.md", root)).toBe("/flashing/");
    expect(routeFor("/r/docs/Over The Air.md", root)).toBe("/over-the-air/");
    expect(routeFor("/r/docs/Guides/My_Page.md", root)).toBe("/guides/my_page/");
    expect(routeFor("/r/docs/a.b/C++ Notes.md", root)).toBe("/ab/c-notes/");
  });

  it("maps index.md to its folder", async () => {
    const { routeFor } = await load();
    expect(routeFor("/r/docs/guides/index.md", root)).toBe("/guides/");
    expect(routeFor("/r/docs/index.md", root)).toBe("/");
  });
});

async function run(plugin: Plugin, markdown: string, file: string): Promise<Root> {
  const tree = unified().use(remarkParse).parse(markdown);
  plugin.remarkRewriteLinks()(tree, { path: file });
  return tree;
}

describe("remarkRewriteLinks", () => {
  it("rewrites inline links and reference definitions to routes", async () => {
    const mod = await load();
    const file = join(mod.docsRoot, "guides", "a.md");
    const tree = await run(mod, "[x](../Over_Air.md#top) and [y][r]\n\n[r]: ./b.md?q=1\n", file);
    const [para, def] = tree.children;
    expect(para?.type === "paragraph" && para.children[0]).toMatchObject({
      url: "/over_air/#top",
    });
    expect(def).toMatchObject({ type: "definition", url: "/guides/b/?q=1" });
  });

  it("points other relative paths at the repository", async () => {
    const mod = await load("https://example.test/blob/dev/");
    const file = join(mod.docsRoot, "a.md");
    const tree = await run(mod, "[r](../README.md)\n\n[d]: ../fw-nrf/\n", file);
    expect(JSON.stringify(tree)).toContain("https://example.test/blob/dev/README.md");
    expect(JSON.stringify(tree)).toContain("https://example.test/blob/dev/fw-nrf/");
  });

  it("leaves absolute URLs and anchors alone", async () => {
    const mod = await load();
    const tree = await run(
      mod,
      "[a](https://x.test/a.md) [b](#h) [c](mailto:a@b.c)\n",
      join(mod.docsRoot, "a.md"),
    );
    expect(JSON.stringify(tree)).toContain("https://x.test/a.md");
    expect(JSON.stringify(tree)).toContain('"#h"');
  });

  it("renders repository links, inline and by reference, as text when REPO_URL is empty", async () => {
    const mod = await load("");
    const tree = await run(
      mod,
      "See [the readme](../README.md), [ref][r] and [page](b.md).\n\n[r]: ../fw-nrf/\n",
      join(mod.docsRoot, "a.md"),
    );
    expect(tree.children).toHaveLength(1);
    expect(toString(tree)).toBe("See the readme, ref and page.");
    const json = JSON.stringify(tree);
    expect(json).not.toContain("README.md");
    expect(json).toContain('"/b/"');
  });

  it("fails on a link that leaves the repository", async () => {
    const mod = await load();
    await expect(
      run(mod, "[x](../../../etc/passwd)\n", join(mod.docsRoot, "a.md")),
    ).rejects.toThrow(/leaves the repository/);
  });

  it("fails on a relative image, inline or by reference, and allows absolute ones", async () => {
    const mod = await load();
    const file = join(mod.docsRoot, "a.md");
    await expect(run(mod, "![alt](img/x.png)\n", file)).rejects.toThrow(/relative image/);
    await expect(run(mod, "![alt][i]\n\n[i]: img/x.png\n", file)).rejects.toThrow(/relative image/);
    await expect(
      run(mod, "![a](https://x.test/i.png) ![b](/i.png)\n", file),
    ).resolves.toBeDefined();
  });
});
