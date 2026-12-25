"""Verify Studio 2.1 selection decisions with a synthetic loopback model.

python -I -B -X utf8 scripts/verify-choices.py --bin dist/lizi.exe
No real model credentials, provider traffic or user sessions are used.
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
require, send = preview["require"], preview["send"]
write_json, free_port, stream_events = (preview[k] for k in ("write_json", "free_port", "stream_events"))


def get_json(base, path, payload=None):
    with send(base, path, payload) as response:
        return json.load(response)


def chat(base, fixture, expected_model, expected_effort, prompt="你好", **fields):
    fixture.requests.clear()
    fixture.unexpected.clear()
    fixture.replies = deque([{"content": "Synthetic fixture complete."}])
    with send(base, "/api/chat/stream", {"prompt": prompt, **fields}) as response:
        events = list(stream_events(response))
    notes = [payload for event, payload in events if event == "meta"]
    require(len(notes) == 1 and notes[0]["model"] == expected_model, f"selection differs: {notes}")
    require(len(fixture.requests) == 1 and not fixture.replies and not fixture.unexpected,
            f"unexpected model requests: {fixture.unexpected}")
    outgoing = fixture.requests[0]
    require(outgoing["model"] == expected_model, "wire model differs from selection")
    require(outgoing.get("reasoning_effort") == expected_effort,
            f"wire reasoning effort differs: {outgoing.get('reasoning_effort')}")
    return notes[0]


def check(base, model):
    chat(base, model, "ordinary", "none")
    chat(base, model, "ordinary", "high", "分析原因，设计并验证恢复步骤。")
    chat(base, model, "ordinary", "none", "分析原因", model_preference="fast")
    chat(base, model, "ordinary", "max", model_preference="deep")
    chat(base, model, "ordinary", "low", model_preference="deep", reasoning_effort="low")
    chat(base, model, "ordinary", "medium", model_preference="manual")
    chat(base, model, "plain", None, model_override="plain", model_preference="deep")
    chat(base, model, "unknown", None, model_override="unknown", model_preference="deep")
    print("PASS automatic, fast, deep, manual and unknown effort on the wire", flush=True)

    cfg = get_json(base, "/api/config")["config"]
    policy = cfg["model_policies"]["fixture"]
    require(policy["auto_models"] == [], "discovery silently authorized candidates")
    policy["auto_models"] = ["wide"]
    saved = get_json(base, "/api/config", cfg)["config"]
    require(saved["model_policies"]["fixture"]["auto_models"] == ["wide"], "saved authorization was lost")
    require(saved["execution_mode"] == "ask" and saved["max_cost_usd"] == 1.0
            and saved["max_steps"] == 30, "candidate authorization changed permission or hard budget")
    long_prompt = "分析这些材料中的数据。" + "合成资料。" * 5000
    chat(base, model, "wide", "high", long_prompt)
    chat(base, model, "ordinary", "none")
    print("PASS authorized candidates follow actual context needs", flush=True)

    # Basic is a fixed comparison mode. The candidate permission remains saved,
    # but a Basic turn uses its existing reasoning and scheduling settings.
    saved["autonomy"] = {"mode": "basic"}
    saved["manual_autonomy"] = False
    saved = get_json(base, "/api/config", saved)["config"]
    chat(base, model, "ordinary", "medium", "分析原因")

    # Sending the same masked credential preserves authorization. A different
    # credential invalidates it even when the provider endpoint remains identical.
    saved["profiles"][0]["api_key"] = "synthetic-rotated-placeholder"
    saved = get_json(base, "/api/config", saved)["config"]
    require(saved["model_policies"]["fixture"]["auto_models"] == [], "old candidate authorization survived key change")
    saved["profiles"][0]["api_key"] = "synthetic-new-endpoint-placeholder"
    saved["profiles"][0]["api_base"] = "http://127.0.0.1:1/v1"
    saved["model_policies"]["fixture"]["auto_models"] = ["wide"]
    saved = get_json(base, "/api/config", saved)["config"]
    require(saved["model_policies"]["fixture"]["auto_models"] == [], "old candidate authorization survived endpoint change")
    print("PASS Basic and credential/endpoint authorization invalidation", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", required=True, type=Path)
    args = parser.parse_args()
    binary = args.bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-choices-") as temporary, ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model:
        model.requests, model.unexpected, model.replies, model.callback = [], [], deque(), None
        thread = Thread(target=model.serve_forever, daemon=True)
        thread.start()
        root = Path(temporary).resolve()
        fixture = OfflineChecks(binary, root, model, 30)
        (root / ".lizi").mkdir()
        write_json(root / ".lizi" / "config.json", {
            "active_profile_id": "fixture",
            "max_steps": 30,
            "max_cost_usd": 1.0,
            "reasoning_effort": "medium",
            "execution_mode": "ask",
            "model_preference": "auto",
            "manual_autonomy": False,
            "profiles": [{"id": "fixture", "label": "Synthetic model", "model": "ordinary", "provider": "openai",
                          "api_key": "synthetic-placeholder", "api_base": f"http://127.0.0.1:{model.server_port}/v1",
                          "available_models": ["ordinary", "wide", "discovered-only", "plain", "unknown"]}],
            "model_policies": {"fixture": {"discovered": {
                "ordinary": {"context_window": 12000, "reasoning_levels": ["off", "low", "medium", "high", "max"]},
                "wide": {"context_window": 200000, "reasoning_levels": ["off", "high", "max"]},
                "discovered-only": {"context_window": 300000, "reasoning_levels": ["off", "high", "max"]},
                "plain": {"reasoning_levels": []},
                "unknown": {"context_window": 32000},
            }}},
        })
        port = free_port()
        base = f"http://127.0.0.1:{port}"
        process = subprocess.Popen([str(binary), "--workspace", str(root), "ui", "--port", str(port)], cwd=root,
                                   env=fixture.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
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
    print("Studio 2.1 choices offline integration passed")


if __name__ == "__main__":
    main()
