# Installing Axon

Axon has two halves: a **server** that holds your Matrix state, and **clients** that talk to it.
Install a server first, then a client, then point the client at the server.

Not sure where to start?
The [Docker stack](../deploy/README.md#quick-start-prebuilt-images-no-clone) installs the server and the web client in one command on any operating system.
Everything else on this page is for a more native install.

All downloads are on the [latest release page](https://github.com/matrix-axon/matrix-axon/releases/latest).

## Server

### Docker (any operating system)

Docker Compose brings up Postgres, Axon, and the web client behind one front door.
See the [Docker guide](../deploy/README.md) for the quick start, remote access with Tailscale or Caddy, backups, and upgrades.

### macOS (Homebrew)

```sh
brew install matrix-axon/tap/axon-server
```

### Debian and Ubuntu

Debian 12 or Ubuntu 22.04 and newer.
`axon-server` is published for amd64 and arm64.

```sh
sudo install -d -m 0755 /usr/share/keyrings
curl -fsSL https://apt.matrixaxon.org/axon-archive-keyring.gpg \
  | sudo tee /usr/share/keyrings/axon-archive-keyring.gpg >/dev/null
gpg --show-keys --with-fingerprint /usr/share/keyrings/axon-archive-keyring.gpg
```

The fingerprint it prints is `3A87 5F02 7344 9357 D87B  947B 6941 AF24 F703 5145`.
Continue only when that line matches.
`sudo apt install gpg` provides the command when it is missing.

```sh
sudo tee /etc/apt/sources.list.d/axon.sources >/dev/null <<'EOF'
Types: deb
URIs: https://apt.matrixaxon.org
Suites: stable
Components: main
Signed-By: /usr/share/keyrings/axon-archive-keyring.gpg
EOF
sudo apt update
sudo apt install postgresql
sudo apt install axon-server
```

`sudo apt upgrade` installs later releases.

The repository carries amd64 and arm64 only.
A machine that also has another architecture enabled, such as i386, prints a notice that the repository does not support it.
The install still works.
Add `Architectures: amd64` or `Architectures: arm64` to the source file to fetch only that architecture.

Unattended upgrades ignore a third-party origin until it is allowed.
A file such as `/etc/apt/apt.conf.d/52unattended-upgrades-axon` can allow this one:

```
Unattended-Upgrade::Origins-Pattern {
        "origin=Axon,suite=stable";
};
```

To install one release without adding the repository, download the package instead.
That copy does not receive later upgrades from the repository:

```sh
sudo apt install postgresql
curl -fLO "https://github.com/matrix-axon/matrix-axon/releases/latest/download/axon-server_$(dpkg --print-architecture).deb"
sudo apt install "./axon-server_$(dpkg --print-architecture).deb"
```

### Fedora and RHEL

Fedora or RHEL 10, x86_64 or aarch64:

```sh
sudo dnf install postgresql-server postgresql-contrib gawk
sudo postgresql-setup --initdb
sudo systemctl enable --now postgresql
curl -fLO "https://github.com/matrix-axon/matrix-axon/releases/latest/download/axon-server.$(uname -m).rpm"
sudo dnf install "./axon-server.$(uname -m).rpm"
```

Neither package creates or starts a database when PostgreSQL is installed, so the lines before the package do that.
Skip `postgresql-setup --initdb` on a machine that already runs PostgreSQL.

On any of these systems, the install sets up the database and the service, then prints a one-time sign-in URL for the web client at `http://127.0.0.1:8080/`.
It listens on this machine only; the same output says how to reach it from other devices and how to turn the web client off.
`/usr/share/doc/axon-server/README.Debian` has the details, and [`packaging/README.md`](../packaging/README.md) describes what the packages do.

### Windows

The [Docker stack](../deploy/README.md) is the simpler way to run the server on Windows, because it also provides the PostgreSQL database.

To run it natively, install it with [winget](https://learn.microsoft.com/windows/package-manager/winget/):

```powershell
winget install MatrixAxon.AxonServer
```

This puts `axon-server` on your `PATH` (open a new terminal first), installs the Microsoft Visual C++ runtime it needs, and leaves configuring and starting the server, and providing PostgreSQL, to you.
`winget upgrade MatrixAxon.AxonServer` updates it.
Or download `axon-server-windows.zip` from the release page.
Either way it is the server with the web client built in.

### From source

See [building.md](building.md).

## Clients

### Web client

The server serves the web client at its own address (`http://127.0.0.1:8080/` for a native install, the same port for Docker), so there is nothing else to install.
Open the one-time sign-in URL the install printed.
To reach it from other devices, see [TLS and remote access](server-admin.md#tls) and the [Docker guide](../deploy/README.md#tls--remote-access-profiles).
To serve it at a path such as `https://example.com/axon/`, on a hostname that serves other things too, see [Serving Axon under a path](server-admin.md#serving-axon-under-a-path).

### Desktop app

The same web client packaged as a native app: an OS-level window that remembers which server you use.

| Platform                      | File                            |
| ----------------------------- | ------------------------------- |
| macOS (Intel + Apple Silicon) | `Axon_<version>_universal.dmg`  |
| Windows (x64)                 | `Axon_<version>_x64-setup.exe`  |
| Debian / Ubuntu (x64)         | `Axon_<version>_amd64.deb`      |
| Other Linux (x64)             | `Axon_<version>_amd64.AppImage` |

On Debian or Ubuntu, once the [repository above](#debian-and-ubuntu) is configured:

```sh
sudo apt install axon
```

`sudo apt upgrade` updates it with the server.
The package is amd64 only.

On macOS you can instead use Homebrew:

```sh
brew install --cask matrix-axon/tap/axon
```

On Windows you can instead use winget, which also keeps it up to date with `winget upgrade`:

```powershell
winget install MatrixAxon.Axon
```

On first launch the app asks for your Axon server's address: `http://<host>:8080` for the Docker stack, or your Tailscale or TLS hostname.
Then sign in with a token — `docker compose exec axon-server axon-server token issue --label desktop` — or through SSO, if your server has registered the desktop client (see [SSO sign-in](https://github.com/matrix-axon/matrix-axon/blob/main/clients/web/README.md#sso-sign-in) for the `[[oauth.clients]]` entry it needs; the Docker stack does not create one for you).
The one-time `/bootstrap/<code>` URL signs in the browser client, not the app, and minting a token consumes it — so do the browser sign-in first if you want both.
Each release also carries `THIRDPARTY-axon-desktop.txt`, the full license disclosure for everything the app bundles.

The Windows and Linux builds are x64 only, so on ARM use the browser client or build the shell yourself ([#455](https://github.com/matrix-axon/matrix-axon/issues/455)).

#### macOS

The macOS build is a universal binary, so Apple Silicon and Intel both run natively.
The macOS build is signed with a Developer ID certificate and notarized by Apple, so it opens without a Gatekeeper warning.

#### Windows

The Windows executables and installer are signed through Azure Artifact Signing (ADR 0119), so they show a verified publisher; SmartScreen may still warn on the first downloads of a new release while its reputation builds.

#### Linux

The Linux builds are made on Ubuntu 22.04, so they need glibc 2.35 or newer (Debian 12 and Ubuntu 22.04 or later).
The `.deb` requires the distro's WebKitGTK 4.1 runtime (`libwebkit2gtk-4.1-0` version 2.42 or newer).
`apt` installs it and its dependencies, including JavaScriptCore and libsoup.
If a locally installed WebKitGTK or JavaScriptCore prevents Axon from starting, the launcher tries the distro libraries and reports the paths it found if startup still fails.
The package recommends Zenity to show this error in a dialog on desktop-menu launches.
The launcher always writes the diagnostic to standard error.
The AppImage bundles its own WebKitGTK, so it needs only a new enough glibc.
The Linux builds are not signed, so some Linux desktops will warn the first time you run them.

The Linux client underlines misspelled words in the message composer, using whatever enchant dictionaries are installed.
There is no autocorrect on Linux.
WebKitGTK already pulls in enchant, so you normally only need a dictionary for each language you want checked.
Package names vary by distribution and release.
For example, to check English and Finnish on Debian or Ubuntu:

```sh
# install English and Finnish dictionaries (hunspell is the simplest route)
sudo apt install hunspell-en-us hunspell-en-gb hunspell-fi
# set LANGUAGE just for axon; separate multiple languages with a colon
LANGUAGE=fi:en_US axon
```

The languages come from the locale, so a real locale must also be set (for example `LANG=en_US.UTF-8`).
If `LANG` and `LC_ALL` are unset or `C`, `LANGUAGE` is ignored, nothing is underlined, and the app logs that the locale names no language.
The locale is read at startup, so restart the app after changing it.
An AppImage is launched the same way, as `LANGUAGE=fi:en_US ./Axon_<version>_amd64.AppImage`.
The AppImage bundles its own WebKitGTK and enchant, which may not see your system dictionaries; this has not been verified.

#### Building from source

Building the shell yourself is documented in [`clients/web/src-tauri/README.md`](../clients/web/src-tauri/README.md).

### Terminal client (axon-tui)

On Debian or Ubuntu, once the [repository above](#debian-and-ubuntu) is configured:

```sh
sudo apt install axon-tui
```

`sudo apt upgrade` updates it with the server.
The package is amd64 and arm64.
It does not install or start `axon-server`.

To install one release without adding the repository, download the package instead.
That copy does not receive later upgrades from the repository:

```sh
curl -fLO "https://github.com/matrix-axon/matrix-axon/releases/latest/download/axon-tui_$(dpkg --print-architecture).deb"
sudo apt install "./axon-tui_$(dpkg --print-architecture).deb"
```

On Fedora or RHEL 10, x86_64 or aarch64:

```sh
curl -fLO "https://github.com/matrix-axon/matrix-axon/releases/latest/download/axon-tui.$(uname -m).rpm"
sudo dnf install "./axon-tui.$(uname -m).rpm"
```

These packages are built on Ubuntu 22.04, so they need glibc 2.35 or newer (Debian 12, Ubuntu 22.04 or later, and RHEL 10 or later).
There is no service to start.
The package puts `axon-tui` on your `PATH`.

On macOS:

```sh
brew install matrix-axon/tap/axon-tui
```

On Windows:

```powershell
winget install MatrixAxon.AxonTui
```

This puts `axon-tui` on your `PATH` (open a new terminal first) and installs the Microsoft Visual C++ runtime it needs.

The release page also has a zip of `axon-tui` for Windows, macOS, and x86_64 Linux.

Point it at a running server.
For the Docker stack, no repo is needed, since the token comes from the container's own CLI:

```sh
# 1. Mint a token from the running stack:
docker compose exec axon-server axon-server token issue --label tui

# 2. Run the TUI against the front door, pasting that token:
axon-tui --base-url http://127.0.0.1:8080 --token <token>
```

The TUI reaches the API through the same `web` front door as the browser (use your `AXON_PORT` if you changed it).
For a native install, mint the token with `axon-server token issue --label tui` instead (see [Authentication](server-admin.md#authentication)).
The flags are the quickest path;
`axon-tui` also reads `AXON_BASE_URL` / `AXON_TOKEN`, or a `~/.config/axon-tui/config.toml` with a `[server]` block (`base_url` / `bearer_token`).
Minting a token creates a credential, which consumes the one-time web bootstrap if you haven't used it yet — so do the browser sign-in first if you want both the web client and the TUI.
See the [TUI guide](../clients/tui/README.md) for everything else.

### iOS and iPadOS

Install an older build [directly from the App Store](https://apps.apple.com/us/app/matrix-axon/id6813675186), or get a recent TestFlight beta build by posting in [#axon-developer:bostoncoop.net](https://matrix.to/#/%23axon-developer%3Abostoncoop.net).

Current builds need iOS 26.0 or later.
The minimum is `bundle.iOS.minimumSystemVersion` in `clients/web/src-tauri/tauri.conf.json`, and the iOS launch check launches the app on that iOS.

### Android

Download the [Android build](https://github.com/matrix-axon/matrix-axon/releases/latest/download/app-universal-release-signed.apk), an APK for arm64 devices.
APKs from releases before 0.2.4 were signed with a different key, so if you installed one, uninstall it before installing a newer build.
A device holds either that APK or the Play Store build, not both, and moving between them also means uninstalling.

To have updates offered to you, install it with an [F-Droid](https://f-droid.org/) client from our own repository.
With the client installed, open [this link to add the repository](https://fdroid.link/#https://fdroid.matrixaxon.org/fdroid/repo?fingerprint=5fed7edcd1f8f89906f14d3406216a649de9f99e540ffad1fea3fe0ac1a4c220) on the device, or add it by hand in the client's repository settings:

- Address: `https://fdroid.matrixaxon.org/fdroid/repo`
- Fingerprint (SHA-256): `5fed7edcd1f8f89906f14d3406216a649de9f99e540ffad1fea3fe0ac1a4c220`

It serves the same APK, so you can move between the download and F-Droid without uninstalling.
A new release can take a day or so to appear there after its APK is published.

The exception is an Axon that came from the Play Store, or from an APK before 0.2.4: it was signed with a different key, so F-Droid shows "Signature mismatch, can't install" on every version.
Android won't update an app across keys, so uninstall Axon, install it again from F-Droid, and sign in again.
Your history, keys and read state live on your Axon server, so only this device's sign-in and local state are lost.

A Play Store beta build is available, and anyone can [opt in to the closed test](https://play.google.com/apps/testing/org.matrixaxon.axon).
Once we have sufficient beta testers, we'll be able to push a release version.
