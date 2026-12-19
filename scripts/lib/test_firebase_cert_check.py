#!/usr/bin/env python3
"""Tests for firebase-cert-check.py and play-check-cert.py.

    python3 scripts/lib/test_firebase_cert_check.py

The helpers run as subprocesses against the local stand-in from
test_play_next_version_code.py, with `aapt2` and `apksigner` replaced by scripts
that print what the real ones do. Nothing touches the network or a real
credential. What this cannot show is that Firebase, Play and the SDK tools answer
in these shapes; a run against a real upload is what shows that.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import itertools
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

import test_play_next_version_code as base

CHECK = Path(__file__).with_name("firebase-cert-check.py")
PLAY_CHECK = Path(__file__).with_name("play-check-cert.py")
PACKAGE = base.PACKAGE
INSTALLATIONS = "/v1/projects/demo-project/installations"
GENERATED = f"/androidpublisher/v3/applications/{PACKAGE}/generatedApks/1001"
API_KEY = "AIzaTestKeyNotReal-abc123"

GOOD = "11" * 20
BAD = "22" * 20
STAMP = "33" * 20

RESOURCES = f'''    resource 0x7f10004b string/google_api_key
      () "{API_KEY}"
    resource 0x7f10004c string/google_app_id
      () "1:1:android:0"
    resource 0x7f1000c3 string/project_id
      () "demo-project"
'''

# The stand-in "APK" is a text file holding the signer's SHA-1.
APKSIGNER = f'''#!/bin/sh
for last; do :; done
echo "Signer #1 certificate SHA-1 digest: $(cat "$last")"
echo "Source Stamp Signer certificate SHA-1 digest: {STAMP}"
'''


class CertCheckTest(base.HelperTest):
    def sdk(self, resources=RESOURCES):
        home = Path(tempfile.mkdtemp(dir=self.dir))
        tools = home / "build-tools" / "36.0.0"
        tools.mkdir(parents=True)
        (home / "resources.txt").write_text(resources)
        (tools / "aapt2").write_text(
            "#!/bin/sh\n"
            f'if [ "$2" = badging ]; then echo "package: name=\'{PACKAGE}\' versionCode=\'1001\'"; '
            f'else cat "{home}/resources.txt"; fi\n'
        )
        (tools / "apksigner").write_text(APKSIGNER)
        for tool in tools.iterdir():
            tool.chmod(0o755)
        return home

    def firebase_routes(self, status=200):
        def create(handler, body):
            if handler.headers.get("X-Android-Cert") != GOOD.upper():
                return 403, {"error": {"message": "Permission denied on the service."}}
            if status != 200:
                return status, {"error": {"message": "backend unavailable"}}
            return 200, {"fid": "fid-1", "refreshToken": "refresh-1"}

        return {
            ("POST", INSTALLATIONS): create,
            ("DELETE", f"{INSTALLATIONS}/fid-1"): lambda h, b: (200, {}),
        }

    def environment(self, server, sdk, **extra):
        return {
            "PATH": os.environ["PATH"],
            "ANDROID_HOME": str(sdk),
            "FIREBASE_API_BASE": server.base,
            **extra,
        }

    def check(self, sha1, *, status=200, resources=RESOURCES):
        apk = Path(tempfile.mkdtemp(dir=self.dir)) / "app.apk"
        apk.write_text(sha1)
        with base.Server(self.firebase_routes(status)) as server:
            result = subprocess.run(
                [sys.executable, "-B", str(CHECK), str(apk)],
                env=self.environment(server, self.sdk(resources)),
                capture_output=True,
                text=True,
                timeout=60,
            )
        return result, server

    def test_an_accepted_certificate_passes_and_leaves_no_installation(self):
        result, server = self.check(GOOD)
        self.assertEqual(result.returncode, 0, result.stderr)
        deleted = server.calls("DELETE")
        self.assertEqual([path for path, _, _ in deleted], [f"{INSTALLATIONS}/fid-1"])
        self.assertEqual(deleted[0][1]["Authorization"], "FIS_v2 refresh-1")
        # The source stamp is not a signer of the app.
        self.assertEqual(len(server.calls("POST")), 1)

    def test_a_refused_certificate_fails_and_says_what_to_add(self):
        result, _ = self.check(BAD)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(":".join(["22"] * 20), result.stderr)
        self.assertIn("ending abc123", result.stderr)
        self.assertNotIn(API_KEY, result.stderr)

    def test_another_answer_is_not_called_a_refusal(self):
        result, _ = self.check(GOOD, status=503)
        self.assertEqual(result.returncode, 3, result.stderr)

    def test_an_apk_without_firebase_configuration_fails(self):
        result, server = self.check(GOOD, resources="")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("google-services.json did not reach the build", result.stderr)
        self.assertEqual(server.requests, [])

    def play_check(self, signers, *, listed=True, pending=0):
        """Run the Play helper with one generated APK per signer."""

        def media(sha1):
            def handler(request, body):
                raw = sha1.encode()
                request.send_response(200)
                request.send_header("Content-Length", str(len(raw)))
                request.end_headers()
                request.wfile.write(raw)
                # The stand-in writes its own JSON after this; send it nowhere.
                request.wfile = open(os.devnull, "wb")
                return 200, None

            return handler

        entries = [
            {"certificateSha256Hash": f"hash-{i}", "generatedUniversalApk": {"downloadId": f"apk{i}"}}
            for i in range(len(signers))
        ]
        # The first `pending` listings name the keys before their universal APKs.
        listings = itertools.count()

        def listing(handler, body):
            if not listed:
                return 404, {}
            if next(listings) < pending:
                return 200, {"generatedApks": [{"certificateSha256Hash": e["certificateSha256Hash"]} for e in entries]}
            return 200, {"generatedApks": entries}

        routes = {
            **self.play_routes(),
            **self.firebase_routes(),
            ("GET", GENERATED): listing,
        }
        for i, sha1 in enumerate(signers):
            routes[("GET", f"{GENERATED}/downloads/apk{i}:download")] = media(sha1)

        directory = Path(tempfile.mkdtemp(dir=self.dir))
        with base.Server(routes) as server:
            key = directory / "sa.json"
            key.write_text(json.dumps({
                "client_email": base.EMAIL,
                "private_key": self.pem,
                "token_uri": f"{server.base}/token",
            }))
            result = subprocess.run(
                [sys.executable, "-B", str(PLAY_CHECK), PACKAGE, "1001"],
                env=self.environment(
                    server,
                    self.sdk(),
                    PLAY_SERVICE_ACCOUNT_JSON=str(key),
                    PLAY_API_BASE=server.base,
                    PLAY_CHECK_ATTEMPTS="2",
                    PLAY_CHECK_WAIT_SECONDS="0",
                ),
                capture_output=True,
                text=True,
                timeout=60,
            )
        self.assertNoSecrets(result)
        return result

    def test_every_key_play_signs_with_is_checked(self):
        self.assertEqual(self.play_check([GOOD]).returncode, 0)
        result = self.play_check([GOOD, BAD])
        self.assertEqual(result.returncode, 1, result.stderr)

    def test_play_with_nothing_generated_is_not_a_pass(self):
        result = self.play_check([GOOD], listed=False)
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("no generated APKs", result.stderr)

    def test_a_universal_apk_still_being_generated_is_waited_for(self):
        result = self.play_check([GOOD], pending=1)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_key_that_never_gets_a_universal_apk_is_not_a_pass(self):
        result = self.play_check([GOOD], pending=2)
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("no universal APK for the key with SHA-256 hash-0", result.stderr)


# Only the plumbing of the version-code tests is wanted, not the tests again.
for _name in dir(base.HelperTest):
    if _name.startswith("test_"):
        setattr(CertCheckTest, _name, None)

if __name__ == "__main__":
    unittest.main()
