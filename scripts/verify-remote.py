#!/usr/bin/env python3
"""Verify the remote relay and optionally the complete isolated Studio flow."""
import argparse
import json
import os
from pathlib import Path
import runpy
import sqlite3
import subprocess
import sys
import tempfile
import time
from urllib.error import HTTPError
from urllib.request import Request, build_opener, ProxyHandler

ROOT = Path(__file__).resolve().parents[1]
R = runpy.run_path(str(ROOT / "clients/remote/relay.py"))
Studio = runpy.run_path(str(ROOT / "scripts/verify-channels.py"))["Studio"]
BINDING = "fixture-pair"
SECRET = "synthetic-test-remote-secret-no-real-credentials"


def require(predicate, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.2)
    raise AssertionError("fixture state did not converge")


def relay_unit(path):
    db = R["connect"](path)
    try:
        R["require_pair"](db, BINDING, SECRET)
        event = R["enqueue"](db, "message", "fixture")
        db.commit()
        request = {"nonce": "nonce1", "timestamp_ms": R["now_ms"](), "statuses": []}
        raw = R["encode"](request)
        signature = R["sign"](SECRET, "remote-request:" + BINDING, raw)
        assert signature != R["sign"](SECRET, "remote-response:" + BINDING + ":nonce1", raw)
        assert signature != R["sign"](SECRET, "remote-request:" + BINDING, raw + b"x")
        response = R["sync"](db, request)
        assert response["events"][0]["id"] == event
        try:
            R["sync"](db, request)
        except sqlite3.IntegrityError:
            pass
        else:
            raise AssertionError("duplicate nonce accepted")
        status = {"id": event, "status": "received", "run_id": None, "uncertain": False,
                  "result": None, "reply": "fixture reply"}
        response = R["sync"](db, {"nonce": "nonce2", "timestamp_ms": R["now_ms"](), "statuses": [status]})
        assert response["events"] == [] and response["acknowledged_replies"] == [event]
        assert R["records"](db)[0]["status"]["reply"] == "fixture reply"
        rejected = {"update_id": 101, "message": {"chat": {"type": "group", "id": 7},
                    "from": {"id": 7}, "text": "/task"}}
        assert R["telegram_command"](db, rejected, 7) is None
        allowed = {"update_id": 102, "message": {"chat": {"type": "private", "id": 7},
                   "from": {"id": 7}, "text": "/task"}}
        assert R["telegram_command"](db, allowed, 7).endswith("tg_102")
        assert R["telegram_command"](db, allowed, 7) is None
        assert len(R["records"](db)) == 2
        assert db.execute("SELECT status FROM telegram_receipts WHERE update_id=102").fetchone()[0] == "pending"
        try:
            R["require_pair"](db, "different-id", SECRET)
        except ValueError:
            pass
        else:
            raise AssertionError("reused old mailbox with different pairing")
    finally:
        db.close()
    print("PASS: durable relay, signed context, nonce deduplication, private-chat ACL and update deduplication")


def relay_http(directory):
    env = {"PATH": os.environ.get("PATH", ""), "SYSTEMROOT": os.environ.get("SYSTEMROOT", ""),
           "LIZI_REMOTE_BINDING": BINDING, "LIZI_REMOTE_SECRET": SECRET}
    mailbox = directory / "http.sqlite"
    process = subprocess.Popen([sys.executable, "-I", "-B", str(ROOT / "clients/remote/relay.py"),
                                "--db", str(mailbox), "serve", "--port", "0"],
                               env=env, cwd=directory, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    db = None
    try:
        url = process.stdout.readline().strip().split(" ")[-1]
        assert url.startswith("http://127.0.0.1:") and url.endswith("/v1/sync")
        db = R["connect"](mailbox)
        with db:
            event = R["enqueue"](db, "task", "")
        request = {"nonce": "signed_fixture", "timestamp_ms": R["now_ms"](), "statuses": []}
        body = R["encode"](request)
        opener = build_opener(ProxyHandler({}))
        def send(signature):
            return opener.open(Request(url, method="POST", data=body, headers={
                "x-lizi-binding": BINDING, "x-lizi-signature": signature}), timeout=5)
        try:
            send("abc")
        except HTTPError as error:
            assert error.code == 401
        else:
            raise AssertionError("invalid signature accepted")
        signature = R["sign"](SECRET, "remote-request:" + BINDING, body)
        with send(signature) as response:
            answer = response.read()
            assert response.headers["x-lizi-signature"] == R["sign"](
                SECRET, "remote-response:" + BINDING + ":" + request["nonce"], answer)
        assert json.loads(answer)["events"][0]["id"] == event
        try:
            send(signature)
        except HTTPError as error:
            assert error.code == 400
        else:
            raise AssertionError("replayed signed request accepted")
    finally:
        if db:
            db.close()
        process.terminate()
        process.wait(timeout=10)
    print("PASS: HTTP relay on loopback, bad HMAC rejected, signed response and replay rejection")


def integration(executable, directory, fixed_only=False):
    workspace = directory / "studio"
    workspace.mkdir()
    mailbox = directory / "relay.sqlite"
    system = {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "SYSTEMDRIVE", "LANG"}
    env = {key: value for key, value in os.environ.items() if key.upper() in system}
    env.update({"LIZI_REMOTE_BINDING": BINDING, "LIZI_REMOTE_SECRET": SECRET})
    process = subprocess.Popen([sys.executable, "-I", "-B", str(ROOT / "clients/remote/relay.py"),
                                "--db", str(mailbox), "serve", "--port", "0"], env=env,
                               cwd=directory, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    studio = Studio(executable, workspace)
    db = None
    try:
        url = process.stdout.readline().strip().split(" ")[-1]
        assert url.startswith("http://127.0.0.1:") and url.endswith("/v1/sync"), url
        opener = build_opener(ProxyHandler({}))
        # Wrong HMAC must be rejected before parsing the body.
        req = Request(url, data=b"{}", method="POST", headers={
            "x-lizi-binding": BINDING, "x-lizi-signature": "sha256=" + "0" * 64})
        try:
            opener.open(req, timeout=3)
        except HTTPError as error:
            assert error.code == 401
        else:
            raise AssertionError("relay accepted invalid signature")
        db = R["connect"](mailbox)
        studio.start()
        assert studio.http("/api/remote")["binding"] is None
        job = studio.http("/api/jobs", "POST", {
            "name": "remote mock fixture", "prompt": "report test", "profile_id": "mock", "model": "demo-mock",
            "schedule": {"type": "interval", "seconds": 3600}
        }, expected=201)["job"]
        config = {"id": BINDING, "url": url, "secret": SECRET, "job_id": job["id"],
                  "enabled": True, "share_results": False}
        studio.http("/api/remote", "POST", {**config, "url": "http://192.168.1.1/v1/sync"}, expected=400)
        studio.http("/api/remote", "POST", config)
        view = studio.http("/api/remote")
        assert SECRET not in json.dumps(view)
        require(lambda: studio.http("/api/remote")["last_sync_at"])
        studio.stop()
        with db:
            event = R["enqueue"](db, "task", "only a note, not a new prompt")
            msg = R["enqueue"](db, "message", "hello to the local user")
            disabled = None if fixed_only else R["enqueue"](db, "request", "request not yet allowed")
        studio.start()
        def lookup(event_id):
            row = db.execute("SELECT status FROM events WHERE id=?", (event_id,)).fetchone()
            return json.loads(row["status"]) if row and row["status"] else None
        status = require(lambda: (found if (found := lookup(event)) and found["status"] == "succeeded" else None))
        assert status["result"] is None
        require(lambda: lookup(msg))
        if not fixed_only:
            require(lambda: (v := lookup(disabled)) and v["status"] == "requests_disabled")
        assert len(studio.http("/api/jobs/" + job["id"])["job"]["runs"]) == 1
        # An explicit result sharing change affects the next snapshot.
        share = {**config, "secret": None, "share_results": True}
        if not fixed_only:
            share["allow_requests"] = True
        studio.http("/api/remote", "POST", share)
        require(lambda: lookup(event)["result"] is not None)
        expected_runs = 1
        if not fixed_only:
            with db:
                approved = R["enqueue"](db, "request", "approved supplement")
                rejected = R["enqueue"](db, "request", "rejected supplement")
            require(lambda: (v := lookup(approved)) and v["status"] == "awaiting_approval")
            require(lambda: (v := lookup(rejected)) and v["status"] == "awaiting_approval")
            assert len(studio.http("/api/jobs/" + job["id"])["job"]["runs"]) == 1
            studio.http("/api/remote/review", "POST", {"event_id": rejected, "approve": False})
            studio.http("/api/remote/review", "POST", {"event_id": approved, "approve": True})
            studio.http("/api/remote/review", "POST", {"event_id": approved, "approve": True})
            require(lambda: (v := lookup(approved)) and v["status"] == "succeeded")
            require(lambda: (v := lookup(rejected)) and v["status"] == "user_rejected")
            runs = studio.http("/api/jobs/" + job["id"])["job"]["runs"]
            assert len(runs) == 2 and runs[-1]["remote_instruction"] == "approved supplement"
            expected_runs = 2
        studio.http("/api/remote/reply", "POST", {"event_id": msg, "text": "local response"})
        require(lambda: lookup(msg)["reply"] == "local response")
        def reply_acked():
            return any(r["event"]["id"] == msg and r["reply_delivered"] for r in studio.http("/api/remote")["records"])
        require(reply_acked)
        studio.stop()
        studio.start()
        assert len(studio.http("/api/jobs/" + job["id"])["job"]["runs"]) == expected_runs
        assert reply_acked()
        studio.http("/api/remote/revoke", "POST", {})
        studio.http("/api/remote", "POST", config, expected=400)
        with db:
            later = R["enqueue"](db, "task", "")
        time.sleep(6)
        assert lookup(later) is None
        assert len(studio.http("/api/jobs/" + job["id"])["job"]["runs"]) == expected_runs
        print("PASS: real Studio, offline relay, mock read-only job, result privacy, reply receipt, restart and revocation")
    finally:
        studio.stop()
        if db:
            db.close()
        process.terminate()
        process.wait(timeout=10)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path)
    parser.add_argument("--temp-root", type=Path)
    parser.add_argument("--fixed-only", action="store_true", help="Check only fixed tasks in an intermediate binary")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="lizi-remote-verify-", dir=args.temp_root) as root:
        directory = Path(root)
        relay_unit(directory / "unit.sqlite")
        relay_http(directory)
        if args.bin:
            integration(args.bin.resolve(strict=True), directory, args.fixed_only)


if __name__ == "__main__":
    main()
