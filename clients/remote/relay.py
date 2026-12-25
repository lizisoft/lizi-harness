#!/usr/bin/env python3
"""Self-hosted, single-pair Lizi relay. Python 3.10+, standard library only."""
import argparse
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import secrets
import sqlite3
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MAX_BODY = 4 * 1024 * 1024
MAX_EVENTS = 128
WINDOW = 5 * 60 * 1000
TTL = 7 * 24 * 60 * 60 * 1000
ID = re.compile(r"[A-Za-z0-9_-]{1,128}\Z")


def now_ms():
    return time.time_ns() // 1_000_000


def encode(obj):
    return json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def sign(secret, context, body):
    return "sha256=" + hmac.new(secret.encode(), context.encode() + b"\n" + body, hashlib.sha256).hexdigest()


def pair():
    return "pair_" + secrets.token_hex(16), secrets.token_urlsafe(48)


def connect(path):
    # Restrict newly created mailbox files without changing the global umask
    # from HTTP handler threads. The operator supplies a private directory.
    try:
        descriptor = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    except FileExistsError:
        pass
    else:
        os.close(descriptor)
    db = sqlite3.connect(path, timeout=10)
    db.row_factory = sqlite3.Row
    db.executescript("""
        CREATE TABLE IF NOT EXISTS config (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS events (
            id TEXT PRIMARY KEY, kind TEXT NOT NULL, text TEXT NOT NULL,
            created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, status TEXT
        );
        CREATE TABLE IF NOT EXISTS nonces (id TEXT PRIMARY KEY, timestamp INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS telegram_receipts (
            update_id INTEGER PRIMARY KEY, status TEXT NOT NULL
        );
    """)
    return db


def get(db, key, default=None):
    result = db.execute("SELECT value FROM config WHERE key=?", (key,)).fetchone()
    return result["value"] if result else default


def put(db, key, value):
    db.execute("INSERT INTO config(key,value) VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
               (key, str(value)))


def require_pair(db, binding, secret):
    identity = hashlib.sha256((binding + "\n" + secret).encode()).hexdigest()
    with db:
        previous = get(db, "identity")
        if previous is None:
            put(db, "identity", identity)
        elif previous != identity:
            raise ValueError("此数据库已属于原配对。更换配对须新建数据库。")


def enqueue(db, kind, text, event_id=None, ttl=TTL):
    if kind not in ("task", "request", "message") or len(text) > 2000 or (kind != "task" and not text.strip()):
        raise ValueError("消息须为 1 至 2000 个字符")
    event_id = event_id or ("event_" + secrets.token_hex(16))
    timestamp = now_ms()
    existing = db.execute("SELECT kind,text FROM events WHERE id=?", (event_id,)).fetchone()
    if existing:
        if existing["kind"] != kind or existing["text"] != text:
            raise ValueError("事件号已存在")
        return event_id
    if db.execute("SELECT count(*) FROM events").fetchone()[0] >= MAX_EVENTS:
        raise ValueError("此配对收件箱已达到保留上限")
    db.execute("INSERT INTO events VALUES (?,?,?,?,?,NULL)", (event_id, kind, text, timestamp, timestamp + ttl))
    return event_id


def records(db):
    return [{**dict(row), "status": json.loads(row["status"]) if row["status"] else None}
            for row in db.execute("SELECT * FROM events ORDER BY created_at DESC")]


def sync(db, request):
    nonce, timestamp, statuses = request["nonce"], request["timestamp_ms"], request["statuses"]
    if not isinstance(nonce, str) or not ID.fullmatch(nonce) or type(timestamp) is not int or abs(now_ms() - timestamp) > WINDOW:
        raise ValueError("invalid request")
    if not isinstance(statuses, list) or len(statuses) > MAX_EVENTS:
        raise ValueError("invalid statuses")
    with db:
        db.execute("DELETE FROM nonces WHERE timestamp < ?", (now_ms() - 2 * WINDOW,))
        previous_poll = int(get(db, "last_poll_timestamp", "0"))
        if timestamp < previous_poll:
            raise ValueError("stale snapshot")
        db.execute("INSERT INTO nonces VALUES (?,?)", (nonce, timestamp))
        put(db, "last_poll_timestamp", timestamp)
        for status in statuses:
            if set(status) != {"id", "status", "run_id", "uncertain", "result", "reply"}:
                raise ValueError("invalid status fields")
            if not isinstance(status["id"], str) or not ID.fullmatch(status["id"]):
                raise ValueError("invalid event id")
            if status["status"] not in ("received", "queued", "running", "succeeded", "failed",
                                        "interrupted", "cancelled", "unknown", "expired", "task_rejected",
                                        "awaiting_approval", "user_rejected", "requests_disabled"):
                raise ValueError("invalid status")
            for key in ("result", "reply"):
                value = status[key]
                if value is not None and (not isinstance(value, str) or len(value) > 2000):
                    raise ValueError("invalid content")
            if type(status["uncertain"]) is not bool or (status["run_id"] is not None and
                    (not isinstance(status["run_id"], str) or not ID.fullmatch(status["run_id"]))):
                raise ValueError("invalid run")
            changed = db.execute("UPDATE events SET status=? WHERE id=?",
                                 (encode(status).decode(), status["id"]))
            if changed.rowcount != 1:
                raise ValueError("unknown event")
        events = [dict(row) for row in db.execute(
            "SELECT id,kind,text,created_at,expires_at FROM events WHERE status IS NULL ORDER BY created_at,id LIMIT 16")]
        acknowledged = [row["id"] for row in db.execute("SELECT id,status FROM events WHERE status IS NOT NULL")
                        if json.loads(row["status"]).get("reply") is not None]
    return {"nonce": nonce, "timestamp_ms": now_ms(), "events": events, "acknowledged_replies": acknowledged}


def serve(path, binding, secret, port):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass  # No request bodies, credentials or network error internals in logs.

        def do_POST(self):
            self.connection.settimeout(15)
            try:
                if self.path != "/v1/sync" or self.headers.get("x-lizi-binding") != binding:
                    self.send_error(404)
                    return
                size = int(self.headers.get("content-length", "0"))
                if not 1 <= size <= MAX_BODY:
                    self.send_error(413)
                    return
                body = self.rfile.read(size)
                expected = sign(secret, "remote-request:" + binding, body)
                if not hmac.compare_digest(expected, self.headers.get("x-lizi-signature", "")):
                    self.send_error(401)
                    return
                request = json.loads(body)
                if set(request) != {"nonce", "timestamp_ms", "statuses"}:
                    raise ValueError("invalid request")
                db = connect(path)
                try:
                    result = sync(db, request)
                finally:
                    db.close()
                answer = encode(result)
                signature = sign(secret, "remote-response:" + binding + ":" + request["nonce"], answer)
                self.send_response(200)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(answer)))
                self.send_header("x-lizi-signature", signature)
                self.end_headers()
                self.wfile.write(answer)
            except (ValueError, sqlite3.IntegrityError, TypeError, KeyError, UnicodeError):
                self.send_error(400)
            except (OSError, sqlite3.Error):
                self.send_error(503)
    # Loopback always; external HTTPS termination is an explicit operator action.
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    print(f"Lizi relay listening at http://127.0.0.1:{server.server_port}/v1/sync", flush=True)
    server.serve_forever()


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def telegram_api(token, method, params):
    if not re.fullmatch(r"[0-9]+:[A-Za-z0-9_-]+", token):
        raise ValueError("Telegram token 格式无效")
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    req = urllib.request.Request("https://api.telegram.org/bot" + token + "/" + method,
                                 data=encode(params), headers={"Content-Type": "application/json"})
    with opener.open(req, timeout=40) as response:
        payload = json.loads(response.read(MAX_BODY + 1))
    if payload.get("ok") is not True:
        raise ValueError("Telegram API rejected request")
    return payload["result"]


def telegram_command(db, update, chat_id):
    """Only configured private chat; atomically record offset and send intent."""
    update_id = update["update_id"]
    msg = update.get("message", {})
    sender = msg.get("from", {})
    chat = msg.get("chat", {})
    permitted = chat.get("type") == "private" and chat.get("id") == chat_id and sender.get("id") == chat_id
    text = msg.get("text", "")
    response = None
    with db:
        if db.execute("SELECT 1 FROM telegram_receipts WHERE update_id=?", (update_id,)).fetchone():
            put(db, "telegram_offset", max(int(get(db, "telegram_offset", "0")), update_id + 1))
            return None
        if permitted and isinstance(text, str):
            command, _, argument = text.partition(" ")
            try:
                if command == "/task":
                    response = "已登记：" + enqueue(db, "task", "", "tg_" + str(update_id))
                elif command == "/message":
                    response = "已登记：" + enqueue(db, "message", argument, "tg_" + str(update_id))
                elif command == "/request":
                    response = "已登记，等待本机审核：" + enqueue(db, "request", argument, "tg_" + str(update_id))
                elif command == "/status":
                    record = db.execute("SELECT status FROM events WHERE id=?", (argument.strip(),)).fetchone()
                    response = "未找到事件" if record is None else (record["status"] or "等待栗子接收")
                elif command == "/inbox":
                    response = "\n".join(r["id"] + " " + (r["status"]["status"] if r["status"] else "待接收")
                                         for r in records(db)[:20]) or "暂无记录"
                else:
                    response = "/task 触发预设任务\n/request 补充要求（待本机审核）\n/message 内容\n/status 事件编号\n/inbox 最近事件"
            except ValueError as error:
                response = str(error)
        put(db, "telegram_offset", max(int(get(db, "telegram_offset", "0")), update_id + 1))
        db.execute("INSERT INTO telegram_receipts VALUES (?,?)",
                   (update_id, "pending" if response else "ignored"))
    return response


def telegram_loop(path, token, chat_id):
    db = connect(path)
    try:
        with db:
            previous_chat = get(db, "telegram_chat")
            if previous_chat is not None and int(previous_chat) != chat_id:
                raise ValueError("更换 Telegram 私聊账号须使用新配对数据库")
            put(db, "telegram_chat", chat_id)
            db.execute("UPDATE telegram_receipts SET status='unknown' WHERE status='pending'")
        while True:
            try:
                updates = telegram_api(token, "getUpdates", {
                    "offset": int(get(db, "telegram_offset", "0")), "timeout": 25,
                    "limit": 20, "allowed_updates": ["message"]})
            except (OSError, ValueError):
                print("Telegram polling unavailable", flush=True)
                time.sleep(5)
                continue
            for update in updates:
                response = telegram_command(db, update, chat_id)
                if not response:
                    continue
                outcome = "unknown"
                try:
                    telegram_api(token, "sendMessage", {"chat_id": chat_id, "text": response[:4000]})
                    outcome = "delivered"
                except urllib.error.HTTPError as error:
                    outcome = "failed" if 400 <= error.code < 500 else "unknown"
                except (OSError, ValueError):
                    pass
                with db:
                    db.execute("UPDATE telegram_receipts SET status=? WHERE update_id=?",
                               (outcome, update["update_id"]))
    finally:
        db.close()


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser()
    parser.add_argument("--db", type=Path, help="Private SQLite mailbox file")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("pair", help="Generate a fresh pairing ID and secret locally")
    server = sub.add_parser("serve")
    server.add_argument("--port", type=int, default=8765)
    task = sub.add_parser("task")
    task.add_argument("--note", default="")
    msg = sub.add_parser("message")
    msg.add_argument("text")
    request = sub.add_parser("request", help="Submit a local-approval-required task supplement")
    request.add_argument("text")
    sub.add_parser("list")
    sub.add_parser("telegram")
    ns = parser.parse_args()
    if ns.command == "pair":
        binding, secret = pair()
        print(json.dumps({"id": binding, "secret": secret}))
        return
    binding = os.environ.get("LIZI_REMOTE_BINDING", "")
    secret = os.environ.get("LIZI_REMOTE_SECRET", "")
    if not ns.db or not ID.fullmatch(binding) or not 32 <= len(secret.encode()) <= 512:
        parser.error("configure --db, LIZI_REMOTE_BINDING, LIZI_REMOTE_SECRET")
    db = connect(ns.db)
    try:
        require_pair(db, binding, secret)
        if ns.command == "task":
            with db:
                print(enqueue(db, "task", ns.note))
        elif ns.command in ("message", "request"):
            with db:
                print(enqueue(db, ns.command, ns.text))
        elif ns.command == "list":
            print(json.dumps(records(db), ensure_ascii=False, indent=2))
    finally:
        db.close()
    if ns.command == "serve":
        serve(ns.db, binding, secret, ns.port)
    elif ns.command == "telegram":
        token = os.environ.get("LIZI_TELEGRAM_TOKEN", "")
        chat = os.environ.get("LIZI_TELEGRAM_CHAT_ID", "")
        if not re.fullmatch(r"[0-9]+:[A-Za-z0-9_-]+", token) or not chat.isdigit() or int(chat) <= 0:
            parser.error("configure LIZI_TELEGRAM_TOKEN and an explicit private chat ID")
        telegram_loop(ns.db, token, int(chat))


if __name__ == "__main__":
    main()
