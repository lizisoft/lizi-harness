"""Verify adaptive effort and unfinished-work review with Studio's actual HTTP client.

python -I -B -X utf8 scripts/verify-adaptive-effort.py --bin dist/lizi.exe
Only a synthetic loopback model, temporary files and placeholder credentials are used.
"""

import argparse
import json
import os
import runpy
import subprocess
import tempfile
import time
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread
from urllib.error import URLError


preview = runpy.run_path(str(Path(__file__).with_name("verify-preview.py")))
MockHandler, OfflineChecks = preview["MockHandler"], preview["OfflineChecks"]
require, send, tool = (preview[k] for k in ("require", "send", "tool_reply"))
write_json, free_port, stream_events = (preview[k] for k in ("write_json", "free_port", "stream_events"))


def get_json(base, path):
    with send(base, path) as response:
        return json.load(response)


def chat(base, model, replies, efforts, prompt, **fields):
    model.requests.clear()
    model.unexpected.clear()
    model.replies = deque(replies)
    with send(base, "/api/chat/stream", {"prompt": prompt, **fields}) as response:
        events = list(stream_events(response))
    meta = [body for event, body in events if event == "meta"]
    done = [body for event, body in events if event == "done"]
    require(len(meta) == 1 and meta[0]["model"] == "fixture" and meta[0]["mode"] == "ask",
            f"model or default permission changed: {meta}")
    require(len(done) == 1 and done[0]["ok"], f"turn did not complete normally: {done}")
    require(not model.replies and not model.unexpected, f"unexpected model calls: {model.unexpected}")
    require(all(request["model"] == "fixture" for request in model.requests), "recovery switched models")
    actual = [request.get("reasoning_effort") for request in model.requests]
    require(actual == efforts, f"wire effort sequence {actual}, expected {efforts}")
    trace = [body["kind"] for event, body in events if event == "trace"]
    return meta[0], trace


def check_unfinished_plan(base, model, original_effort, review_effort, **fields):
    goal = "Read both synthetic records"
    first = {"id": "first", "task": "Read first.txt", "status": "done", "evidence": "first.txt: first record"}
    second = {"id": "second", "task": "Read second.txt", "status": "pending"}
    finish = {**second, "status": "done", "evidence": "second.txt: second record"}
    replies = [
        tool("read-first", "read_file", path="first.txt"),
        tool("plan-open", "update_task_plan", goal=goal, steps=[first, second]),
        {"content": "Premature answer based only on the first record."},
        tool("read-second", "read_file", path="second.txt"),
        tool("plan-close", "update_task_plan", goal=goal, steps=[first, finish]),
        {"content": "Both fixture records were checked."},
    ]
    expected = [original_effort] * 3 + [review_effort, original_effort, original_effort]
    meta, trace = chat(base, model, replies, expected, "分析两个合成记录，完成检查后回答。", **fields)
    review = [event for event in trace if event["type"] == "task_review"]
    require([event["state"] for event in review] == ["reviewing", "resolved"],
            f"unfinished plan was not reviewed exactly once and resolved: {review}")
    require(review[0]["attempt"] == 1 and review[0]["reasoning_effort"] == review_effort
            and bool(review[0]["reasons"]), f"incomplete recovery receipt: {review[0]}")
    reads = [event["result"] for event in trace if event["type"] == "tool_call_completed"
             and event["result"]["tool_name"] == "read_file"]
    require(len(reads) == 2 and all(result["ok"] for result in reads)
            and "first record" in reads[0]["content"] and "second record" in reads[1]["content"],
            f"actual file evidence was not obtained: {reads}")
    session_id = meta["session_id"]
    history = get_json(base, f"/api/sessions/{session_id}/events")["events"]
    saved_review = [event["kind"] for event in history if event["kind"]["type"] == "task_review"]
    require(saved_review == review, "review receipt was not persisted as displayed")


def check(base, model):
    meta, trace = chat(base, model, [{"content": "Dependency injection explained."}], ["medium"],
                       "什么是依赖注入？")
    require(meta["task_kind"] == "standard" and not any(event["type"] == "task_review" for event in trace),
            "short project question forced complex effort or a review")
    print("PASS short project questions retain standard effort and a single model call", flush=True)

    check_unfinished_plan(base, model, "high", "max")
    print("PASS incomplete plan triggers one higher-effort request, then restores the original level", flush=True)
    check_unfinished_plan(base, model, "medium", "medium", model_preference="manual")
    check_unfinished_plan(base, model, "low", "low", reasoning_effort="low")
    print("PASS manual preference and explicit effort retain their levels during review", flush=True)

    config = get_json(base, "/api/config")["config"]
    require(config["execution_mode"] == "ask" and config["max_cost_usd"] == 1.0 and config["max_steps"] == 20,
            "adaptive review changed the configured permission or hard budget")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", required=True, type=Path)
    binary = parser.parse_args().bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-adaptive-effort-") as temporary, \
            ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model:
        model.requests, model.unexpected, model.replies, model.callback = [], [], deque(), None
        thread = Thread(target=model.serve_forever, daemon=True)
        thread.start()
        root = Path(temporary).resolve()
        fixture = OfflineChecks(binary, root, model, 30)
        project = fixture.workspace("project")
        (project / "first.txt").write_text("first record", encoding="utf-8")
        (project / "second.txt").write_text("second record", encoding="utf-8")
        (root / ".lizi").mkdir()
        write_json(root / ".lizi" / "config.json", {
            "active_profile_id": "fixture", "max_steps": 20, "max_cost_usd": 1.0,
            "reasoning_effort": "medium", "model_preference": "auto", "manual_autonomy": False,
            "execution_mode": "ask", "sandbox_mode": "local_guarded", "repo_map_enabled": False,
            "profiles": [{"id": "fixture", "model": "fixture", "api_key": "synthetic-placeholder",
                          "provider": "openai", "api_base": f"http://127.0.0.1:{model.server_port}/v1",
                          "label": "Synthetic fixture"}],
            "projects": [{"id": "project", "name": "Fixture project", "path": str(project)}],
            "active_project_id": "project",
            "model_policies": {"fixture": {"discovered": {
                "fixture": {"context_window": 200000, "tools": True,
                            "reasoning_levels": ["off", "low", "medium", "high", "max"]},
            }}},
        })
        port = free_port()
        base = f"http://127.0.0.1:{port}"
        process = subprocess.Popen([str(binary), "--workspace", str(root), "ui", "--port", str(port)],
                                   cwd=root, env=fixture.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                   creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
        try:
            deadline = time.monotonic() + 10
            while True:
                try:
                    get_json(base, "/api/health")
                    break
                except URLError:
                    require(process.poll() is None and time.monotonic() < deadline, "local Studio did not start")
                    time.sleep(0.1)
            check(base, model)
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
            model.shutdown()
            thread.join(timeout=5)
    print("Studio adaptive effort offline integration passed")


if __name__ == "__main__":
    main()
