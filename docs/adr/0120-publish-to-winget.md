# ADR 0120 — Publish axon-server, axon-tui and the desktop client to winget

**Status:** Accepted; implemented. The first submissions were made by hand (Decided items 5 and 7), and the `winget` job in `cross-build.yml` submits every later stable release. Tracked in [issue 728](https://github.com/matrix-axon/matrix-axon/issues/728); the installer checks that remain are [issue 753](https://github.com/matrix-axon/matrix-axon/issues/753).
Builds on ADR 0119 (Windows signing) and follows the Homebrew publishing job in `cross-build.yml`.

## Context

ADR 0119 signs the Windows executables and the Tauri installer on `v*` tags.
The release carries three Windows deliverables:

| Application   | Release asset                                                                   | Shape                                 |
| ------------- | ------------------------------------------------------------------------------- | ------------------------------------- |
| axon-server   | `axon-server-windows.zip` (`axon-server.exe`, `THIRDPARTY`, `LICENSE.md`, flat) | zip of one signed console executable  |
| axon-tui      | `axon-tui-windows.zip` (`axon-tui.exe`, `THIRDPARTY`, `LICENSE.md`, flat)       | zip of one signed console executable  |
| desktop shell | `Axon_<version>_x64-setup.exe`                                                  | signed Tauri NSIS installer, per-user |

`axon-windows.zip` bundles the first two and is not packaged.
Everything is x64 only.

`winget` installs from a manifest in `microsoft/winget-pkgs` that points at a stable installer URL and carries its SHA-256.
Microsoft's validation pipeline downloads and scans the installer, which is why the signing in ADR 0119 comes first.
Two facts shape the design:

**A package cannot be created by an update tool.**
`wingetcreate update` and the `winget-releaser` action only bump a package that already exists, so the first version of each package is submitted by hand.

**The assets come from two workflows.**
`cross-build.yml` attaches the zips and `desktop-build.yml` attaches the installer, each in its own job, and a GitHub Release is created by whichever uploads first.
A `release: published` trigger therefore fires before the other workflow's assets exist.

## Decision

### Three packages, one per application

| Identifier              | Source                         | Installer type                                |
| ----------------------- | ------------------------------ | --------------------------------------------- |
| `MatrixAxon.AxonServer` | `axon-server-windows.zip`      | `zip`, nested `portable`, alias `axon-server` |
| `MatrixAxon.AxonTui`    | `axon-tui-windows.zip`         | `zip`, nested `portable`, alias `axon-tui`    |
| `MatrixAxon.Axon`       | `Axon_<version>_x64-setup.exe` | `nullsoft`, `/S`, `Scope: user`               |

The server is a portable package.
It registers no service and creates no configuration directory, which matches how the zip and the Homebrew formula already treat it.
A native installer for the server is a separate decision.

### Manifests are templates in the repository

`packaging/winget/<app>/*.yaml.tmpl` hold the version, installer and `en-US` locale manifests with `@@VERSION@@`, `@@TAG@@`, `@@SHA256@@` and `@@RELEASE_DATE@@` placeholders, in the style of `packaging/homebrew/*.tmpl`.
They are reviewed with the code, used for the first submissions, and rendered by the release job for every later version.

Every release renders them; nothing reads the previous manifest in `winget-pkgs`.
A change a winget moderator asks for therefore has to be made in the templates, or the next release undoes it.
That happened once (the VCRedist dependency and the publisher string), and the 0.3.1 manifests the moderators approved are byte-for-byte what the templates render.

### Automate updates in a tag-driven job, not a release event

A job runs once per stable `v*` tag, after the three assets exist, and runs `packaging/winget/publish-winget.sh`:

- It waits for the two zips and the installer the way `publish-tap.sh` waits for its assets (bounded polling of the release), rather than depending on a workflow the job cannot see.
- `render.sh` downloads each asset, hashes it, and fills the templates, exactly as for the hand submissions.
- It commits the three manifest files to a new branch of the fork through the GitHub API, after syncing the fork's `master` with `microsoft/winget-pkgs`, and opens the pull request through the API. `winget-pkgs` is far too large to clone for three files.
- `alpha-*` and `beta-*` tags are skipped, and so is a package that `winget-pkgs` already has at that version or newer, or that has an open pull request for that version. Re-running a tag is therefore safe.
- It runs in a concurrency group of its own so two tags pushed together do not race, and takes a `workflow_dispatch` tag input to re-run a missed release.

It is a job in `cross-build.yml`, beside `homebrew-tap`, with the same tag and manual-run conditions, on `ubuntu-latest`.
The installer is attached by `desktop-build.yml`, so like the Homebrew job's disk-image wait, the asset wait is what orders it after ADR 0119's signed installer, not `needs:`.
If the installer has not appeared after 20 minutes, the job submits the server and TUI and then fails, so the missing desktop submission is visible; a re-run of the same tag submits it.

`wingetcreate update` was the first plan and was rejected.
As far as is known it forks `winget-pkgs` under the token owner's account, not the organization's; it needs a Windows runner; and it starts from the previous manifest in `winget-pkgs` rather than the reviewed templates, so a template change would not reach the next release.
The pull request body reproduces the `winget-pkgs` template and ticks only what the job did: it does not run `winget validate` or `winget install`.

### Authentication

Pull requests come from a fork of `microsoft/winget-pkgs`, which is `matrix-axon/winget-pkgs`.
The token must be able to push to that fork and open pull requests on `microsoft/winget-pkgs`, and is stored as a repository secret (`WINGET_TOKEN`).
A fine-grained token is limited to resources of one owner and so cannot open pull requests against `microsoft`'s repository, so this is a classic personal access token with `public_repo`, belonging to a member of the `matrix-axon` organization who can push to the fork.
That is a long-lived credential; it is scoped as narrowly as GitHub allows and rotated with the other release secrets.

### What this does not change

Signing, the release tag and the asset names are untouched.
Submitting to winget does not make a build "released": the GitHub Release remains the source of truth and winget follows it.

## Decided

1. **Publisher.** `Publisher:` is a free-form string in the manifest, and it is `matrixaxon`, the same string the installer registers in Apps & features.
   A winget-pkgs reviewer asked that it match the registry exactly; `matrix-axon` and `matrixaxon` normalize to the same value, but an exact match is what they want in new manifests.
   The identifier prefix is `MatrixAxon`.
   The certificate signs as `CN=Adam Kessel`, so the signer and the winget publisher differ; the winget-pkgs validation pipeline accepted that difference in all three first submissions.
2. **Fork owner.** The `matrix-axon` organization.
3. **Server is portable only.** A service installer is a separate decision.
4. **Job location.** `cross-build.yml`.
5. **First submissions.** Made by hand at version 0.1.10 from the `matrix-axon/winget-pkgs` fork, using `packaging/winget/render.sh` and its README: [454178](https://github.com/microsoft/winget-pkgs/pull/454178) (`MatrixAxon.AxonServer`), [454182](https://github.com/microsoft/winget-pkgs/pull/454182) (`MatrixAxon.AxonTui`) and [454185](https://github.com/microsoft/winget-pkgs/pull/454185) (`MatrixAxon.Axon`).
   Each passed `winget validate`, a local `winget install --manifest`, and the winget-pkgs pipeline.
   454185 merged on 2026-12-07; the reviewer asked for a VCRedist dependency on the other two (see item 6).
   The hashes in the three submitted manifests matched the live v0.1.10 release assets when last compared; the hand-uploaded installer must not be replaced, because the merged 454185 manifest pins its hash and a replacement would break `winget install` of 0.1.10.
   The tag build for v0.1.10 attached no installer (the verify step failed, fixed by the CI change that follows it), so the installer in 454185 is a signed build uploaded to that release by hand.
6. **VCRedist dependency and privacy URL.** The server and TUI manifests declare `Microsoft.VCRedist.2015+.x64` under `Dependencies:` because a winget-pkgs reviewer found they need it on a clean machine.
   Every template carries `PrivacyUrl: https://matrixaxon.org/privacy/`.
   The desktop template has no VCRedist dependency: 454185 merged without one and nobody has reported a missing runtime, but a clean-machine install of the desktop app has not been tested for it (issue 1402).
   Add the dependency if that test fails.
7. **0.3.1 submissions.** 454178 and 454182 were closed by mistake and resubmitted at 0.3.1, with the dependency, as [498936](https://github.com/microsoft/winget-pkgs/pull/498936) (`MatrixAxon.AxonServer`) and [498937](https://github.com/microsoft/winget-pkgs/pull/498937) (`MatrixAxon.AxonTui`).
   The desktop app's 0.3.1 is [498911](https://github.com/microsoft/winget-pkgs/pull/498911), a new version of the package 454185 created.
   All three were approved by a moderator and merged on 2026-12-07; their manifests are exactly what `render.sh` produces from these templates for v0.3.1.

## Open

1. **Installer publisher string.** `bundle.publisher` in `tauri.conf.json` is `matrixaxon`, which is also Tauri's default (the second element of the identifier `org.matrixaxon.axon`); it is set explicitly so a change of identifier cannot change it.
   The hand-built 0.1.10 installer registered `matrixaxon`.
   v0.1.11 through v0.3.1 were built with `matrix-axon`, so those installs register `matrix-axon` until they are upgraded; the reviewer says the two normalize to the same value, and `ProductCode` does not depend on the publisher.
   Tauri's NSIS template also keys the stored install directory on the publisher.
   An upgrade from a `matrixaxon` build to a `matrix-axon` one was checked on Windows and kept its folder; the reverse, from v0.3.1 to the next release, still needs the same check (issue 1401).
   If the folder is not kept or two Apps & features entries appear, the fallback is to revert `bundle.publisher` to `matrix-axon`.
2. **First automated submission.** The job's write path (fork sync, commit, branch, pull request) has not run yet; the next stable release is its first real run.
   Its checks and rendering were exercised with `--dry-run` against v0.3.0 and v0.3.1.

## Consequences

- Winget users get `winget install MatrixAxon.Axon`, `MatrixAxon.AxonServer` and `MatrixAxon.AxonTui`, with SmartScreen reputation bootstrapped by the signature.
- Each stable release opens up to three pull requests on `microsoft/winget-pkgs`, merged after Microsoft's validation, so a version appears in winget hours to days after the GitHub Release.
- A failed validation (a flagged installer, a hash mismatch caused by re-uploading an asset) is a manual fix on the `winget-pkgs` side; replacing a release asset after the submission invalidates it, so assets are not replaced once a tag has published.
- The installer template carries `ProductCode: Axon`, the name of the installer's uninstall key, so winget can match an installed Axon to the package whatever its publisher string is.
  The submitted 0.1.10 manifest has no `ProductCode`; it takes effect from the next version.
  `winget validate` accepts the field, but a local-manifest install is not matched to the community package whatever the manifest holds, so its effect can only be confirmed with a merged version installed from the community source.
  If `winget upgrade` still does not recognize an installed Axon, add `AppsAndFeaturesEntries` from the install's registry entry.
