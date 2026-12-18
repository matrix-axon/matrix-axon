#!/usr/bin/env python3
"""Ask Firebase whether it accepts the certificate an APK is signed with.

    firebase-cert-check.py <apk>

The API key compiled into the app is restricted to a package name and the SHA-1
of each certificate that signs it (ADR 0146, decision 4). An APK signed by a
certificate the key does not list builds, installs and runs, and can never
register for push. Nothing before that says so: the certificate Play signs with
is not in this repository, and one read from the console by its label can be the
wrong one.

So this reads the key and the certificate from the APK itself, and makes the
call the app makes first, creating a Firebase installation. An installation that
is created is deleted again.

Exit 0: Firebase accepted every signing certificate.
Exit 1: Firebase refused one (HTTP 403), or the APK has no Firebase configuration.
Exit 3: could not tell (network, an unexpected answer, an unreadable APK).

Needs ANDROID_HOME, for aapt2 and apksigner. Standard library only.
"""

from __future__ import annotations

import importlib.util
import json
import os
import re
import subprocess
import sys
import urllib.parse
from pathlib import Path

sys.dont_write_bytecode = True

_spec = importlib.util.spec_from_file_location(
    "play_next_version_code", Path(__file__).with_name("play-next-version-code.py")
)
play_api = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(play_api)

PlayError = play_api.PlayError

# Overridable so the tests can point it at a local server. Nothing else sets it.
API = os.environ.get("FIREBASE_API_BASE", "https://firebaseinstallations.googleapis.com")

ACCEPTED, REFUSED, UNKNOWN = 0, 1, 3


class CheckError(Exception):
    """The check could not be made."""


def build_tool(name: str) -> str:
    home = os.environ.get("ANDROID_HOME")
    if not home:
        raise CheckError("set ANDROID_HOME to the Android SDK")

    def version(path: Path) -> list[int]:
        return [int(part) for part in re.findall(r"\d+", path.name)]

    found = sorted((p for p in Path(home, "build-tools").glob("*") if (p / name).is_file()), key=version)
    if not found:
        raise CheckError(f"no {name} under {home}/build-tools")
    return str(found[-1] / name)


def output(*command: str) -> str:
    try:
        done = subprocess.run(command, capture_output=True, text=True, errors="replace", check=False)
    except OSError as err:
        raise CheckError(f"could not run {command[0]}: {err}") from err
    if done.returncode != 0:
        raise CheckError(f"{Path(command[0]).name} failed: {done.stderr.strip() or 'no message'}")
    return done.stdout


def package_name(apk: str) -> str:
    match = re.search(r"^package: name='([^']+)'", output(build_tool("aapt2"), "dump", "badging", apk), re.M)
    if not match:
        raise CheckError("could not read the package name")
    return match.group(1)


def firebase_strings(apk: str) -> dict[str, str]:
    """The values the Google services plugin compiled into the APK."""
    found: dict[str, str] = {}
    name = None
    for line in output(build_tool("aapt2"), "dump", "resources", apk).splitlines():
        resource = re.match(r"\s*resource 0x[0-9a-f]+ string/(\w+)\s*$", line)
        if resource:
            name = resource.group(1)
            continue
        value = re.match(r'\s*\(\) "(.*)"\s*$', line)
        if value and name in ("google_api_key", "google_app_id", "project_id"):
            found[name] = value.group(1)
        name = None
    return found


def signing_sha1s(apk: str) -> list[str]:
    """Every distinct signer. The source stamp is not a signer of the app."""
    printed = output(build_tool("apksigner"), "verify", "--print-certs", apk)
    found: list[str] = []
    for line in printed.splitlines():
        match = re.match(r"(?!Source Stamp).*certificate SHA-1 digest: ([0-9a-f]{40})\s*$", line)
        if match and match.group(1).upper() not in found:
            found.append(match.group(1).upper())
    if not found:
        raise CheckError("apksigner printed no signing certificate")
    return found


def colons(sha1: str) -> str:
    return ":".join(sha1[i : i + 2] for i in range(0, len(sha1), 2))


def probe(config: dict[str, str], package: str, sha1: str) -> tuple[int, str]:
    """One verdict for one certificate, with the line that explains it."""
    base = f"{API}/v1/projects/{urllib.parse.quote(config['project_id'], safe='')}/installations"
    headers = {
        "x-goog-api-key": config["google_api_key"],
        "X-Android-Package": package,
        "X-Android-Cert": sha1,
        "Content-Type": "application/json",
    }
    body = {"appId": config["google_app_id"], "authVersion": "FIS_v2", "sdkVersion": "a:17.2.0"}
    status, parsed = play_api.request("POST", base, headers=headers, body=json.dumps(body).encode())
    key_end = config["google_api_key"][-6:]
    if status == 403:
        return REFUSED, (
            f"Firebase refused {package} signed by {colons(sha1)} (HTTP 403: {play_api.api_message(parsed)}).\n"
            f"  In Google Cloud Console, project {config['project_id']}, APIs & Services > Credentials, open the\n"
            f"  API key ending {key_end} and add that package and SHA-1 under Android restrictions."
        )
    if status != 200:
        return UNKNOWN, f"Firebase answered HTTP {status} for {colons(sha1)}: {play_api.api_message(parsed)}"

    fid, token = parsed.get("fid"), parsed.get("refreshToken")
    if isinstance(fid, str) and isinstance(token, str):
        # Best effort: the answer is already known.
        try:
            deleted, _ = play_api.request(
                "DELETE",
                f"{base}/{urllib.parse.quote(fid, safe='')}",
                headers={**headers, "Authorization": f"FIS_v2 {token}"},
            )
        except PlayError as err:
            deleted = str(err)
        if deleted != 200:
            print(f"warning: the test installation was not deleted ({deleted})", file=sys.stderr)
    return ACCEPTED, f"Firebase accepts {package} signed by {colons(sha1)}"


def check_apk(apk: str) -> int:
    try:
        config = firebase_strings(apk)
        missing = [name for name in ("google_api_key", "google_app_id", "project_id") if not config.get(name)]
        if missing:
            print(
                f"error: {apk} has no {', '.join(missing)}: google-services.json did not reach the build",
                file=sys.stderr,
            )
            return REFUSED
        package = package_name(apk)
        verdicts = []
        for sha1 in signing_sha1s(apk):
            verdict, message = probe(config, package, sha1)
            print(message if verdict == ACCEPTED else f"error: {message}", file=sys.stderr)
            verdicts.append(verdict)
    except (CheckError, PlayError) as err:
        print(f"error: could not check {apk} against Firebase: {err}", file=sys.stderr)
        return UNKNOWN
    if REFUSED in verdicts:
        return REFUSED
    return UNKNOWN if UNKNOWN in verdicts else ACCEPTED


def main(argv: list[str]) -> int:
    if len(argv) != 2 or argv[1] in ("-h", "--help"):
        print("usage: firebase-cert-check.py <apk>", file=sys.stderr)
        return 2
    return check_apk(argv[1])


if __name__ == "__main__":
    sys.exit(main(sys.argv))
