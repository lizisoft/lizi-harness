"""Offline integration checks for model discovery and native Responses transport.

Usage: python -I -B -X utf8 scripts/verify-models-v2.py --bin dist/lizi.exe
All model replies, credentials, data, and workspaces are synthetic and local.
"""

import argparse
import json
import os
import socket
import subprocess
import tempfile
import time
from collections import deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread
from urllib.error import URLError
from urllib.request import Request, ProxyHandler, build_opener


KEY = "synthetic-placeholder"
MODEL = "gpt-6.2-sol"
MARKER = "native-responses-read-only-fixture"
REASONING = {"type": "reasoning", "id": "rs_fixture", "encrypted_content": "opaque-fixture",
             "summary": [{"type": "summary_text", "text": "Read evidence."}]}


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


def function(call_id, path):
    return {"type": "function_call", "id": f"fc_{call_id}", "call_id": call_id,
            "name": "read_file", "arguments": json.dumps({"path": path}), "status": "completed"}


def response(*items):
    return {"id": "resp_fixture", "status": "completed", "output": list(items),
            "usage": {"input_tokens": 500, "output_tokens": 99,
                      "input_tokens_details": {"cached_tokens": 200},
                      "output_tokens_details": {"reasoning_tokens": 20}}}


def message(text):
    return {"type": "message", "role": "assistant", "id": "msg_fixture", "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]}


def sse(*events):
    return "".join(f"data: {json.dumps(event)}\n\n" for event in events).encode("utf-8")


def json_bytes(value):
    return json.dumps(value).encode("utf-8")


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def reply(self, status, mime, payload):
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def check_key(self):
        require(self.headers.get("Authorization") == f"Bearer {KEY}", "unexpected fixture credential")

    def do_GET(self):
        try:
            self.check_key()
            require(self.path in ("/v1/models", f"/v1/models/{MODEL}"), f"unexpected discovery route {self.path}")
            details = {"id": MODEL, "context_window": 200_000, "max_output_tokens": 80_000,
                       "capabilities": {"tools": True, "parallel_tools": True, "vision": True,
                                        "reasoning_levels": ["none", "high", "max"]}}
            if self.path == "/v1/models":
                self.server.get_count += 1
                self.reply(200, "application/json", json_bytes({"data": [details, {"id": "metadata-absent"}]}))
            else:
                self.server.detail_count += 1
                self.reply(200, "application/json", json_bytes(details))
        except AssertionError as exc:
            self.server.errors.append(str(exc))
            self.reply(400, "application/json", json_bytes({"error": "invalid fixture request"}))

    def do_POST(self):
        try:
            self.check_key()
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            self.server.requests.append((self.path, body))
            require(self.server.replies, f"unexpected model request {self.path}")
            expected_path, status, mime, payload = self.server.replies.popleft()
            require(self.path == expected_path, f"expected {expected_path}; got {self.path}")
            self.reply(status, mime, payload)
        except (AssertionError, ValueError, TypeError, KeyError) as exc:
            self.server.errors.append(str(exc))
            self.reply(400, "application/json", json_bytes({"error": "invalid fixture request"}))


def isolated_env(root):
    home = root / "home"
    tmp = root / "temp"
    home.mkdir()
    tmp.mkdir()
    system = {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "SYSTEMDRIVE", "LANG", "LC_ALL"}
    env = {k: v for k, v in os.environ.items() if k.upper() in system}
    env.update({key: str(home) for key in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME", "XDG_DATA_HOME")})
    env.update({key: str(tmp) for key in ("TEMP", "TMP", "TMPDIR")})
    env["NO_PROXY"] = "127.0.0.1,localhost"
    return env


def cli(binary, workspace, env, base, *, succeed=True, discover=False):
    options = ["--discover-limits", "--reasoning-effort", "high"] if discover else []
    result = subprocess.run([str(binary), "--workspace", str(workspace), "run", "Read the fixture and report the result.",
                             "--provider", "openai_responses", "--model", MODEL, "--api-base", base,
                             "--api-key", KEY, "--mode", "plan", "--repo-map", "off", *options],
                            cwd=workspace, env=env, capture_output=True, encoding="utf-8", errors="replace",
                            stdin=subprocess.DEVNULL, timeout=30)
    require((result.returncode == 0) == succeed, f"CLI exit {result.returncode}\n{result.stdout[-2000:]}\n{result.stderr[-2000:]}")
    return result


def check_cli_native(binary, root, env, model, model_base):
    workspace = root / "native"
    workspace.mkdir()
    (workspace / "read-a.txt").write_text(MARKER + " A", encoding="utf-8")
    (workspace / "read-b.txt").write_text(MARKER + " B", encoding="utf-8")
    (workspace / ".lizi").mkdir()
    (workspace / ".lizi" / "config.json").write_text(json.dumps({"active_profile_id": "fixture", "profiles": [],
        "reasoning_effort": "high", "max_steps": 8, "execution_mode": "plan", "repo_map_enabled": False}), encoding="utf-8")
    first = function("call_a", "read-a.txt")
    second = function("call_b", "read-b.txt")
    model.replies.extend([
        ("/v1/responses", 200, "text/event-stream", sse(
            {"type": "response.reasoning_summary_text.delta", "delta": "Read evidence."},
            {"type": "response.output_item.added", "item": first},
            {"type": "response.function_call_arguments.delta", "delta": "{\"path\":"},
            {"type": "response.completed", "response": response(REASONING, first, second)})),
        ("/v1/responses", 200, "text/event-stream", sse(
            {"type": "response.output_text.delta", "delta": "Read "},
            {"type": "response.output_text.delta", "delta": "both fixtures."},
            {"type": "response.completed", "response": response(message("Read both fixtures."))})),
    ])
    cli(binary, workspace, env, model_base, discover=True)
    require(not model.errors and not model.replies and len(model.requests) == 2, f"unexpected fixture calls: {model.errors}")
    initial = model.requests[0][1]
    require(initial.get("store") is False and initial.get("stream") is True, "stateless streamed Responses request missing")
    require(initial.get("reasoning", {}).get("effort") == "high", "configured reasoning was not sent")
    require(initial.get("max_output_tokens") == 80_000 and initial.get("parallel_tool_calls") is True
            and model.detail_count == 1, "discovered capability values were not used on the native request")
    require(any(t.get("name") == "read_file" and t.get("type") == "function" for t in initial["tools"]), "native function schema missing")
    followup = model.requests[1][1]["input"]
    require(REASONING in followup and first in followup and second in followup, "native output items were not replayed")
    outputs = [item for item in followup if item.get("type") == "function_call_output"]
    require({item["call_id"] for item in outputs} == {"call_a", "call_b"}, "tool results not matched to their native call IDs")
    require(all(MARKER in item["output"] for item in outputs), "actual local read results were not returned")
    traces = list((workspace / ".lizi" / "sessions").glob("*/trace.jsonl"))
    require(len(traces) == 1, "expected one recorded session")
    events = [json.loads(line)["kind"] for line in traces[0].read_text(encoding="utf-8").splitlines()]
    completions = [event for event in events if event["type"] == "llm_response"]
    require(len(completions) == 2, "expected two model response receipts")
    for event in completions:
        require(event["usage"]["raw_input_tokens"] == 500 and event["usage"]["input_tokens"] == 300
                and event["usage"]["cache_read_tokens"] == 200 and event["usage"]["output_tokens"] == 99,
                "native usage accounting differs from fixture")
    require(completions[-1]["content"] == "Read both fixtures.", "streaming response text was not assembled")
    print("PASS native Responses tool rounds, reasoning replay, streaming and usage")


def check_strict_endpoint(binary, root, env, model, model_base):
    model.requests.clear()
    workspace = root / "strict"
    workspace.mkdir()
    model.replies.append(("/v1/responses", 405, "text/plain", b"Endpoint unsupported"))
    cli(binary, workspace, env, model_base, succeed=False)
    require(not model.errors and not model.replies and len(model.requests) == 1, "strict Responses retried a different transport")
    print("PASS explicitly selected Responses endpoint fails without implicit Chat fallback")


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def check_discovery(binary, root, env, model, model_base):
    workspace = root / "discovery"
    workspace.mkdir()
    port = free_port()
    base = f"http://127.0.0.1:{port}"
    process = subprocess.Popen([str(binary), "--workspace", str(workspace), "ui", "--port", str(port)],
                               cwd=workspace, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                               creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
    opener = build_opener(ProxyHandler({}))
    try:
        deadline = time.monotonic() + 10
        while True:
            try:
                with opener.open(base + "/api/health", timeout=2):
                    break
            except URLError:
                require(process.poll() is None and time.monotonic() < deadline, "local Studio did not start")
                time.sleep(0.1)
        request = Request(base + "/api/config/models", method="POST", headers={"Content-Type":"application/json"},
                          data=json_bytes({"provider":"openai_responses", "api_base":model_base, "api_key":KEY}))
        with opener.open(request, timeout=10) as reply:
            body = json.load(reply)
        require(body["ok"] and set(body["models"]) == {MODEL, "metadata-absent"}, "model list mismatch")
        caps = body["capabilities"][MODEL]
        require(caps["provenance"] == "provider_metadata" and caps["api"] == "responses"
                and caps["context_window"] == 200_000 and caps["max_output_tokens"] == 80_000
                and caps["tools"] is True and caps["vision"] is True and caps["parallel_tools"] is True
                and caps["reasoning_levels"] == ["off", "high", "max"], "provider capabilities did not survive discovery")
        require("metadata-absent" not in body["capabilities"] and model.get_count == 1 and not model.errors,
                "missing capability metadata was guessed or discovery was repeated")
        print("PASS provider-declared capability discovery and unknown metadata")
    finally:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", required=True, type=Path)
    args = parser.parse_args()
    binary = args.bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-models-v2-") as temporary, ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as model:
        root = Path(temporary)
        env = isolated_env(root)
        model.errors, model.requests, model.replies, model.get_count, model.detail_count = [], [], deque(), 0, 0
        thread = Thread(target=model.serve_forever, daemon=True)
        thread.start()
        try:
            base = f"http://127.0.0.1:{model.server_port}/v1"
            check_cli_native(binary, root, env, model, base)
            check_strict_endpoint(binary, root, env, model, base)
            check_discovery(binary, root, env, model, base)
        finally:
            model.shutdown()
            thread.join(timeout=5)
    print("Model v2 offline integration passed")


if __name__ == "__main__":
    main()
