# winget manifests (ADR 0120)

Templates for the three Windows packages, and `render.sh`, which fills them from a GitHub Release.

| Package                 | Release asset                  | Kind                          |
| ----------------------- | ------------------------------ | ----------------------------- |
| `MatrixAxon.AxonServer` | `axon-server-windows.zip`      | portable, alias `axon-server` |
| `MatrixAxon.AxonTui`    | `axon-tui-windows.zip`         | portable, alias `axon-tui`    |
| `MatrixAxon.Axon`       | `Axon_<version>_x64-setup.exe` | NSIS installer, per user      |

The `winget` job in `.github/workflows/cross-build.yml` runs `publish-winget.sh` for every stable release, which renders these templates and opens one pull request per package on `microsoft/winget-pkgs` (ADR 0120).
A change a winget moderator asks for belongs in the templates, or the next release undoes it.
The steps below are for submitting by hand, as the first version of each package was.

## First submission

Each package is its own pull request to `microsoft/winget-pkgs` (the pull request template requires one manifest per PR).
Submit from the `matrix-axon/winget-pkgs` fork, so the PR comes from the organization and not a person.

You need a Windows machine with a current `winget`, Git Bash (or any bash with `sed` and `awk`), `git`, and `gh` logged in with `public_repo`.
The manifests use schema 1.12.0, so an older `winget` may reject them; update App Installer if `winget validate` says the version is unsupported.
Local manifests must be enabled once, from an elevated shell: `winget settings --enable LocalManifestFiles`.

### 1. Render

```sh
TAG=v0.1.10 packaging/winget/render.sh "$HOME/winget-out" axon-server axon-tui
```

This downloads each release asset, hashes it, and writes `manifests/m/MatrixAxon/<Package>/<version>/` under the output directory.
The SHA-256 is of the bytes the script downloaded, and it should equal the digest GitHub shows for the asset (`gh release view TAG --json assets`).
Name `axon` as well to render the desktop installer.

Each rendered file is also parsed as YAML, with `ruby` or `python3` with PyYAML if either is installed, so a template that is not valid YAML fails here rather than in `winget validate`.
With neither installed (typical for Git Bash on Windows) the script warns and skips the check.

### 2. Validate and test each package

```powershell
$dir = "$HOME\winget-out\manifests\m\MatrixAxon\AxonServer\0.1.10"
winget validate --manifest $dir
winget install --manifest $dir
axon-server --version     # resolved through the portable alias; open a new shell first
```

Repeat for `AxonTui` (`axon-tui --version`).

A package installed from a local manifest is not known to winget by its package identifier, so `winget uninstall MatrixAxon.AxonServer` finds nothing.
Uninstall each one by its ARP identifier (`winget list MatrixAxon` shows them):

```powershell
winget uninstall ARP\User\X64\MatrixAxon.AxonServer__DefaultSource
winget uninstall ARP\User\X64\MatrixAxon.AxonTui__DefaultSource
winget uninstall ARP\User\X64\MatrixAxon.Axon__DefaultSource
```

For the desktop installer (`MatrixAxon.Axon`), the install is per user and silent (`/S`).
Its uninstall entry is keyed `Axon`, which the installer template carries as `ProductCode`, so winget recognizes an installed Axon whatever publisher string the entry shows.
To read the entry:

```powershell
Get-ChildItem HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall |
  Get-ItemProperty | Where-Object DisplayName -like 'Axon*' |
  Select-Object PSChildName, DisplayName, Publisher, DisplayVersion
```

`PSChildName` should be `Axon`.
`Publisher` should be `matrixaxon`, the same as the manifests' `Publisher:`.
Installers from v0.1.11 through v0.3.1 register `matrix-axon` instead (ADR 0120).
A local-manifest install is not matched to the community-source package, so `winget list Axon` shows `ARP\User\X64\Axon` whether or not the manifest carries `ProductCode`; that listing does not test it.
The field can only be checked once a version that carries it is in `winget-pkgs`: install it with `winget install MatrixAxon.Axon`, then `winget list --id MatrixAxon.Axon` should show the package and `winget upgrade` should offer later versions.
Also install over an older build, if one is around, and confirm it lands in the same folder (ADR 0120).

### 3. Open the pull request from the fork

One per package. Set up the clone once:

```sh
git clone --depth 1 --single-branch https://github.com/matrix-axon/winget-pkgs
cd winget-pkgs
git remote add upstream https://github.com/microsoft/winget-pkgs
```

Then, from that clone, for each package (set `PKG` and `VER` again each time):

```sh
git fetch --depth 1 upstream master
PKG=AxonServer; VER=0.1.10
git switch -c "MatrixAxon.$PKG-$VER" upstream/master
mkdir -p manifests/m/MatrixAxon/$PKG
cp -r "$HOME/winget-out/manifests/m/MatrixAxon/$PKG/$VER" manifests/m/MatrixAxon/$PKG/
git add manifests/m/MatrixAxon/$PKG/$VER
git commit -m "New package: MatrixAxon.$PKG version $VER"
git push origin HEAD
```

Then open the PR against `master`, with the repository's template as the body (tick the boxes you actually did):

```sh
gh api repos/microsoft/winget-pkgs/contents/.github/PULL_REQUEST_TEMPLATE.md -q .content | base64 -d > pr-body.md
# edit pr-body.md: describe the package, tick the checklist
gh pr create --repo microsoft/winget-pkgs --base master \
  --head "matrix-axon:MatrixAxon.$PKG-$VER" \
  --title "New package: MatrixAxon.$PKG version $VER" --body-file pr-body.md
```

The title format is `New package: Publisher.Name version X.Y.Z`. The first contribution needs the Microsoft CLA, which a bot comment on the PR walks through.

### 4. After it is open

- An automated pipeline downloads the installer, runs Defender and SmartScreen, and installs it in a sandbox. The PR is labeled with the outcome; `ValidationFailureGuide.md` in `winget-pkgs` explains the labels.
- A moderator reviews new packages by hand, which can take days. Answer comments on the PR; push fixes as new commits.
- Do not replace or re-upload a release asset once its manifest is submitted: the hash would no longer match.
- `wingetcreate submit` is an alternative, but as far as is known it pushes to a fork owned by the token's user rather than the organization's, which is why this document does it with `git` and `gh`.

## Automated submissions

`publish-winget.sh` is what the release workflow runs:

```sh
TAG=v0.3.2 WINGET_TOKEN=... packaging/winget/publish-winget.sh [axon-server axon-tui axon]
TAG=v0.3.2 packaging/winget/publish-winget.sh --dry-run   # no token, no writes
```

It skips a package that `winget-pkgs` already has at that version or newer, or that has an open pull request for that version, so it is safe to re-run.
To re-run a release, dispatch `cross-build.yml` with `winget_tag` set to the tag and the build inputs unchecked.
The script and templates come from the ref the workflow is dispatched from, not from the tag, so dispatch it from the tag to render exactly what that release shipped; the pull request body links the commit actually used.
A failure on one package does not stop the others: the rest are still submitted and the job then fails, and a re-run skips what already has a pull request.
`WINGET_TOKEN` is a classic personal access token with `public_repo` scope, belonging to someone who can push to `matrix-axon/winget-pkgs` and has signed the Microsoft CLA.
The script un-exports it on start, so `render.sh` and the read-only `gh` calls do not inherit it; only the writes to the fork and the pull request call carry it.
