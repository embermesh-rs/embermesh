# EmberMesh documentation site

The site at docs.embermesh.dev, built with [Astro Starlight](https://starlight.astro.build/). The
pages are the Markdown files in [`docs/`](..), one level up. They are plain Markdown that reads
well on GitHub; this folder only turns them into a site. Docs change in the same pull request as
the code they describe.

## Run it

Needs Node.js 22.23.4 or newer.

```sh
cd docs/site
npm ci
npm run dev       # live preview at http://localhost:4321
npm run build     # static site into docs/site/dist (also builds the search index)
npm run check     # type check, build (fails on a broken internal link or anchor), then `npm run csp`
npm test          # unit tests (Vitest) for the title, route and link code
npm run csp       # build the CSP snippet from dist/ into a temp file; fails on an unlisted inline script
npm run lint      # Prettier check (npm run format fixes it)
npm run preview   # serve dist/
```

If you change `DOCS_REPO_URL` for a local run, delete `.astro/` first (`rm -rf .astro`): the
content store caches the "Edit page" links and would keep the old ones.

Do not run the dev server and the build at the same time. `dist/`, `.astro/` and `node_modules/`
are ignored by git.

## Add a page

1. Create `docs/<name>.md`, or put it in a folder: `docs/guides/<name>.md`,
   `docs/develop/<name>.md`. No front matter is needed.
2. Name the file in lower case with hyphens (`over-the-air.md`). The page address is the path with
   every segment slugified like the content collection does it (github-slugger): lower case,
   spaces become `-`, most punctuation is dropped, `_` stays. So `Over The Air.md` is `/over-the-air/`
   and `My_Page.md` is `/my_page/`. `index.md` is the page of its folder (`guides/index.md` is
   `/guides/`). Links written as `file.md` are mapped by the same rule.
3. Start the file with one `# Title`. The site uses it as the page title and drops it from the
   body (Starlight prints the title itself); GitHub shows it as usual. Optional front matter
   (`title:`, `description:`) wins over the heading.
4. Link to other pages with ordinary relative links that work on GitHub:
   `[flashing](flashing.md#xiao-nrf54l15-swd)`, `[x](../develop/x.md)`. On the site they become
   routes. Anchors are checked at build time.
5. Put the page in the sidebar:
   - files in `docs/guides/` appear under **Get started**, files in `docs/develop/` under
     **Develop** and files in `docs/releases/` under **Releases** by themselves (sorted by title),
     so no config change is needed (the groups are added once the folder exists);
   - any other file needs an entry in `sidebar` in `astro.config.ts`, for example
     `{ slug: "guides/setup", label: "Set up a node" }` (the slug is the path without `.md`);
   - a new group means a new `{ label, items }` block there.
6. Run `npm run check`. A page that is not in the sidebar is still built and searchable.

Images: relative image paths (`![x](img/a.png)`) are not supported and fail the build, because the
same path would not resolve on GitHub and on the site. Put the file in `docs/site/public/` and
use the absolute path (`![x](/a.png)`), or an `https://` URL.

`README.md` files and anything in `docs/site/` are not pages. Files whose names start with `_`
are ignored too.

## How it works

- `src/content.config.ts` loads `docs/` with the Astro glob loader (`src/plugins/docs-source.ts`).
  The loader fills in `title` from the first `# Heading` and the "Edit page" link.
- Link handling (remark plugins in `src/plugins/docs-source.ts`):
  - a relative link to a `.md` file inside `docs/` becomes the page route (inline links and
    reference-style `[x]: file.md` definitions alike);
  - any other relative link (`../README.md`, `../fw-nrf/...`) becomes `REPO_URL` plus the path
    from the repository root. Set `REPO_URL` in `src/config.ts`, or the `DOCS_REPO_URL`
    environment variable at build time. With `DOCS_REPO_URL=` (empty), for a private repository,
    such links are rendered as plain text, and the "Edit page" link and the GitHub icon in the
    header are left out;
  - a link that leaves the repository fails the build.
- `starlight-links-validator` checks every internal link and anchor after the build. The plugin
  assumes pages live in `src/content/docs`, so `remarkExposeSlug` hands it each page's real slug.
- Fonts (self-hosted, SIL OFL) and the colour tokens are the same as embermesh.dev:
  `public/fonts/`, `src/styles/`. The logo is `public/embermesh-icon.svg`.

## Content Security Policy

Starlight needs no `'unsafe-inline'` for scripts or stylesheets, but it does need:

- `script-src 'self'` plus a hash for each of its five inline scripts (theme, sidebar and search
  setup);
- `script-src 'wasm-unsafe-eval'`, because Pagefind search runs as WebAssembly;
- `style-src-attr 'unsafe-inline'`, because code blocks (Expressive Code) and some components set
  `style="--var: ..."` attributes. Stylesheets themselves are all external (`style-src 'self'`).

The inline scripts are pinned in `deploy/csp-inline.allow` (one sha256 per line, with the
Starlight component each comes from). `scripts/csp-snippet.mjs` fails when the build has an inline
script or style that is not listed, and warns about a listed hash that no page uses any more.
`npm run csp` runs it against `dist/` (also the last step of `npm run check`), so CI fails on the
pull request that changes them.

After a Starlight upgrade, if `npm run csp` fails:

1. `npm run build && node scripts/csp-report.mjs` prints the hashes of the current build.
2. Find the source of each new one in `node_modules/@astrojs/starlight/dist/components/*.astro`
   (search for a distinctive string of the script) and read it: it must only touch the page
   (theme, sidebar, search button), not load or send anything.
3. Replace the old line in `deploy/csp-inline.allow` with the new hash and a comment naming the
   component, and remove lines the warning reported as unused.

## Deploy

The site ships as a Caddy image (non-root, read-only) with a Docker Swarm stack, built from the
repository root:

```sh
docker build -f docs/site/deploy/Dockerfile -t embermesh-docs:dev .
# private repository: add --build-arg DOCS_REPO_URL=
```

The image generates its Content-Security-Policy from the built site, checked against the pinned
inline script hashes described above. Details, the stack and the owner steps are in
[`deploy/README.md`](deploy/README.md).
