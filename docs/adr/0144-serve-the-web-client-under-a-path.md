# ADR 0144 — Serve the web client and the API under a configurable path

**Status:** Accepted. Implementation is tracked in [issue 1333](https://github.com/matrix-axon/matrix-axon/issues/1333).

## Context

Axon assumes it owns the root of its origin.
An operator who wants `https://example.com/axon/` instead of `https://axon.example.com/` cannot get a working web client today, whether the server serves the bundle itself (ADR 0116) or a separate front door does (ADR 0052).

The assumption lives in a small number of places, and the API is not one of them.

**The API already copes with a prefix.**

- The web client's `apiUrl` joins `/v1/...` onto a base by concatenation, because `normalizeServerUrl` promises to keep a path (`clients/web/src/server-url.ts`).
- The TUI builds every request as `format!("{}/v1/...", base_url)`.
- `oauth.external_base_url` accepts a path, and `crates/axon-server/src/oauth.rs` already tests `https://axon.example/prefix/`.

**The web bundle does not.**

- `vite.config.ts` sets no `base`, so `index.html` loads `/assets/...`, `/favicon.svg` and `/manifest.webmanifest` from the root.
- `manifest.webmanifest` has `id`, `start_url`, `scope`, the icons and the `matrix:` protocol handler at `/`.
- The client fetches `/version.json` (`stores/update-check.ts`) and `/emoji-picker-data-en.json` (`emoji.ts`) from the root.
- The browser's default API base is `/` (`platform.defaultApiBaseUrl`).
- preact-iso has no base path.
  `LocationProvider` hands `location.pathname` to the router unchanged, so `<Route path="/settings">` matches only `/settings`.
  The client also calls `location.route('/privacy')`, renders `<a href="/settings">`, and tests `window.location.pathname === '/oauth/callback'`.
- The OAuth `redirect_uri` is `new URL('/oauth/callback', window.location.origin)`, which drops any path.

**The server's own HTML does not.**

- The bootstrap page posts to `action="/bootstrap/{code}/token"` and links to `/bootstrap/{code}/oauth/{provider}`.
- When the server serves the web client and `web_client_url` is unset, the bootstrap handoff goes to `/`.
  ADR 0116 § First sign-in already tells an operator behind a prefix to set `web_client_url` by hand.

**Browser storage is per origin, not per path.**
`localStorage` (`axon.token`, `axon.oauth.session`, `axon.settings`, and some 15 more), `sessionStorage` and the `axon-cache` IndexedDB database (ADR 0085) are all keyed by origin.
At the root that is one instance per origin by construction.
Under a path it is not: `example.com/adam/` and `example.com/jamie/` would read and overwrite each other's token and cache.

**Two facts constrain the fix.**

- The embedded bundle is built once, in release CI, and shipped in a `.deb`, an `.rpm` and a Homebrew bottle (ADR 0116 step 2).
  The operator cannot rebuild it.
  The path must therefore be chosen when the server starts, not when the bundle is built.
- Reverse proxies differ on whether they strip a path prefix before forwarding.
  Caddy's `handle_path` and Traefik's `StripPrefix` strip it, Caddy's `handle` does not, and nginx strips it or not depending on whether `proxy_pass` ends in a URI.
  `tailscale serve --set-path` behaviour is not something most operators have checked.
  A design that works with only one style will be misconfigured often, and the symptom (a blank page, or `401`s on the wrong paths) points nowhere near the cause.

## Decision

### 1. One setting: `[server] base_path`

`[server] base_path` (`AXON_SERVER__BASE_PATH`) is the path at which clients reach this server.
It defaults to `/`, which is today's behaviour exactly.

It names the whole server, not only the web client.
The bundle and the API must share an origin (ADR 0116 § Context), and the client finds the API at its own base, so a web client at `/axon/` means an API at `/axon/v1/`.
A separate `web_base_path` would describe a layout that cannot work.

The value is validated and normalised at startup.
The same rules apply wherever Axon accepts a base: the server, the relocation script and the development server (section 7).

- It must begin with `/`, and it may have several segments (`/apps/axon`).
- A trailing slash is accepted and removed; `/` stays `/`.
- It must not contain `.` or `..` segments, `?`, `#`, `%`, or empty segments.
- Its first segment must not be a name the server answers at the root.
  Because both forms are accepted (section 2), a request whose first segment equals the base is always treated as prefixed, so a base of `/v1` or `/version.json` would swallow the real resources.

That last set is derived, not written out by hand, because a hand-written list goes stale the first time someone adds a route.
It is the union of:

- the root segments of every path in the OpenAPI document, which is already the source of truth for routes (`AGENTS.md`);
- the root routes the document does not describe (`/healthz`, `/bootstrap`), held in one constant that is also what registers them;
- the top-level names in the embedded bundle's table (`assets`, `version.json`, `manifest.webmanifest`, the icons, the emoji data).

The OpenAPI half is the easy one: every documented path begins with `/v1`, so a test there could only ever check `v1`.
The real risk is a new undocumented root route, such as a `/metrics` added beside `/healthz`, that an operator's base could then shadow.
The router therefore registers its undocumented root routes by iterating that constant, not by separate `.route` calls, so a route registered that way cannot be missing from the reserved set.
A test compares the constant with the router in both directions:

- every listed path reaches a handler rather than the browser fallback;
- the router assembly has no other root-level route.

The server PR (step 2) chooses how the second check is made.
Client route roots (`rooms`, `settings`, `oauth`) are not reserved.
The client only ever produces prefixed URLs, its OAuth `redirect_uri` included (section 3).
A base equal to a client route root could only misroute an unprefixed visit typed by hand, which then shows the client's own "not found" page.

**One canonical form.**
The normalised value has no trailing slash, except at the root: `/`, `/axon`, `/apps/axon`.
Every other spelling is derived from it by one rule, identically on the server and in the client:

| Use                                  | Base `/`     | Base `/axon`       |
| ------------------------------------ | ------------ | ------------------ |
| `base_path`, and the stripped prefix | `/`          | `/axon`            |
| `<base href>` and `web_client_url`   | `/`          | `/axon/`           |
| storage key suffix (section 5)       | none         | `@/axon`           |
| IndexedDB database (section 5)       | `axon-cache` | `axon-cache@/axon` |

The client recovers the canonical form from `new URL(document.baseURI).pathname` by removing the trailing slash.
A single fixture, `tests/fixtures/base-path.json`, lists inputs (`/`, `/axon`, `/axon/`, `/apps/axon/`, and invalid ones such as `axon`, `/a//b`, `/a/../b` and `/%61`) with the canonical form and each derived spelling, or the rejection.
Every implementation is tested against it (section 8).

### 2. The server accepts requests with and without the prefix

A request whose path is `base_path` or starts with `base_path/` has the prefix removed before routing.
Any other request is routed as it is.

This is what lets the server work behind either kind of proxy without being told which:

| Proxy                                    | Public request                | Server receives  | After stripping |
| ---------------------------------------- | ----------------------------- | ---------------- | --------------- |
| passes the path through (Caddy `handle`) | `/axon/v1/rooms`              | `/axon/v1/rooms` | `/v1/rooms`     |
| strips the prefix (Caddy `handle_path`)  | `/axon/v1/rooms`              | `/v1/rooms`      | `/v1/rooms`     |
| none, on the server itself               | `http://127.0.0.1:8080/axon/` | `/axon/`         | `/`             |

It also keeps every root path that a script already depends on.
`/healthz` still answers at the root, so the compose healthcheck and any monitor keep working when an operator adds a prefix.
The TUI configured with `http://127.0.0.1:8080` before the change still works.

**The server never redirects between the two forms.**
Under a stripping proxy, a redirect from `/` to `/axon/` arrives back as `/`, and the browser loops.
Every answer is served in place.
The client tidies its own address bar (section 4) with `history.replaceState`, which is not a navigation.

**The stripping happens before routing, outside the router.**
axum runs `Router::layer` middleware after the route is matched, so a URI rewritten there would not change which handler runs.
The rewrite is a `map_request` layer wrapped around the finished `Router`, in `axon-server` where it is served, the pattern the axum documentation gives for rewriting a request URI.

That placement has a security consequence, and it is the reason the alternative, `Router::nest(base_path, ...)`, is rejected.
The request log redacts stream tickets by testing `path.starts_with("/v1/media-stream")` (ADR 0139 § 5, `redacted_request_path`).
Under `nest`, the trace layer would see `/axon/v1/media-stream/<ticket>`, the test would fail, and every ticket would reach the log.
With the prefix gone before the trace layer runs, every handler, every route template and the redaction see the paths they see today.
A test pins this: a ticketed request under a `base_path` must log the route template.

The startup log states the base path once, and says that unprefixed requests are accepted too.
The access log records the path after stripping.

### 3. The web client is relocatable at run time

The bundle is built once and works under any base, so that the embedded copy, a Docker copy and a hand-deployed copy are the same bytes.

- `vite.config.ts` builds with a relative base (`base: './'`).
  Vite then writes `./assets/...` into `index.html`, resolves preloaded chunks against `import.meta.url`, and leaves CSS `url()`s relative to the stylesheet.
- `index.html` gains `<base href="/">` as the first element of `<head>`, before anything that loads a URL.
  Relative URLs resolve against it rather than against the page's own address, which is what makes `./assets/app.js` correct at `/axon/rooms/!x:y/` as well as at `/axon/`.
  The tag at `/` changes nothing for a root deployment.
- Relocating the bundle means replacing that one tag with `<base href="/axon/">`.
  It is the only per-deployment byte in the bundle.
  A build-time check (a Vite plugin hook) fails the build unless the emitted `index.html` has exactly one `<base href="/">`, so the marker cannot silently disappear.
- `public/manifest.webmanifest` uses relative URLs throughout (`"start_url": "./"`, `"scope": "./"`, `"src": "icon-152.png"`, `"url": "./?matrixLink=%s"`) and has no `id`.
  Manifest URLs resolve against the manifest's own URL.
  An absent `id` defaults to `start_url`.
  A present one resolves against the *origin* of `start_url`, so a relative `id` would be the origin root under every base.
  At the root these resolve to exactly the values they have today, so an installed PWA keeps its identity and is not offered as a second app.
  Under `/axon/` they resolve to `/axon/`, so each path is its own installable app with its own scope.
- The client reads its base from `document.baseURI` in one module, `app-base.ts`, which exports the base path and `appUrl(path)` / `appPath(pathname)` to add and remove it.
  `version.json`, the emoji data, the OAuth `redirect_uri` and every in-app link go through it.
- The browser's default API base becomes the app base instead of `/`.
  A user-configured server URL and `VITE_AXON_SERVER_URL` keep precedence (ADR 0102 § 3).
- The packaged shells serve the bundle at their own root and keep `<base href="/">`.
  Their CSP already allows it (`base-uri 'self'`), and they are never relocated.

`<base>` has one well-known side effect: a fragment-only link, `<a href="#x">`, resolves against the base and navigates away from the page.
The client has none today; the ESLint rule below forbids adding one.
Inline SVG `url(#id)` references are same-document by the CSS Values specification regardless of `<base>`, and the client has none either; the prefixed e2e lane covers icons regardless.

### 4. Routing goes through the base

preact-iso is kept.
Its router reads the location from `LocationProvider.ctx`, so a small `BaseLocationProvider` sits inside the stock `LocationProvider` and re-provides that context:

- `path` and `url` with the base removed, so every `<Route path="/settings">` stays as it is;
- `route(path, replace)`, which takes an app path and adds the base: `route('/privacy')` goes to `/axon/privacy` from any page, nested routes included.
  An app path begins with `/` and never contains the base.
  Anything else is refused: it throws in development, and in production it is logged and ignored, rather than guessed at;
- `scope` set to the `<base href>` form (`/axon/`), so preact-iso does not intercept a click on a same-origin link outside this instance.

**In-app links are absolute, built with `appUrl`** (`href={appUrl('/settings')}`, which is `/axon/settings`).
They are not written relative to `<base>`, because of how preact-iso 2.12 handles a click (`src/router.js`, `handleNav`).
It tests `scope` against the raw `href` attribute, but pushes the resolved `link.href`.
A relative `href="settings"` would fail the scope test, since `'settings'` does not begin with `/axon/`.
The click would then fall through to a full document load, which works but reloads the app on every click.
An absolute href passes the scope test, and its resolved form is the same string.
A click therefore reaches preact-iso's reducer as `/axon/settings` and never passes through the adapter's `route`; the adapter's `path` removes the base as for any other location.

If the page loads at an address outside the base, the client adds the base in front of the current path and keeps the query and fragment, with `history.replaceState`.
This happens when someone browses the server directly with `base_path = "/axon"`.
For example, `/rooms/!x:y?via=example.org` becomes `/axon/rooms/!x:y?via=example.org`, and `/?matrixLink=…` keeps its payload.

**App paths and URLs are kept apart.**
An _app path_ is base-less (`/rooms/dm?user=…`), and only `route()`, `navigate()` and `appUrl()` accept one.
A _URL_ carries the base (`/axon/rooms/dm?user=…`), and only an `href`, `history` and the address bar use one.
Navigation from outside a component (a click handler, the OAuth return) goes through `navigate(appPath, { replace })` in `app-base.ts`.
`navigate` replaces today's `history.pushState` followed by a synthetic `popstate`.
Reading the current location goes through `appPathOf(url)`, which returns the app path, or `null` for a URL outside this instance.
The helpers that build in-app destinations today return root-absolute strings and are named as hrefs (`localRoomHref`, `localThreadEventHref`, `localDmHref`).
They are renamed to `local…Path` and return app paths.
A link wraps one in `appUrl(...)`, and a navigation passes it to `route()` or `navigate()`.
The rename makes every caller show up in the diff, which is the point.

A new ESLint rule (`no-restricted-syntax` and `no-restricted-properties`) rejects the following outside `app-base.ts`:

- reads of `.pathname` on any object: `location`, a `URL` or an anchor element.
  `HTMLAnchorElement.pathname` and `new URL(…).pathname` are resolved paths that include the base, so a comparison with `'/rooms/dm'` silently stops matching under a prefix.
  The one other exception is `server-url.ts`, which owns the API base and gives `perf.ts` the API path with that base removed;
- calls to `history.pushState` and `history.replaceState`, through `window.history` or bare;
- an `href` given as a string literal or template that is not an absolute URL with a scheme (`https:`, `mailto:`, `matrix:`).
  In-app links use `appUrl(...)`; a relative, root-absolute or `#` literal is exactly the bug class above;
- a root-absolute string passed to `fetch`, other than `/v1/...` API paths, which the API client already joins onto its base;
- direct use of `localStorage`, `sessionStorage` and `indexedDB` (section 5).

A lint rule cannot see that a non-literal `href` was built with `appUrl`, so the rule is the floor, not the proof.
The prefixed Playwright project in section 8 is the proof.

The audit that this rule enforces is part of the client change, not a follow-up, because a single missed absolute link is a broken page only under a prefix, and the root deployments that all tests run today would never see it.
Rule-shaped sites in today's client are in scope for that audit, including at least these:

- `components/FormattedBody.tsx`: the mention-pill click handler compares `anchor.pathname` with `'/rooms/dm'`.
  Under a prefix it never matches, so the click falls through to preact-iso and opens `/rooms/dm` before `createDm` can select an existing room.
  Its three `pushState` calls, here and in the matrix-link join, become `navigate(...)`;
- `auth/oauth.tsx`: the OAuth return calls `replaceState(pending.returnTo ?? '/')`.
  `returnTo` is stored as an app path, which its existing `^/(?![/\\])` check already requires, and is restored with `navigate(returnTo, { replace: true })`;
- `pages/accounts/MatrixOAuthQrAcquisition.tsx`: `pushState(null, '', '/')` becomes `navigate('/')`;
- `pages/RoomPage.tsx`: clearing the `event` query param passes `window.location.pathname` to `route()`, which would add the base twice;
- `services.ts`: `isRoomRoute(window.location.pathname)` becomes `isRoomRoute(appPathOf(location.href))`;
- `perf.ts`: route collapsing and the open-timeline check read a request's `pathname` and expect it to begin with `/v1/`.
  Under a prefix that test fails and the `route` field is dropped from telemetry;
- `matrix-to.ts` and their callers: the three `local…Href` helpers above.

### 5. Browser storage is namespaced by base

Several instances under one origin are the case this record makes possible, and the case the storage layout breaks.
Each instance's state is therefore kept apart:

- At base `/`, every key and database name stays exactly as it is.
  No existing deployment migrates anything, and nobody is signed out.
- Under any other base, `localStorage` and `sessionStorage` keys get the suffix `@` followed by the canonical base from section 1 (`axon.token@/axon`), and the IndexedDB database becomes `axon-cache@/axon`.
  The suffix never has a trailing slash, whether the base came from configuration (`/axon/` or `/axon`) or from `document.baseURI` (always `/axon/`).

The namespacing is one `Storage` adapter and one database-name function in `app-base.ts`, used at the few places the service graph obtains its stores.
Every module already takes its `Storage` as a parameter, so no call site changes; the ESLint rule keeps it that way.

The bootstrap handoff (ADR 0052, ADR 0116 § First sign-in) writes the token into `localStorage` from a server-rendered page, and its key is hard-coded on both sides today (`WEB_CLIENT_TOKEN_STORAGE_KEY`).
The server computes the same suffix from the canonical `base_path`.
Both sides are tested against the fixture from section 1, which covers `/axon`, `/axon/` and a nested base, so the two implementations cannot drift.
Without it, a server writing `axon.token@/axon` and a client reading `axon.token@/axon/` would complete the handoff and leave the browser signed out, and only prefixed deployments would show it.

**This is collision avoidance, not isolation.**
Two instances on one origin are one security principal to the browser: script from either can read the other's storage, and they share notification permission.
The documentation says plainly that separate hostnames are the way to give different people separate instances, and that a path is for putting one Axon beside other things on a host the operator already has.

### 6. The server's own pages and URLs honour the base

- The bootstrap page's form `action` and SSO links are built from `base_path`.
- The bootstrap URL that the server logs, and that the packages print at install, includes the base: `http://127.0.0.1:8080/axon/bootstrap/<code>`.
  Because the server accepts both forms, it works both on the server and through the proxy.
- When the server serves the web client, an unset `web_client_url` defaults to the `<base href>` form of `base_path` (`/axon/`), instead of `/`.
  This removes the manual step that ADR 0116 § First sign-in asks of an operator behind a prefix.
  An explicit `web_client_url` still wins.
- The embedded `index.html` is rewritten once at startup: `<base href="/">` becomes the `<base href>` form (`<base href="/axon/">`), and its ETag is recomputed from the new bytes.
  Nothing else in the bundle changes, so the hashed assets keep their immutable caching and their ETags.
  If `base_path` is not `/`, the server serves the web client, and the embedded `index.html` has no marker, startup fails with an error naming the cause and `web_client = false` as the way out.
  It cannot happen with a bundle built from the same commit; it guards a hand-built `AXON_WEB_DIST`.
- `oauth.external_base_url` is not derived from `base_path`, because it also carries the public scheme and host, which the server cannot know.
  At startup the server warns when `base_path` is not `/` and the path of `external_base_url` does not end with it, since that is almost always a forgotten prefix and the symptom is an SSO callback that 404s at the provider.
- The "no web interface" page and its `/healthz` and `/v1/` hints use the base.

### 7. A front door other than the server

The separately served bundle (the Docker `web` container, or any static host) is the same bundle and is relocated the same way.

- `clients/web/scripts/relocate-web.sh <dist> <base>` relocates a built bundle for any static host.
  It normalises `<base>` by the rules of section 1, with or without a trailing slash, and rejects what they reject.
  The reserved-name check covers only the names it can see, the top-level entries of `dist`; the server performs the full check for itself.
  It replaces the marker with the `<base href>` form, then checks that the result holds exactly one `<base href>` with exactly that value.
  It refuses a `dist` whose `index.html` has no marker or more than one.
  At `/` it changes nothing but still checks the marker.
  `AXON_BASE_PATH=/axon` and `AXON_BASE_PATH=/axon/` therefore produce the same `<base href="/axon/">`, and neither can produce `<base href="/axon">`.
  That tag resolves `./assets/app.js` to `/assets/app.js`, which gives a blank page.
- The `deploy/web` image takes `AXON_WEB_BASE_PATH` at container start.
  Its entrypoint runs `relocate-web.sh` on its copy of the bundle, then writes a Caddy snippet that the Caddyfile imports ahead of its existing handlers.
  For an unset or `/` value the snippet is empty, so a root container behaves exactly as today.
  For `/axon` it is segment-aware, like section 2:

  ```caddyfile
  @axon_base_bare path /axon
  rewrite @axon_base_bare /
  @axon_base_sub path /axon/*
  uri @axon_base_sub strip_prefix /axon
  ```

  `/axon` and `/axon/x` become `/` and `/x`.
  `/axonx/y` matches neither matcher and is left alone, as the server leaves it.
  Caddy's plain `uri strip_prefix` would turn it into `x/y`.
  The container therefore accepts both forms by the same boundary rule as the server, and it needs no rebuild to move.

- The compose stack passes one variable, `AXON_BASE_PATH`, to both containers (`AXON_WEB_BASE_PATH` and `AXON_SERVER__BASE_PATH`), and both normalise it identically, so the two cannot disagree.

Normalisation is implemented three times: in Rust for the server, in the shell script, and in `app-base.ts`, whose normaliser is a pure function so that `vite.config.ts` can import it for the development server.
The marker substitution is implemented twice, in Rust and in the shell script.
They are not shared across those process boundaries, which would cost more than it saves.
The fixture from section 1 keeps them honest instead: every implementation is tested against every case in it (section 8).

Development gets the same choice: `AXON_WEB_BASE_PATH=/axon pnpm dev` sets Vite's development `base` to the `<base href>` form and moves the `/v1` proxy under it.

### 8. Tests

- **The fixture** (`tests/fixtures/base-path.json`, section 1) drives every implementation of normalisation and every derived spelling.
  cargo tests read it for `base_path`, the `<base href>` rewrite and the handoff key.
  Vitest reads it for `app-base.ts`, for the storage adapter, and for `relocate-web.sh`, which it runs once per case against a scratch `dist`.
- **Server.**
  A test that every OpenAPI path's root segment is reserved, and the two-way comparison of the root-route constant with the router (section 1).
  Router tests for each row of the table in section 2, for `/axon` without a trailing slash, for `/axonx` (not a prefix match), for `/healthz` at both paths, for the rewritten `index.html` and its ETag, and for ticket redaction under a prefix.
  Bootstrap page tests for prefixed form actions, links and the handoff key.
- **Web.**
  Vitest for the location adapter.
  It covers `route('/privacy')` from a nested route such as `/axon/rooms/!x:y/`, `route('privacy')` being refused, and the out-of-base `replaceState` keeping path, query and fragment.
  It also covers `navigate` and `appPathOf` under a prefix, `appPathOf` returning `null` outside the base, and the `local…Path` helpers returning base-less paths.
  A Playwright project serves the built bundle under `/axon/` from the e2e mock, relocated by `relocate-web.sh` given `/axon` with no trailing slash.
  It runs the existing navigation, deep-link reload, OAuth callback, update-check and emoji picker specs.
  It adds a click on an in-app link from `/axon/rooms/!x:y/` that must reach `/axon/settings` without a document load.
  It adds a mention-pill click for a user with an existing DM, which must call `createDm` and land on that room under `/axon/` without `/axon/rooms/dm` ever being shown.
  It adds an OAuth return to a stored `returnTo`, which must land at `/axon/<returnTo>`.
  Because the server accepts unprefixed paths (section 2), each case asserts the final URL keeps the base, and that no document load happened.
  A load or a URL without the base would otherwise pass quietly.
  An e2e test asserts that the manifest's resolved `id` at the root is unchanged.
- **Embedded.**
  `scripts/embed-web-smoke.sh` gains a run with `AXON_SERVER__BASE_PATH=/axon/`, trailing slash included, in the existing `embed-web.yml` job.
  It fetches the index (and checks its `<base href="/axon/">`), an asset, and `/axon/healthz` from the binary.
- **The `deploy/web` container.**
  The deploy PR's verification guide requests `/`, `/axon`, `/axon/`, `/axon/assets/<file>` and `/axonx/` against the container with `AXON_WEB_BASE_PATH` unset, `/axon` and `/axon/`, and records the results.
- **Proxies.**
  A CI job is not worth a container per proxy.
  Each shipped site file's prefixed variant is checked by hand once, with both stripping and pass-through forms, and the PR's verification guide records the result.
- **TUI.**
  Its URL joining already keeps a prefix; a unit test pins the REST and WebSocket URLs for a base with a path.

## Sequence

One silo per pull request (`AGENTS.md`), server first.

1. **This record**, docs only.
2. **Server** (`crates/`).
   `base_path`, the stripping layer, the `index.html` rewrite and its startup error, the bootstrap URLs, the `web_client_url` default, the `external_base_url` warning, and their tests.
   Until step 3 lands, a `base_path` other than `/` works for the API and the TUI, and fails at startup with the error from section 6 if the web client is on, because the bundle has no marker yet.
   The PR adds the setting to `docs/technical-reference.md`, because reference documentation tracks code (`AGENTS.md`), and that entry states the interim limitation.
   It does not touch `axon.toml.example` or the operator guides, which an operator would follow into that startup error; those wait for step 4.
3. **Web client** (`clients/web`).
   The relative build and the marker check, `app-base.ts`, the location adapter and the link audit, the ESLint rule, the manifest, storage namespacing, `relocate-web.sh`, the dev-server variable, the prefixed Playwright project, and `clients/web/README.md`.
4. **Deployment and packaging docs.**
   `deploy/web` entrypoint and Caddyfile, the compose variable, the prefixed embed smoke run, the proxy site files, `axon.toml.example`, and the operator-facing documentation below.
   They land here, when the whole path works end to end, and the technical-reference entry drops its interim limitation.
5. **TUI**, test only, at any point after step 2.

The table below gives the step for each documentation file, so the two lists cannot disagree.

## Documentation and example configuration

| File                                                                                          | Step            | Change                                                                                                                                                                                                                       |
| --------------------------------------------------------------------------------------------- | --------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `docs/technical-reference.md`                                                                 | 2, revised in 4 | `server.base_path` / `AXON_SERVER__BASE_PATH` in the configuration and environment tables; step 2 states that the web client cannot yet be served under a base, and step 4 removes that sentence                             |
| `AGENTS.md`                                                                                   | 2               | One sentence on `base_path` in the "Embedded web client (ADR 0116)" bullet, naming the fixture                                                                                                                               |
| `docs/adr/0116-web-client-in-the-server-binary.md`                                            | 2               | A note under § First sign-in that ADR 0144 makes the base the default `web_client_url`                                                                                                                                       |
| `clients/web/README.md`                                                                       | 3               | The `<base>` contract, `relocate-web.sh`, `AXON_WEB_BASE_PATH` for `pnpm dev`, and the app-path/URL split (`appUrl`, `navigate`, `appPathOf`)                                                                                |
| `clients/web/AGENTS.md`                                                                       | 3               | The same rule, stated for agents, naming the ESLint guard                                                                                                                                                                    |
| `axon.toml.example`                                                                           | 4               | `base_path` under `[server]`, commented, with the `/axon` example; the `web_client_url` comment updated for the new default; an `[[oauth.clients]]` example for `axon-web` showing `https://example.com/axon/oauth/callback` |
| `docs/server-admin.md`                                                                        | 4               | A new section, "Serving Axon under a path": the setting, both proxy styles, `external_base_url` and OAuth `redirect_uris`, storage per path, and "use a hostname to separate people"                                         |
| `packaging/proxy/axon-server.{caddy,nginx.conf,apache.conf}`                                  | 4               | A commented prefixed variant beside the root one, including the WebSocket upgrade under the prefix and the stream-ticket log redaction rewritten to match `/axon/v1/media-stream/` as well                                   |
| `packaging/README.md`, `packaging/README.Debian`, `packaging/axon-server.1`, Homebrew caveats | 4               | One paragraph each pointing at the server-admin section; the man page lists the setting                                                                                                                                      |
| `deploy/README.md`, `docker-compose.yml`, `deploy/docker-compose.yml`                         | 4               | `AXON_BASE_PATH`, commented, and how it reaches both containers                                                                                                                                                              |
| `deploy/web/Caddyfile`, `deploy/web/Dockerfile`                                               | 4               | The entrypoint and the segment-aware snippet from section 7                                                                                                                                                                  |
| `docs/install.md`                                                                             | 4               | A sentence in the remote-access part linking to the new section                                                                                                                                                              |

The stream-ticket redaction in the proxy site files deserves its own mention.
Those files exist partly to keep tickets out of proxy logs (ADR 0139 § 5).
A prefixed variant that redacted only `/v1/media-stream/` would quietly start logging every ticket under `/axon/`, so the prefixed variants carry their own pattern and the verification guide checks a proxy log line by hand.

## Consequences

- One bundle runs at any path, and nothing about a root deployment changes: not the bytes served at `/`, not a storage key, not a PWA's identity.
- An operator sets one value to move Axon under a path, and need not know whether the proxy strips the prefix.
- Every server path is reachable under two names when `base_path` is set.
  Nothing relies on the path for authorisation, so this widens nothing; the bootstrap's loopback check reads the peer address, not the path.
- The web client gains a rule that every URL goes through one module.
  It is the price of relocation and the ESLint rule is what keeps paying it.
- Two instances on one origin no longer collide, but they share a security boundary, and the docs say so.
- Changing `base_path` on a running deployment signs the browser out and starts a cold cache, since the storage keys move with it.
  That is documented beside the setting.

## Alternatives considered

**A build-time base (`vite build --base=/axon/`).**
It is the Vite default and the simplest client change.
It cannot serve the embedded bundle, which is built before any operator exists, and it would make the bundle differ by deployment, which ADR 0116 rejected for the embed itself.

**Pass-through only: the server serves the prefixed paths and nothing else.**
Simpler to explain, and one name per resource.
It breaks behind every stripping proxy with symptoms nowhere near the cause, and it moves `/healthz` out from under existing probes.

**Strip-only: the proxy must remove the prefix, and the server learns it only to write URLs.**
The mirror image: it breaks behind every pass-through proxy, and the server browsed directly would serve a page whose `<base>` points at a path it does not answer.

**`X-Forwarded-Prefix` instead of configuration.**
It needs no setting where the proxy sends it, which Traefik does and Caddy, nginx and Apache do only when configured to.
The server would trust a header from any peer to decide what `<base>` a page carries, and a shared cache that ignores the header could hand one visitor's page to another.
It also leaves the bootstrap URL logged at startup, when there is no request, without a base.
It could be added later as an override that is honoured only from configured trusted proxies.

**Injecting the base as a global (`window.__AXON_BASE__`) instead of `<base>`.**
The `index.html` that loads the bundle would still need its own URLs rewritten, which a `<base>` does with one tag, and every relative URL in CSS and the manifest would still need a base to resolve against.

**Replacing preact-iso with a router that has a base option.**
A larger change for the same result; the adapter is a few dozen lines against a context preact-iso exports.

**Leaving storage shared and documenting "one instance per origin".**
Rejected because it is exactly the deployment a path invites, and the failure is one person's client signing in as another's instance's token.
