# Docs container

The documentation site, served by Caddy on plain HTTP :8080: non-root (uid 65532), read-only root
filesystem. TLS (and so the HSTS header being meaningful) comes from the reverse proxy in front.
Same setup as the project website's container.

## Build

The build context is the repository root, because the pages are the Markdown files in `docs/`.
`docs/site/deploy/Dockerfile.dockerignore` keeps everything except `docs/` out of the context.

    docker build -f docs/site/deploy/Dockerfile -t embermesh-docs:dev .

Build argument `DOCS_REPO_URL` (the `DOCS_REPO_URL` variable of the Astro build):

- not passed: the default in `docs/site/src/config.ts` (links to the public GitHub repository);
- `--build-arg DOCS_REPO_URL=` (empty): private-repository mode, with no links to GitHub and no
  "Edit page" link;
- any other value must end with `/`.

`npm ci` runs with `--ignore-scripts`; the build needs no install script. The build stage needs Node
22.23.4 or newer (Astro 7); the pinned `node:22-alpine` digest is 22.23.5.

## Content Security Policy

The policy is generated during the image build: `scripts/csp-snippet.mjs` reads the built `dist/`,
hashes every inline `<script>` and writes `/etc/caddy/csp.caddy`, which the `Caddyfile` imports. The
build fails if `dist/` has an inline event handler, a `javascript:` URL, a script from another
origin, an inline script or style whose hash is not in `deploy/csp-inline.allow`, or an inline
script whose hash is missing from the result. After a Starlight upgrade update that list (steps in
`docs/site/README.md`, "Content Security Policy").

The policy is `script-src 'self' 'wasm-unsafe-eval'` (Pagefind search is WebAssembly) plus the
hashes, `style-src 'self'`, `style-src-attr 'unsafe-inline'` (code blocks set `style="--x"`
attributes), and the website's other directives. Print the hashes of a local build with
`node scripts/csp-report.mjs`.

## Run locally

    docker run --rm --read-only --mount type=tmpfs,target=/tmp --cap-drop ALL \
      --security-opt no-new-privileges -p 127.0.0.1:8080:8080 embermesh-docs:dev
    curl -sI http://127.0.0.1:8080/

## Deploy (owner)

1. CI publishes `ghcr.io/embermesh-rs/docs`; take the digest from the job summary
   (or `docker buildx imagetools inspect ghcr.io/embermesh-rs/docs:<tag>`). Deploy by digest.
2. In `stack.yml` replace `sha256:REPLACE` with that digest and `REPLACE_WITH_PROXY_NETWORK` with
   your proxy's overlay network.
3. Add your ingress labels (commented Traefik example included) for docs.embermesh.dev.
4. `docker stack deploy -c docs/site/deploy/stack.yml docs`

Swarm caveats are the same as for the website: `security_opt` (`no-new-privileges`) is ignored by
`docker stack deploy`, and `/tmp` must be the long-form `tmpfs` volume with a byte `size`.

## Behaviour

- Only GET and HEAD; anything else returns 405. Unknown paths return `404.html` with status 404.
  No directory listing.
- `/_astro/*` (content-hashed) is cached for one year, immutable. `/pagefind/*` and `/fonts/*` keep
  their names between builds, so they get `max-age=86400, must-revalidate`. Everything else, HTML
  included, is `no-cache`.
- Security headers (CSP, Permissions-Policy, HSTS without preload, COOP, CORP, nosniff,
  Referrer-Policy) are also set on the 404 page and on every other error response.
- Base images are pinned by digest in `Dockerfile`; update tag and digest together.
