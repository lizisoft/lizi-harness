"""End-to-end channel checks using an isolated workspace and a loopback-only receiver."""

import argparse
import hashlib
import hmac
import json
import os
from pathlib import Path
import subprocess
import tempfile
from threading import Thread
import time
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.error import HTTPError
from urllib.request import build_opener, ProxyHandler, Request


SECRET = "synthetic-channel-secret-for-fixture-checks"


def sign(channel, raw):
    digest = hmac.new(SECRET.encode(), channel.encode() + b"\n" + raw, hashlib.sha256).hexdigest()
    return "sha256=" + digest


class Receiver(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_POST(self):
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        try:
            payload = json.loads(raw)
            assert hmac.compare_digest(self.headers["X-Lizi-Signature"], sign(payload["channel_id"], raw))
            assert SECRET.encode() not in raw and b"private-task-prompt" not in raw
            assert set(payload) == {"event_id", "delivery_id", "kind", "channel_id", "job_id", "run_id", "status", "timestamp_ms"}
            self.server.deliveries.append((self.path, payload))
            self.send_response(500 if self.path == "/unknown" else 200)
        except Exception as error:
            self.server.failures.append(type(error).__name__)
            self.send_response(400)
        self.end_headers()


class Studio:
    def __init__(self, binary, root):
        self.binary = binary
        self.root = root
        self.client = build_opener(ProxyHandler({}))
        self.process = None
        self.url = None
        # Do not inherit provider credentials, proxies or application data paths.
        system = {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "SYSTEMDRIVE", "LANG", "LC_ALL"}
        self.env = {key: value for key, value in os.environ.items() if key.upper() in system}
        home = root / "home"
        home.mkdir()
        for key in ("HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "TEMP", "TMP", "TMPDIR"):
            self.env[key] = str(home)
        self.env["NO_PROXY"] = "127.0.0.1,localhost"

    def start(self):
        self.log = (self.root / "studio.log").open("ab")
        self.process = subprocess.Popen(
            [str(self.binary), "--workspace", str(self.root), "ui", "--port", "0"],
            env=self.env, cwd=self.root, stdout=self.log, stderr=self.log, stdin=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise RuntimeError("isolated Studio exited")
            try:
                endpoint = json.loads((self.root / ".lizi" / "studio-endpoint.json").read_text(encoding="utf-8"))
                self.url = "http://127.0.0.1:" + str(endpoint["port"])
                health = self.http("/api/health", timeout=1)
                if health["instance_id"] == endpoint["instance_id"] and health["service"] == "lizi-studio":
                    return
            except (OSError, ValueError):
                pass
            time.sleep(0.1)
        raise RuntimeError("isolated Studio failed to launch")

    def stop(self):
        if self.process:
            if self.process.poll() is None:
                self.process.terminate()
                self.process.wait(timeout=10)
            self.process = None
        if getattr(self, "log", None):
            self.log.close()

    def http(self, path, method="GET", payload=None, *, raw=None, headers=None, expected=200, timeout=15):
        if raw is None and payload is not None:
            raw = json.dumps(payload).encode("utf-8")
        request = Request(self.url + path, data=raw, method=method,
                          headers={"Content-Type": "application/json", **(headers or {})})
        try:
            with self.client.open(request, timeout=timeout) as response:
                status, body = response.status, response.read()
        except HTTPError as error:
            status, body = error.code, error.read()
        assert status == expected, f"{method} {path}: expected HTTP {expected}, got {status} ({body[:500]!r})"
        return json.loads(body)

    def input(self, channel, payload, expected=200, signature=None):
        raw = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        return self.http(f"/api/channels/{channel}/trigger", "POST", raw=raw,
                         headers={"X-Lizi-Signature": signature or sign(channel, raw)}, expected=expected)


def config(name, webhook="", job=None, enabled=False):
    return {"name": name, "kind": "webhook", "webhook_url": webhook, "secret": SECRET,
            "trigger_job_id": job, "enabled": enabled}


def check(studio, receiver):
    endpoint = f"http://127.0.0.1:{receiver.server_port}"
    studio.start()
    channel = studio.http("/api/channels", "POST", config("fixture", endpoint + "/ok"))["channel"]
    channel_id = channel["id"]
    path = f"/api/channels/{channel_id}"
    listing = studio.http("/api/channels")
    assert SECRET not in json.dumps(listing) and endpoint not in json.dumps(listing)
    assert not channel["enabled"] and not channel["verified"]
    studio.http(path, "PUT", config("fixture", endpoint + "/ok", enabled=True), expected=400)
    studio.http("/api/channels", headers={"Origin": "https://untrusted.invalid"}, expected=403)
    studio.http("/api/channels", headers={"Host": "untrusted.invalid"}, expected=403)
    with ThreadPoolExecutor(max_workers=2) as executor:
        futures = [executor.submit(studio.http, path + "/test", "POST", {"request_id": "same-test"}) for _ in range(2)]
        results = [future.result()["receipt"] for future in futures]
    assert results[0]["id"] == results[1]["id"]
    assert len(receiver.deliveries) == 1
    assert studio.http(path + "/receipts")["receipts"][0]["status"] == "delivered"
    studio.http(path, "PUT", {"name": "fixture", "kind": "webhook", "enabled": True})

    unknown = studio.http("/api/channels", "POST", config("unknown", endpoint + "/unknown"))["channel"]["id"]
    unknown_path = f"/api/channels/{unknown}"
    first = studio.http(unknown_path + "/test", "POST", {"request_id": "uncertain-test"})["receipt"]
    assert first["status"] == "unknown"
    assert studio.http(unknown_path + "/test", "POST", {"request_id": "uncertain-test"})["receipt"]["id"] == first["id"]
    assert len(receiver.deliveries) == 2
    print("PASS redacted credentials, origin guard, confirmed test, concurrent idempotency and unknown receipt")

    job = studio.http("/api/jobs", "POST", {
        "name": "fixture-job", "prompt": "private-task-prompt", "profile_id": "mock", "model": "demo-mock",
        "schedule": {"type": "once", "at": int(time.time()) + 3600}, "notification_channel_ids": [channel_id],
    }, expected=201)["job"]
    incoming = studio.http("/api/channels", "POST", config("incoming", job=job["id"]))["channel"]["id"]
    timestamp = lambda: int(time.time() * 1000)
    verify = {"action": "verify", "event_id": "verify-event", "timestamp_ms": timestamp()}
    studio.input(incoming, verify, signature="sha256=invalid", expected=401)
    studio.input(incoming, {**verify, "timestamp_ms": timestamp() - 600_000}, expected=400)
    assert studio.input(incoming, verify)["receipt"]["status"] == "accepted"
    trigger = {"action": "trigger", "event_id": "task-event", "timestamp_ms": timestamp()}
    studio.input(incoming, trigger, expected=400)
    studio.http(f"/api/channels/{incoming}", "PUT", {"name": "incoming", "kind": "webhook", "enabled": True, "trigger_job_id": job["id"]})
    studio.input(incoming, {**trigger, "prompt": "reject arbitrary instructions"}, expected=400)
    accepted = studio.input(incoming, trigger)["receipt"]
    assert accepted["status"] == "accepted" and accepted["run_id"]
    assert studio.input(incoming, trigger)["receipt"]["run_id"] == accepted["run_id"]
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline and len(receiver.deliveries) < 3:
        time.sleep(0.1)
    assert len(receiver.deliveries) == 3, "task notification not delivered"
    notice = receiver.deliveries[-1][1]
    assert notice["kind"] == "notification" and notice["job_id"] == job["id"] and notice["run_id"] == accepted["run_id"]
    assert not receiver.failures
    assert len(studio.http(f"/api/jobs/{job['id']}")["job"]["runs"]) == 1
    print("PASS signed local-only trigger, expired and arbitrary payload rejection, durable task binding and notification")

    studio.stop()
    studio.start()
    assert studio.input(incoming, trigger)["receipt"]["run_id"] == accepted["run_id"]
    assert studio.http(unknown_path + "/test", "POST", {"request_id": "uncertain-test"})["receipt"]["status"] == "unknown"
    assert len(receiver.deliveries) == 3
    print("PASS restart preserves bindings, deduplicated task runs and unknown result without retry")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True, help="compiled lizi CLI executable (not the GUI launcher)")
    args = parser.parse_args()
    binary = args.bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-channel-check-") as temporary:
        receiver = ThreadingHTTPServer(("127.0.0.1", 0), Receiver)
        receiver.deliveries, receiver.failures = [], []
        Thread(target=receiver.serve_forever, daemon=True).start()
        studio = Studio(binary, Path(temporary))
        try:
            check(studio, receiver)
        finally:
            studio.stop()
            receiver.shutdown()
            receiver.server_close()
