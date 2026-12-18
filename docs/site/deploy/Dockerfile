# syntax=docker/dockerfile:1
# Build context is the repository root (the Markdown sources in docs/ are part of the build):
#   docker build -f docs/site/deploy/Dockerfile -t embermesh-docs:dev .
# The per-Dockerfile ignore file docs/site/deploy/Dockerfile.dockerignore keeps the context small.

FROM node:22-alpine@sha256:4e5e4d771c83a7427bf92fa7706b43a3bb0e0374ff2583319a4af2e46e05e694 AS build
# Same layout as the repository: the site loads its pages from ../ (docs/).
WORKDIR /app/docs/site
COPY docs/site/package.json docs/site/package-lock.json docs/site/.npmrc ./
# --ignore-scripts: the build needs no install script.
RUN --mount=type=cache,target=/root/.npm npm ci --ignore-scripts
COPY docs /app/docs
# Not set unless passed: the code default applies. Pass an empty value (--build-arg DOCS_REPO_URL=)
# for a private repository (no links to GitHub, no "Edit page" link). Public value, not a secret.
ARG DOCS_REPO_URL
RUN npm run build
# Content-Security-Policy with the hashes of this build's inline scripts. Fails on anything unsafe.
RUN node scripts/csp-snippet.mjs dist /tmp/csp.caddy

FROM caddy:2.11.9-alpine@sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0
COPY docs/site/deploy/Caddyfile /etc/caddy/Caddyfile
COPY --from=build /tmp/csp.caddy /etc/caddy/csp.caddy
COPY --from=build /app/docs/site/dist /srv
# Caddy wants writable XDG dirs; the stack mounts a tmpfs on /tmp.
ENV XDG_CONFIG_HOME=/tmp/caddy-config XDG_DATA_HOME=/tmp/caddy-data
USER 65532:65532
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
  CMD ["wget", "-q", "--spider", "http://127.0.0.1:8080/"]
ENTRYPOINT ["caddy"]
CMD ["run", "--config", "/etc/caddy/Caddyfile", "--adapter", "caddyfile"]
