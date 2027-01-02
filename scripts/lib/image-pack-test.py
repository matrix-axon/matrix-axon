#!/usr/bin/env python3
"""The Matrix and Axon sides of scripts/image-pack-test.sh (standard library only).

    image-pack-test.py proxy <listen port> <homeserver port>
    image-pack-test.py before <state file>   # every scenario up to the crash
    image-pack-test.py after <state file>    # the retry after the restart

The proxy stands between axon and Synapse. It forwards everything, except that
a request can be armed to go wrong once:

    POST /__fault {"method", "path", "do": "drop" | "hold"}

`drop` lets Synapse do the work and closes the connection without an answer.
`hold` never forwards the request, and never answers it. `GET /__fault` says
whether the armed fault has been used.
"""

import http.client
import http.server
import json
import os
import struct
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
import zlib
from concurrent.futures import ThreadPoolExecutor

STABLE = "m.room.image_pack"
LEGACY = "im.ponies.room_emotes"
ENABLED = "m.image_pack.rooms"
LEGACY_ENABLED = "im.ponies.emote_rooms"
PACK_ROOM = "com.beeper.image_pack"
TIMEOUT = int(os.environ.get("TIMEOUT", "90"))


# --- the proxy ---------------------------------------------------------------


class Proxy(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    upstream = 0
    fault = None
    used = False
    lock = threading.Lock()

    def log_message(self, *args):
        pass

    def answer(self, status, headers, body):
        self.send_response(status)
        for name, value in headers:
            if name.lower() not in ("transfer-encoding", "connection", "content-length"):
                self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def take_fault(self):
        with Proxy.lock:
            fault = Proxy.fault
            if fault and fault["method"] == self.command and fault["path"] in self.path:
                Proxy.fault, Proxy.used = None, True
                return fault["do"]
        return None

    def handle_any(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if self.path == "/__fault":
            with Proxy.lock:
                if self.command == "POST":
                    Proxy.fault, Proxy.used = json.loads(body), False
                state = json.dumps({"used": Proxy.used}).encode()
            return self.answer(200, [("Content-Type", "application/json")], state)
        fault = self.take_fault()
        if fault == "hold":
            time.sleep(600)
        upstream = http.client.HTTPConnection("127.0.0.1", Proxy.upstream, timeout=120)
        try:
            headers = {k: v for k, v in self.headers.items() if k.lower() != "connection"}
            upstream.request(self.command, self.path, body, headers)
            response = upstream.getresponse()
            answer = response.read()
        finally:
            upstream.close()
        if fault:
            self.close_connection = True
            return None
        try:
            self.answer(response.status, response.getheaders(), answer)
        except ConnectionError:
            # axon gave up on the request, or the test killed it.
            self.close_connection = True
        return None

    do_GET = do_POST = do_PUT = do_DELETE = do_OPTIONS = handle_any


def proxy(listen, upstream):
    Proxy.upstream = int(upstream)
    server = http.server.ThreadingHTTPServer(("127.0.0.1", int(listen)), Proxy)
    server.daemon_threads = True
    server.serve_forever()


# --- the test ----------------------------------------------------------------


def quote(text):
    return urllib.parse.quote(text, safe="")


def call(base, token, method, path, body=None, raw=None, kind="application/json"):
    """One request; returns the status and the parsed body."""
    data = raw if raw is not None else None if body is None else json.dumps(body).encode()
    headers = {"Authorization": f"Bearer {token}", "Content-Type": kind}
    request = urllib.request.Request(base + path, data, headers, method=method)
    try:
        with urllib.request.urlopen(request, timeout=TIMEOUT) as response:
            return response.status, json.loads(response.read() or b"null")
    except urllib.error.HTTPError as err:
        text = err.read()
        try:
            return err.code, json.loads(text)
        except ValueError:
            return err.code, text.decode(errors="replace")


class Matrix:
    """A user of another client, talking to Synapse and not through axon."""

    def __init__(self, user, password):
        self.base = os.environ["HS_DIRECT_URL"]
        self.token = ""
        login = self.ok(
            "POST",
            "/login",
            {
                "type": "m.login.password",
                "identifier": {"type": "m.id.user", "user": user},
                "password": password,
            },
        )
        self.token, self.user = login["access_token"], login["user_id"]

    def call(self, method, path, body=None):
        return call(self.base + "/_matrix/client/v3", self.token, method, path, body)

    def ok(self, method, path, body=None):
        status, answer = self.call(method, path, body)
        assert status == 200, f"{method} {path}: {status} {answer}"
        return answer

    def state(self, room, kind, key=""):
        status, answer = self.call("GET", f"/rooms/{quote(room)}/state/{kind}/{quote(key)}")
        assert status in (200, 404), f"{kind}: {status} {answer}"
        return answer if status == 200 else None

    def put_state(self, room, kind, key, content):
        self.ok("PUT", f"/rooms/{quote(room)}/state/{kind}/{quote(key)}", content)

    def data(self, kind):
        status, answer = self.call("GET", f"/user/{quote(self.user)}/account_data/{kind}")
        return answer if status == 200 else None

    def own_rooms(self):
        """The joined pack rooms this user created."""
        rooms = self.ok("GET", "/joined_rooms")["joined_rooms"]
        return [
            room
            for room in rooms
            if any(
                event["type"] == "m.room.create"
                and event["content"].get("type") == PACK_ROOM
                and event["sender"] == self.user
                for event in self.ok("GET", f"/rooms/{quote(room)}/state")
            )
        ]


class Axon:
    def __init__(self, account):
        self.account = account
        self.base = f"{os.environ['AXON_BASE_URL']}/v1/accounts/{account}"

    def call(self, method, path, body=None, **how):
        return call(self.base, os.environ["AXON_TOKEN"], method, path, body, **how)

    def ok(self, method, path, body=None, **how):
        status, answer = self.call(method, path, body, **how)
        assert status == 200, f"{method} {path}: {status} {answer}"
        return answer["data"]

    def create(self, key=None, **fields):
        fields.setdefault("images", [image("wave")])
        return self.ok("POST", "/image-packs", {"state_key": key or new_key(), **fields})

    def edit(self, room, key, **fields):
        path = f"/rooms/{quote(room)}/image-packs"
        return self.call("PATCH", path, {"state_key": key, **fields})

    def enable(self, room, key, enabled):
        body = {"room_id": room, "state_key": key, "enabled": enabled}
        self.ok("PUT", "/image-packs/enabled", body)

    def listed(self, room, key):
        for pack in self.ok("GET", "/image-packs")["packs"]:
            if (pack["room_id"], pack["state_key"]) == (room, key):
                return pack
        return None


def new_key():
    return str(uuid.uuid4())


def image(shortcode, **fields):
    return {"shortcode": shortcode, "url": "mxc://localhost/" + "a" * 24, **fields}


def until(what, check):
    deadline = time.time() + TIMEOUT
    while time.time() < deadline:
        found = check()
        if found:
            return found
        time.sleep(0.25)
    raise AssertionError(f"timed out waiting until {what}")


def arm(**fault):
    call(os.environ["PROXY_URL"], "", "POST", "/__fault", fault)


def fault_used():
    return call(os.environ["PROXY_URL"], "", "GET", "/__fault")[1]["used"]


def same(got, want, what):
    assert got == want, f"{what}: wanted {want}, got {got}"


def png(width, height):
    def chunk(kind, data):
        check = zlib.crc32(kind + data)
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", check)

    rows = (b"\0" + b"\x40\x80\xc0" * width) * height
    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(rows))
        + chunk(b"IEND", b"")
    )


class Scenarios:
    def __init__(self, state):
        self.alice, self.bob = Axon(state["alice"]), Axon(state["bob"])
        password = os.environ["ITEST_PASSWORD"]
        self.a = Matrix(state["alice_user"], password)
        self.b = Matrix(state["bob_user"], password)
        self.room = state.get("room")

    def shared_room(self):
        """A room where both may change packs, known to axon for both."""
        levels = {"users": {self.a.user: 100, self.b.user: 50}, "state_default": 50}
        request = {
            "preset": "private_chat",
            "name": "Packs",
            "invite": [self.b.user],
            "power_level_content_override": levels,
        }
        # A creator's level is implicit from room version 12 on, and an error there.
        status, answer = self.a.call("POST", "/createRoom", request)
        if status != 200:
            del levels["users"][self.a.user]
            answer = self.a.ok("POST", "/createRoom", request)
        self.room = answer["room_id"]
        self.b.ok("POST", f"/join/{quote(self.room)}", {})
        path = f"/rooms/{quote(self.room)}/image-packs"
        for axon in (self.alice, self.bob):
            until("axon knows the room", lambda a=axon: a.call("GET", path)[1].get("data", {}).get("can_add"))

    def upload(self):
        bytes_ = png(5, 3)
        query = "?kind=file&filename=wave"
        staged = self.alice.ok(
            "POST", f"/media/uploads{query}", raw=bytes_, kind="application/octet-stream"
        )
        done = self.alice.ok("POST", "/image-packs/images", {"upload_id": staged["upload_id"]})
        want = {"w": 5, "h": 3, "size": len(bytes_), "mimetype": "image/png"}
        same({k: v for k, v in done["info"].items() if v is not None}, want, "info")
        url = done["url"].removeprefix("mxc://")
        request = urllib.request.Request(
            f"{self.a.base}/_matrix/client/v1/media/download/{url}",
            headers={"Authorization": f"Bearer {self.b.token}"},
        )
        with urllib.request.urlopen(request, timeout=TIMEOUT) as response:
            same(response.read(), bytes_, "the image another user downloads, unencrypted")
        for length in (41, len(bytes_) - 4):
            staged = self.alice.ok(
                "POST",
                f"/media/uploads{query}",
                raw=bytes_[:length],
                kind="application/octet-stream",
            )
            body = {"upload_id": staged["upload_id"]}
            status, answer = self.alice.call("POST", "/image-packs/images", body)
            same(status, 400, f"the first {length} bytes of an image: {answer}")

    def concurrent_edits(self):
        key = new_key()
        self.alice.create(key, room_id=self.room, images=[])
        content = self.a.state(self.room, STABLE, key)
        content["org.example.kept"] = {"by": ["another", "client"]}
        self.a.put_state(self.room, STABLE, key, content)
        names = [f"image{i}" for i in range(12)]
        people = (self.alice, self.bob)
        with ThreadPoolExecutor(len(names)) as pool:
            done = pool.map(
                lambda at: people[at[0] % 2].edit(self.room, key, images=[image(at[1])]),
                enumerate(names),
            )
            for status, answer in done:
                same(status, 200, answer)
        now = self.a.state(self.room, STABLE, key)
        same(sorted(now["images"]), sorted(names), "images after twelve edits at once")
        same(now["org.example.kept"], {"by": ["another", "client"]}, "another client's field")
        same(self.a.state(self.room, LEGACY, key), None, "the legacy copy of a new pack")
        status, answer = self.bob.edit(
            self.room, key, images=[{**image("image1"), "url": "mxc://localhost/other"}]
        )
        same((status, answer.get("shortcodes")), (409, ["image1"]), "a taken shortcode")

    def legacy_pack(self):
        pack = {"images": {"old": {"url": "mxc://localhost/old"}}}
        self.a.put_state(self.room, LEGACY, "", pack)
        status, answer = self.bob.edit(self.room, "", images=[image("new")])
        same(status, 200, answer)
        same(sorted(self.a.state(self.room, LEGACY)["images"]), ["new", "old"], "legacy pack")
        same(self.a.state(self.room, STABLE), None, "a stable copy of a legacy pack")

    def retried_create(self):
        key = new_key()
        first = self.alice.create(key, room_id=self.room, display_name="First")
        again = self.alice.create(key, room_id=self.room, display_name="Second")
        assert first["event_id"] and not again["event_id"], "a retry writes nothing"
        same(again["display_name"], "First", "what a retry returns")

    def read_after_enabling(self):
        key = new_key()
        self.alice.create(key, room_id=self.room)
        until("the pack has synced", lambda: self.alice.listed(self.room, key))
        for enabled in [True, False] * 5:
            self.alice.enable(self.room, key, enabled)
            same(self.alice.listed(self.room, key)["enabled"], enabled, "read at once")
            for kind in (ENABLED, LEGACY_ENABLED):
                rooms = self.a.data(kind)["rooms"]
                same(key in rooms.get(self.room, {}), enabled, kind)

    def image_limit(self):
        key = new_key()
        full = [image(f"image{i:03}") for i in range(512)]
        made = self.alice.create(key, room_id=self.room, images=full)
        same((made["image_count"], made["partial"]), (512, False), "a full pack")
        before = self.a.state(self.room, STABLE, key)
        status, answer = self.alice.edit(self.room, key, images=[image("onemore")])
        same((status, answer["error"]["code"]), (413, "image_pack_too_large"), "a 513th image")
        long = [image(f"image{i:03}", body="long " * 200) for i in range(100)]
        status, answer = self.alice.edit(self.room, key, images=long)
        same((status, answer["error"]["code"]), (413, "image_pack_too_large"), "a large event")
        same(self.a.state(self.room, STABLE, key), before, "the pack after both refusals")
        status, answer = self.alice.edit(
            self.room, key, remove=["image000"], images=[image("onemore")]
        )
        same((status, answer["data"]["image_count"]), (200, 512), "one out and one in")

    def own_packs(self):
        """The second comes before the first room can have synced."""
        same(self.a.own_rooms(), [], "pack rooms at the start")
        self.first_key = new_key()
        with ThreadPoolExecutor(2) as pool:
            one = pool.submit(self.alice.create, self.first_key)
            two = pool.submit(self.alice.create)
            one, two = one.result(), two.result()
        three = self.alice.create()
        same({pack["room_id"] for pack in (one, two, three)}, {one["room_id"]}, "their room")
        self.own = one["room_id"]
        same(self.a.own_rooms(), [self.own], "pack rooms")
        assert all(pack["own"] and pack["enabled"] for pack in (one, two, three)), "marks"
        same(self.a.state(self.own, "m.room.join_rules")["join_rule"], "invite", "join rule")
        same(self.a.state(self.own, "m.room.encryption"), None, "encryption")
        same(self.a.state(self.own, "m.room.power_levels")["events_default"], 100, "events")
        again = self.alice.create(self.first_key)
        same((again["room_id"], again["event_id"]), (self.own, None), "a retry")
        pack = until("it has synced", lambda: self.alice.listed(self.own, self.first_key))
        assert pack["own"] and pack["enabled"] and pack["can_edit"], pack

    def shared_own_room(self):
        self.a.ok("POST", f"/rooms/{quote(self.own)}/invite", {"user_id": self.b.user})
        again = self.alice.create(self.first_key)
        same(again["room_id"], self.own, "a retry of a pack in a room shared since")
        made = self.alice.create()
        assert made["room_id"] != self.own, "a new pack went to a shared room"
        same(len(self.a.own_rooms()), 2, "pack rooms")
        same(self.alice.create()["room_id"], made["room_id"], "the next pack's room")
        self.second = made["room_id"]

    def lost_create_response(self):
        self.a.ok("POST", f"/rooms/{quote(self.second)}/invite", {"user_id": self.b.user})
        arm(method="POST", path="/createRoom", do="drop")
        key = new_key()
        status, answer = self.alice.call(
            "POST", "/image-packs", {"state_key": key, "images": [image("wave")]}
        )
        assert status >= 500 and fault_used(), f"the response was lost: {status} {answer}"
        rooms = self.a.own_rooms()
        same(len(rooms), 3, "pack rooms after a lost response")
        (third,) = set(rooms) - {self.own, self.second}
        pack = until("the lost room has synced", lambda: self.alice.listed(third, key))
        same(pack["enabled"], False, "a pack whose create was cut short")
        made = self.alice.create(key)
        same((made["room_id"], made["enabled"]), (third, True), "the retry")
        same(self.alice.create()["room_id"], third, "the next pack's room")
        same(len(self.a.own_rooms()), 3, "pack rooms after the retry")
        self.own = third

    def departed_own_room(self):
        """Synapse still shows a departed user the packs of the room they left."""
        self.a.ok("POST", f"/rooms/{quote(self.own)}/leave", {})
        made = self.alice.create()
        assert made["room_id"] != self.own, "a new pack went to a room the user left"
        self.own = made["room_id"]

    def delete(self):
        key = new_key()
        self.alice.create(key, room_id=self.room, enabled=True)
        until("the pack has synced", lambda: self.alice.listed(self.room, key))
        path = f"/rooms/{quote(self.room)}/image-packs?state_key={key}"
        for _ in range(2):
            self.alice.ok("DELETE", path)
            same(self.a.state(self.room, STABLE, key), {}, "a deleted pack")
            assert key not in self.a.data(ENABLED)["rooms"].get(self.room, {}), "still enabled"
        # The SDK has no event for an empty pack, so this is axon's own sync.
        for axon in (self.alice, self.bob):
            until("the deletion has synced", lambda a=axon: not a.listed(self.room, key))

    def delete_both_forms(self):
        """Bob may change stable packs here, and not legacy ones."""
        key = new_key()
        pack = {"images": {"old": {"url": "mxc://localhost/old"}}}
        for kind in (STABLE, LEGACY):
            self.a.put_state(self.room, kind, key, pack)
        levels = self.a.state(self.room, "m.room.power_levels")
        limited = {**levels, "events": {**levels.get("events", {}), LEGACY: 100}}
        self.a.put_state(self.room, "m.room.power_levels", "", limited)
        path = f"/rooms/{quote(self.room)}/image-packs?state_key={key}"
        status, answer = self.bob.call("DELETE", path)
        same(status, 403, f"deleting only one of two forms: {answer}")
        for kind in (STABLE, LEGACY):
            same(self.a.state(self.room, kind, key), pack, f"{kind} after the refusal")
        self.alice.ok("DELETE", path)
        for kind in (STABLE, LEGACY):
            same(self.a.state(self.room, kind, key), {}, f"{kind} after the deletion")
        self.a.put_state(self.room, "m.room.power_levels", "", levels)

    def enabled_limit(self):
        """A full list refuses a new pack before it is written."""
        path = f"/user/{quote(self.a.user)}/account_data/{ENABLED}"
        before = self.a.data(ENABLED)
        full = {"rooms": {"!gone:localhost": {str(n): {} for n in range(256)}}}
        self.a.ok("PUT", path, full)
        rooms, key = self.a.own_rooms(), new_key()
        body = {"state_key": key, "images": [image("wave")]}
        for request in (body, {**body, "room_id": self.room, "enabled": True}):
            status, answer = self.alice.call("POST", "/image-packs", request)
            same(status, 400, f"a pack past the limit: {answer}")
        same(self.a.own_rooms(), rooms, "pack rooms after the refusal")
        for room in (self.own, self.room):
            same(self.a.state(room, STABLE, key), None, "a refused pack")
        self.a.ok("PUT", path, before)
        self.alice.create(key)

    def interrupted_create(self, state):
        """Leaves the create waiting between its two writes, for the caller to
        stop axon."""
        arm(method="PUT", path=f"/account_data/{ENABLED}", do="hold")
        state["key"] = key = new_key()
        threading.Thread(
            target=lambda: self.alice.call(
                "POST", "/image-packs", {"state_key": key, "images": [image("wave")]}
            ),
            daemon=True,
        ).start()
        until("the create is between its writes", fault_used)
        assert self.a.state(self.own, STABLE, key), "the pack is written first"
        state["own"] = self.own

    def resumed_create(self, state):
        own, key = state["own"], state["key"]
        pack = until("the pack has synced", lambda: self.alice.listed(own, key))
        same(pack["enabled"], False, "a pack whose create was interrupted")
        made = self.alice.create(key)
        same((made["room_id"], made["enabled"]), (own, True), "the retry")
        same(made["event_id"], None, "the retry writes no second pack")
        same(self.alice.listed(own, key)["enabled"], True, "the pack afterwards")


def main():
    mode, path = sys.argv[1], sys.argv[2]
    if mode == "proxy":
        return proxy(path, sys.argv[3])
    with open(path, encoding="utf-8") as file:
        state = json.load(file)
    test = Scenarios(state)
    if mode == "before":
        names = (
            "shared_room upload concurrent_edits legacy_pack retried_create "
            "read_after_enabling image_limit own_packs shared_own_room "
            "lost_create_response departed_own_room delete delete_both_forms enabled_limit"
        ).split()
        steps = [(name, getattr(test, name)) for name in names]
        steps.append(("interrupted_create", lambda: test.interrupted_create(state)))
    else:
        steps = [("resumed_create", lambda: test.resumed_create(state))]
    for name, step in steps:
        started = time.time()
        step()
        print(f"    ok  {name.replace('_', ' ')} ({time.time() - started:.1f}s)", flush=True)
    with open(path, "w", encoding="utf-8") as file:
        json.dump(state, file)
    return None


if __name__ == "__main__":
    main()
