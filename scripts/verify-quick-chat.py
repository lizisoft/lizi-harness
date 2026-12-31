"""Count actual requests and time ten simple chats against a loopback model.

Optional --reference uses the same fixtures and alternating order. Times are
observations of local software, not a model speed or quality benchmark.
"""

import argparse
from collections import deque
from contextlib import ExitStack, contextmanager
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import runpy
from statistics import median
import subprocess
import tempfile
from threading import Thread
import time
from urllib.error import URLError


api = runpy.run_path(str(Path(__file__).with_name("verify-preview.py")))
QUESTIONS = (
    ("你好", "你好！"),
    ("1 加 8 是多少？", "九。"),
    ("请把 hello 翻译成中文。", "你好。"),
    ("“安心”的近义词是什么？", "放心。"),
    ("一天有几个小时？", "二十四个小时。"),
    ("帮我给摄影课起个短标题。", "发现身边的光。"),
    ("把这句话改短一点：请大家准时出席。", "请准时出席。"),
    ("三角形有几条边？", "三条边。"),
    ("Word 文档的常见后缀是什么？", "常见的是 DOCX。"),
    ("写一句友好的晚安问候。", "晚安，愿你睡个好觉。"),
)


@contextmanager
def service(binary):
    with tempfile.TemporaryDirectory(prefix="lizi-short-chat-") as tmp, \
            ThreadingHTTPServer(("127.0.0.1", 0), api["MockHandler"]) as model, \
            tempfile.TemporaryFile() as log:
        model.requests, model.unexpected, model.replies, model.callback = [], [], deque(), None
        root = Path(tmp).resolve()
        fixture = api["OfflineChecks"](binary, root, model, 40)
        config = root / ".lizi"
        config.mkdir()
        api["write_json"](config / "config.json", {
            "active_profile_id": "fixture", "max_steps": 8,
            "execution_mode": "ask", "sandbox_mode": "os_native",
            "profiles": [{"id": "fixture", "model": "offline-fixture", "api_key": "offline-placeholder",
                          "provider": "openai", "api_base": f"http://127.0.0.1:{model.server_port}/v1",
                          "label": "Offline local fixture"}],
            "projects": [], "active_project_id": None,
        })
        port = api["free_port"]()
        base = f"http://127.0.0.1:{port}"
        proc = subprocess.Popen([str(binary), "--workspace", str(root), "ui", "--port", str(port)],
                                cwd=root, env=fixture.env, stdout=log, stderr=log,
                                stdin=subprocess.DEVNULL,
                                creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
        thread = Thread(target=model.serve_forever, daemon=True)
        thread.start()
        try:
            deadline = time.monotonic() + 40
            while time.monotonic() < deadline and proc.poll() is None:
                try:
                    with api["send"](base, "/api/health") as res:
                        health = json.load(res)
                    if health.get("ok"):
                        break
                except (URLError, OSError, ValueError):
                    time.sleep(.1)
            else:
                raise RuntimeError("fixture service did not start")
            yield base, model, health["version"]
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
            model.shutdown()
            thread.join(timeout=5)


def trial(state, question, expected):
    base, model, _ = state
    model.requests.clear()
    model.unexpected.clear()
    model.replies = deque([{"content": expected}])
    start = time.perf_counter()
    with api["send"](base, "/api/chat/stream", {"prompt": question, "execution_mode": "ask"}) as res:
        events = list(api["stream_events"](res))
    elapsed = (time.perf_counter() - start) * 1000
    traces = [d["kind"]["type"] for typ, d in events if typ == "trace"]
    uses = [k for k in traces if k.startswith("tool_")]
    present = expected in json.dumps(events, ensure_ascii=False)
    passed = (len(model.requests) == 1 and not uses and not model.unexpected and not model.replies
              and present and all(kind != "error" for kind, _ in events))
    if not passed:
        print("FAIL", question, "model calls", len(model.requests), "events", traces, "matched", present)
    return {"prompt": question, "calls": len(model.requests), "tool_events": len(uses),
            "response_seen": present, "elapsed_ms": round(elapsed, 2), "passed": passed}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--reference", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    if args.out.exists():
        raise ValueError("provide a new output path")
    bins = {"candidate": args.bin}
    if args.reference:
        bins["reference"] = args.reference
    results = {}
    with ExitStack() as stack:
        states = {name: stack.enter_context(service(p.resolve(strict=True))) for name, p in bins.items()}
        for arm, state in states.items():
            results[arm] = {"version": state[2], "cases": []}
            warmup = trial(state, "准备好了吗？", "准备好了。")
            if not warmup["passed"]:
                raise RuntimeError("warmup failed")
        for i, (prompt, answer) in enumerate(QUESTIONS):
            for arm in list(states)[::1 if i % 2 == 0 else -1]:
                results[arm]["cases"].append(trial(states[arm], prompt, answer))
    for arm, data in results.items():
        rows = data["cases"]
        data.update(calls=sum(r["calls"] for r in rows),
                    passed=sum(r["passed"] for r in rows),
                    median_ms=round(median(r["elapsed_ms"] for r in rows), 2))
        print(arm, data["version"], data["passed"], "/", len(rows), "calls", data["calls"],
              "local median ms", data["median_ms"])
    args.out.parent.mkdir(exist_ok=True, parents=True)
    args.out.write_text(json.dumps(results, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return int(any(r["passed"] != len(QUESTIONS) for r in results.values()))


if __name__ == "__main__":
    raise SystemExit(main())
