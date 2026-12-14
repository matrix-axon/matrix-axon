# syntax=docker/dockerfile:1

# Web client image for the full-stack deployment (ADR 0052). Two stages:
# build the Preact/Vite SPA (clients/web) with Node + pnpm, then serve the
# static bundle with Caddy — which also reverse-proxies the API (/v1 + /healthz,
# including the /v1/ws WebSocket) to axon-server on the compose bridge. Serving
# the SPA and the API from one origin means the browser needs no CORS and the
# client's default same-origin base URL "just works". See deploy/web/Caddyfile.
#
# Build context is the repo root (matching the axon-server image), so the paths
# below are repo-relative: clients/web/… and deploy/web/Caddyfile.
#
# AXON_WEB_BASE_PATH at run time serves it under a path (/axon); see
# deploy/web/entrypoint.sh and deploy/README.md.

# ---- build -----------------------------------------------------------------
# Node 24 (LTS) matches the web client's CI floor (README: Node >= 22.13).
FROM node:24-slim AS build
RUN corepack enable
WORKDIR /web

# Manifests first so the dependency layer is cached and only re-resolves when
# they change. pnpm is pinned via package.json's packageManager field, which
# corepack honors. (pnpm-workspace.yaml carries only an allowBuilds note — no
# workspace globs — so a manifest-only copy resolves cleanly.)
COPY clients/web/package.json clients/web/pnpm-lock.yaml clients/web/pnpm-workspace.yaml ./
# Keep pnpm's store at its default location, in this stage's layers. The build's
# `pnpm licenses list` reads it, and a BuildKit cache mount is absent from later
# RUN steps and isn't restored with CI's layer cache. This stage is discarded,
# so the runtime image doesn't grow.
RUN pnpm install --frozen-lockfile

# Sources, then the production build. The .git dir is excluded from the build
# context, so vite's git-based version stamp can't run; pass the commit in as
# GIT_HASH (mirrors the server image) to show a real build id in Settings.
COPY clients/web/ ./
# The build bundles the privacy policy from docs/ (the `axon-privacy-policy`
# plugin in vite.config.ts reads ../../docs/PRIVACY_POLICY.md, which from
# /web resolves to /docs) and fails without it.
COPY docs/PRIVACY_POLICY.md /docs/PRIVACY_POLICY.md
ARG GIT_HASH=unknown
ENV VITE_AXON_WEB_VERSION=${GIT_HASH}
RUN pnpm build

# ---- runtime ---------------------------------------------------------------
FROM caddy:2 AS runtime
# Links a GHCR package to this repo (inherits access/visibility) when pushed to
# ghcr.io/matrix-axon/axon-web. See ADR 0052.
LABEL org.opencontainers.image.source=https://github.com/matrix-axon/matrix-axon
COPY deploy/web/Caddyfile /etc/caddy/Caddyfile
# The bundle stays as built; the entrypoint serves a copy, relocated to
# AXON_WEB_BASE_PATH (ADR 0144 § 7), from /srv.
COPY --from=build /web/dist /usr/share/axon-web
COPY --chmod=0755 clients/web/scripts/relocate-web.sh /usr/local/bin/relocate-web.sh
COPY --chmod=0755 deploy/web/entrypoint.sh /usr/local/bin/axon-web-entrypoint.sh
EXPOSE 8080
# The base image's CMD (`caddy run` on /etc/caddy/Caddyfile) is unchanged.
ENTRYPOINT ["/usr/local/bin/axon-web-entrypoint.sh"]
CMD ["caddy", "run", "--config", "/etc/caddy/Caddyfile", "--adapter", "caddyfile"]
