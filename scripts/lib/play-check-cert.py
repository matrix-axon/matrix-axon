#!/usr/bin/env python3
"""Check the certificates Play signs a version with against Firebase.

    play-check-cert.py <package-name> <version-code>

A bundle is uploaded signed with the upload key, and Play signs what it delivers
with keys of its own, so the certificate that matters does not exist until after
the upload. This asks Play for the universal APK of each of those keys and runs
`firebase-cert-check.py` on it.

Uses the same service account as `play-next-version-code.py`
(PLAY_SERVICE_ACCOUNT_JSON). Needs ANDROID_HOME. Reads from Play and changes
nothing there.

Exit 0: Firebase accepted every certificate. 1: it refused one. 3: could not tell.
"""

from __future__ import annotations

import importlib.util
import os
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True


def _load(name: str, file: str):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(file))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


firebase = _load("firebase_cert_check", "firebase-cert-check.py")
# The same module object the Firebase helper loaded, so one PlayError.
play_api = firebase.play_api
PlayError = play_api.PlayError

# Play generates the APKs after the commit, not during it.
ATTEMPTS = int(os.environ.get("PLAY_CHECK_ATTEMPTS", "12"))
WAIT_SECONDS = float(os.environ.get("PLAY_CHECK_WAIT_SECONDS", "10"))
DOWNLOAD_TIMEOUT_SECONDS = 900


def universal_download_id(entry: dict) -> str | None:
    return (entry.get("generatedUniversalApk") or {}).get("downloadId")


def generated_apks(package: str, version_code: str, token: str, account: dict) -> list[dict]:
    """One entry per key Play signs this version with.

    Waits for every entry to name a universal APK. After the last attempt, returns
    what Play lists, so that the caller can say which key has none.
    """
    entries: list[dict] = []
    for attempt in range(ATTEMPTS):
        status, parsed = play_api.play("GET", f"{package}/generatedApks/{version_code}", token)
        if status == 200:
            listed = [entry for entry in parsed.get("generatedApks") or [] if isinstance(entry, dict)]
            if listed:
                entries = listed
                if all(universal_download_id(entry) for entry in listed):
                    break
        elif status != 404:
            raise play_api.explain(status, parsed, "list the generated APKs", package, account)
        if attempt + 1 < ATTEMPTS:
            time.sleep(WAIT_SECONDS)
    if not entries:
        raise PlayError(f"Play has no generated APKs for versionCode {version_code} yet")
    return entries


def download(package: str, version_code: str, download_id: str, token: str, into: Path) -> None:
    url = (
        f"{play_api.API}/androidpublisher/v3/applications/{package}/generatedApks/{version_code}"
        f"/downloads/{urllib.parse.quote(download_id, safe='')}:download?alt=media"
    )
    request = urllib.request.Request(url, headers={"Authorization": f"Bearer {token}"})
    try:
        with urllib.request.urlopen(request, timeout=DOWNLOAD_TIMEOUT_SECONDS) as response:
            into.write_bytes(response.read())
    except urllib.error.HTTPError as err:
        raise PlayError(f"Play refused to download the APK (HTTP {err.code})") from err
    except (urllib.error.URLError, TimeoutError, OSError) as err:
        raise PlayError(f"could not download the APK: {err}") from err


def check(package: str, version_code: str) -> int:
    account = play_api.load_service_account(os.path.expanduser(os.environ["PLAY_SERVICE_ACCOUNT_JSON"]))
    token = play_api.fetch_token(account)
    quoted = urllib.parse.quote(package, safe="")
    verdicts = []
    with tempfile.TemporaryDirectory(prefix="play-apk-") as directory:
        for index, entry in enumerate(generated_apks(quoted, version_code, token, account)):
            download_id = universal_download_id(entry)
            if not download_id:
                print(
                    "error: Play lists no universal APK for the key with SHA-256 "
                    f"{entry.get('certificateSha256Hash', 'unknown')}",
                    file=sys.stderr,
                )
                verdicts.append(firebase.UNKNOWN)
                continue
            apk = Path(directory) / f"universal-{index}.apk"
            download(quoted, version_code, download_id, token, apk)
            verdicts.append(firebase.check_apk(str(apk)))
    if firebase.REFUSED in verdicts:
        return firebase.REFUSED
    return firebase.UNKNOWN if firebase.UNKNOWN in verdicts else firebase.ACCEPTED


def main(argv: list[str]) -> int:
    if len(argv) != 3 or not argv[2].isdigit():
        print("usage: play-check-cert.py <package-name> <version-code>", file=sys.stderr)
        return 2
    if not os.environ.get("PLAY_SERVICE_ACCOUNT_JSON"):
        print("error: set PLAY_SERVICE_ACCOUNT_JSON to the path of the service-account key (JSON)", file=sys.stderr)
        return 2
    try:
        return check(argv[1], argv[2])
    except PlayError as err:
        print(f"error: {err}", file=sys.stderr)
        return firebase.UNKNOWN


if __name__ == "__main__":
    sys.exit(main(sys.argv))
