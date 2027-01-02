# ADR 0148 — Split web Settings into four pages

**Status:** Proposed. Amends the Settings and Accounts surfaces of [ADR 0062](0062-web-two-pane-layout.md) (which layout each route uses); supersedes nothing.
Amended by [ADR 0156](0156-image-pack-management.md) section 7, which adds a fifth page, Emoji & stickers, between Notifications and Advanced.
It is offered only when the server can manage image packs.

## Context

The web client has two settings surfaces.

`/settings` (`clients/web/src/pages/SettingsPage.tsx`, about 1,560 lines) is one long page of panels:
Theme, Sharing, Messages (gestures and reaction emoji, state events, hide deleted messages, timestamp format), Link previews, Rooms (preview room, keep the room list on this device, mark all as read), Notifications, Install app or App icon, Matrix links, a link to Accounts, Server, Linked sign-ins, Debug, Session (sign out), a note on where settings are stored, and a footer with the version, build time, install ID, update check, licenses and privacy policy.
Several panels only appear on some platforms: Server only in packaged builds, Matrix links and Install app only in a browser, Sharing only when the server offers incoming shares.

`/accounts` (`AccountsPage.tsx`) is a separate page, reached through a "Manage accounts" button halfway down Settings.
It holds the default-account picker, an account card for each account (verification, recovery, backup, insecure devices, logout, deletion), QR sign-in approval, the add-account flow and, at the bottom, Axon status (`ServerStatus.tsx`).

This arrangement has four problems:

- **Finding a setting means scrolling.** The page has grown one panel at a time and has no grouping beyond panel headings. Users have to scroll past developer options and server switching to find the theme, and past the theme to find notifications.
- **Related controls are split across pages.** Accounts, linked sign-ins, changing server and signing out all concern who you are signed in as and where. Three of them are on Settings and one is on Accounts. Axon status describes the server, not an account, but sits on the Accounts page.
- **The two pages use different layouts.** `/settings` is a `room-entry` route: on a wide screen it opens in the right pane with the room list still beside it. `/accounts` is a `utility` route: full width, no sidebar (`clients/web/src/layout.ts`). Going from Settings to Accounts makes the room list disappear.
- **Change server is unreachable without an account.** With no active account, the shell sends every path other than `/accounts` to `/accounts` (`app.tsx`, the effect that calls `location.route('/accounts', true)`). Change server lives on `/settings`, so a packaged build signed in to Axon but with no Matrix account cannot reach it. The sign-in screen's `ServerFooter` covers only the signed-out case.

Two coming changes make this worse.
ADR 0145 adds notification defaults for each account (`/v1/accounts/{account_id}/notification-settings`), which will not fit in a single panel.
The app icon badge is already a notification setting in all but name: WebKit draws it only once notification permission is granted (ADR 0080), and the Notifications panel already explains that interaction.

## Decision

### 1. Four pages, each at its own path

| Path                      | Page          | Purpose                                             |
| ------------------------- | ------------- | --------------------------------------------------- |
| `/settings/general`       | General       | How Axon looks and behaves on this device           |
| `/settings/accounts`      | Accounts      | Who you are signed in as, and to which Axon server  |
| `/settings/notifications` | Notifications | What alerts you and how                             |
| `/settings/advanced`      | Advanced      | Server status, encryption warnings, and diagnostics |

Each page has its own path so it can be bookmarked and linked to, and so the browser's back button works between pages.

The first page is **General**, not "Appearance".
Gestures, Matrix link handling, installing the app and the room-list cache are behaviour rather than appearance.
General is also the conventional name for the page Settings opens on, so it can take future settings that fit nowhere else.

### 2. Where each current setting goes

**General**

- Theme.
- Messages: gestures and reaction emoji, state events, hide deleted messages, timestamp format.
- Link previews.
- Rooms: preview room, keep the room list on this device, mark all as read.
- Matrix links (browser only).
- Install app (browser only). The install button and instructions stay here; the badge checkbox inside this panel moves to Notifications.
- Sharing: the Pending shares link (only when the server offers incoming shares).

**Accounts**

- Everything on today's `/accounts` page except Axon status: default account, account cards, QR sign-in approval, add account.
- Linked sign-ins, including Sign in with Apple.
- Server: the current server and Change server (packaged builds only, as today).
- Sign out, from today's Session panel.

Three controls on this page end a session, and each says which one:

| Control                        | Label                       | Text beside it                                                                                                                                                                              |
| ------------------------------ | --------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Session panel                  | **Sign out of Axon**        | Ends Axon's session in this browser or app and clears what it cached here. Your Matrix accounts stay signed in on the Axon server and keep syncing.                                         |
| Server panel (packaged builds) | **Change Axon server**      | Signs you out of Axon here, then lets you choose another server. Your Matrix accounts stay on this server; another server has its own. You sign in again even if you come back to this one. |
| Each account card              | **Log out of this account** | Axon stops syncing this Matrix account and ends its Matrix session. The messages Axon stored are kept until you sign in again or delete the account. Other accounts are not affected.       |

The account card's hint changes because today it begins "Log out of Axon", which would read as the same action as Sign out of Axon.
Sign out of Axon and Change Axon server sit together at the bottom of the page under a "This device" heading, apart from the account cards.
The wording above is the intent: the implementation may tighten it, but each control must keep naming the session it ends.

**Notifications**

- Message notifications and the push detail level, as today.
- App icon badge (`AppIconBadgeFields`), in every build. Today a browser shows it inside the Install app panel and a packaged build shows it as its own App icon panel. Where the badge cannot appear until the app is installed, the existing note under the checkbox says so and links to General's Install app panel.

**Advanced**

- Axon status, moved from the Accounts page.
- About: web client version, build time, install ID and the update check, moved from the footer.
- **Encryption warnings** controls whether a sender mismatch uses warning text or an icon (ADR 0147).
- Today's Debug options, in two sections of their own. The Debug panel hides them behind a "Debug" disclosure button. The button goes, because choosing the Advanced page is already the opt-in, but each section keeps its own heading and today's explanatory text:
  - **Performance diagnostics:** performance instrumentation, the live readout, keeping performance summaries on this device, and Copy, Share and Clear. The summaries stay with instrumentation rather than in a section of their own, because keeping them requires instrumentation to be on. Their text keeps saying what is stored (timings and failed requests, no room or account identifiers), that it stays on this device unless you copy or share it, and that sign-out clears it.
  - **Developer options:** developer mode. It changes what ordinary use looks like, so this section comes last on the page, where someone checking the version or Axon status does not pass it.

  _Amended during step 2:_ the iOS keyboard drift correction checkbox that this section first listed is gone, with the correction it controlled. An A/B on a real iPhone showed the correction was itself the jitter it was added to fix (see `clients/web/AGENTS.md`), and it had been off by default since. Step 2 also removed the "Debug" disclosure button, leaving one Debug panel with its own heading; step 3 splits that panel into the two sections above.

**On every page**

- Licenses and Privacy policy links, in a small footer. They are not moved under Advanced, because a privacy policy should not be hard to find.
- The note on where settings are stored, reworded for each page. General says that gestures sync through Axon and the rest stays on this device. The other pages say only what is true of their own settings.

### 3. Navigation

Settings is a `room-entry` route: on a wide screen it opens in the right pane with the room list still beside it.
At the two-pane breakpoint (`48rem`) that pane is about 28rem wide.
That is too narrow for a vertical menu as well as the settings themselves, so the layout depends on the screen width:

- **Two-pane layout:** a row of four links across the top of the settings pane (`<nav aria-label="Settings">`), with `aria-current="page"` on the page that is showing. The row scrolls horizontally if the pane is too narrow for all four labels. `/settings` shows General, and the URL stays `/settings`, so widening a window on the menu does not rewrite history.
- **Single-pane layout (phones):** `/settings` is a menu of the four pages.
  Each entry has an icon, the page name and a one-line summary of what it holds.
  General uses “Theme, messages, rooms”, Accounts uses “Matrix accounts, sign-in, server”, Notifications uses “Message alerts, account defaults, app icon badge” (account defaults added with [ADR 0145](0145-notification-settings-for-rooms-and-threads.md)'s web step), and Advanced uses “Encryption warnings, server status, debugging”.
  Each page has a back arrow to the menu, and the browser's back button does the same.

Keyboard behaviour stays the same. <kbd>Mod</kbd>+<kbd>,</kbd> opens `/settings`, and <kbd>Escape</kbd> closes Settings from any of its pages and returns to `/`.
Escape does not step back to the menu on a phone first: one key that always closes Settings is easier to predict.

### 4. One layout for all of Settings

`layoutMode` treats `/settings` and every path under it as `room-entry`.
The Accounts page therefore keeps the room list beside it on a wide screen, like the rest of Settings, instead of today's full-width `utility` layout.

The exception is first run.
While there is no active account, the shell keeps sending the user to the Accounts page, now `/settings/accounts`.
The page keeps today's full-width `utility` layout there and hides the settings menu, because an empty room list beside it helps nobody and the other pages would send the user straight back.
`layoutMode` takes whether an active account exists as a second argument to make this choice.

The first-run rule and the `/accounts` redirect of § 5 must not race.
The first-run rule exempts both `/settings/accounts` and `/accounts`, so it leaves a user with no active account who opens `/accounts?recover=…` alone, and only the `/accounts` redirect acts: it replaces the history entry with `/settings/accounts` and the same query string.
Whichever runs first, the user lands once on `/settings/accounts`, with the query intact and no loop.
When the first-run rule redirects from any other path it drops that path's query string, as it does today: the query belonged to a page the user could not open.
Tests cover `/accounts?recover=<id>` both with and without an active account.

Because Server is now on the Accounts page, a packaged build with no Matrix account can reach Change server for the first time.

### 5. Old paths keep working

- `/accounts` redirects to `/settings/accounts` and keeps its query string, so `?recover=<account_id>` links still open the recovery form.
- In-app links move to the new paths: the "Recover keys" link on undecryptable messages (`EventBody.tsx`), `AccountTrustActions.tsx`, the first-run redirect, Sign in with Apple's `returnTo` (to `/settings/accounts`), and the "Back to settings" links on the Licenses and Privacy pages (to `/settings`).
- A sign-in round trip started before an upgrade returns to `/settings`, which still shows a settings page.
- The `/accounts` redirect stays indefinitely. It costs one route, and the path is in bookmarks, installed-app start URLs and the docs.

### 6. Code layout

`SettingsPage.tsx` is split into one module per page under `clients/web/src/pages/settings/`, plus a module for the menu and tab row.
Panels used on more than one page, such as the storage note and the footer, become shared components there.
`AccountsPage.tsx` and its `accounts/` helpers move to the same directory.
Settings keys in `stores/settings.ts` do not change: this ADR moves controls, not stored state.

### 7. Delivery

Three web PRs, so each diff has one kind of change:

1. **Split without visible change.** Move each panel into the module for the page it will live on, and have `/settings` and `/accounts` render those modules in today's order. Existing tests should pass unchanged, apart from import paths.
2. **Routes and navigation.** The four routes, the menu and tab row, the `/accounts` redirect and its interaction with the first-run rule, and the layout change of § 4. Each page renders the modules step 1 made for it, so panels change pages here but not content. Update the e2e specs (about a dozen navigate to `/settings` or `/accounts`), and update the `/accounts` mentions in `docs/client-parity.md`, `docs/integration-testing.md`, `docs/server-admin.md` and `docs/demo-coverage.md` ("Settings → Sharing" becomes "Settings → General → Sharing").
3. **Panel changes.** The badge's move from Install app to Notifications, the two Advanced sections that replace step 2's single Debug panel, About and the footer, the session wording of § 2, and the storage note on each page.

## Consequences

- Each page is short enough to read without scrolling far, and the Notifications page has room for ADR 0145's per-account defaults. Those will need an account picker or one section per account. That design belongs to ADR 0145's web step, not here.
- Reaching Accounts still takes two clicks or taps: Settings, then the Accounts tab or menu entry, where today it is Settings, then Manage accounts. It no longer needs a scroll to find the button.
- Signing out, changing server, linked sign-ins and Matrix accounts are on one page. § 2 gives each control that ends a session wording that names the session.
- Developer options are visible to anyone who opens Advanced, with no extra disclosure. They were always reachable; the page name, their own heading and their place at the bottom of the page now do the warning the button used to do.
- The menu has a place for status badges (for example, an account that needs verification) if that is wanted later. This ADR adds none.
- Tests and docs that use `/accounts` keep passing through the redirect until they are updated. Delivery step 2 updates them anyway, so the redirect is only for links outside the repository.

## Alternatives rejected

- **One page with jump links.** A sticky row of anchors at the top of today's page is the cheapest change, but it leaves Accounts on a separate page and Axon status in the wrong place, and the page keeps growing.
- **A vertical menu beside the settings.** This is the usual desktop layout, but Settings shares the screen with the room list. At the two-pane breakpoint three columns leave the settings about 18rem wide.
- **The phone menu on every screen size.** It would mean an extra click every time on a wide screen, where there is room to show the page straight away.
- **Keeping the name "Appearance".** It would mean either a page that holds behaviour settings under a misleading name, or a fifth page for those settings.
