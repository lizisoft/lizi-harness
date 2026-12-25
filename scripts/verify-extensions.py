"""Verify project extensions and Agent presets with an isolated loopback model.

Usage: python -I -B -X utf8 scripts/verify-extensions.py --bin dist/lizi.exe
"""

import argparse
import json
import os
import runpy
import socket
import subprocess
import tempfile
import time
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread
from urllib.error import URLError

knowledge = runpy.run_path(str(Path(__file__).with_name("verify-knowledge.py")))
request, chat = knowledge["request"], knowledge["chat"]
MockHandler, OfflineChecks = knowledge["MockHandler"], knowledge["OfflineChecks"]
tool_reply, write_json = knowledge["tool_reply"], knowledge["write_json"]


def check(base, model, first, second):
    path = "/api/projects/first/extensions"
    data = request(base, path)
    state = data["state"]
    assert state["plugins"] == {} and state["revision"] == 0
    manifest = json.loads(data["example"])
    plugin_id = manifest["id"]

    invalid = {**manifest, "script": "synthetic forbidden"}
    request(base, path + "/preview", "POST", {"manifest": json.dumps(invalid), "source": "local_manifest"}, 400)
    assert not (first / ".lizi" / "extensions.json").exists()
    reviewed = request(base, path + "/preview", "POST", {"manifest": data["example"], "source": "bundled_example"})
    assert reviewed["manifest"] == manifest

    def change(action, expected=200, confirmed=True, revision=None):
        nonlocal state
        response = request(base, path + "/manage", "POST", {
            "revision": state["revision"] if revision is None else revision,
            "confirmed": confirmed, "action": action,
        }, expected)
        if expected == 200:
            state = response["state"]
        return response

    install = {"action": "install", "manifest": manifest, "source": "bundled_example"}
    change(install, 403, confirmed=False)
    change(install)
    assert not state["plugins"][plugin_id]["enabled"]
    enable = {"action": "enable", "plugin_id": plugin_id}
    change(enable, 400, revision=0)
    change(enable)
    _, _ = chat(base, model, "Use fixture extension.", [
        tool_reply("catalog", "extension_catalog"),
        tool_reply("skill", "extension_use", plugin_id=plugin_id, version="1.0.0",
                   skill_id="review-checklist", inputs={"scope": "SYNTHETIC_SRC", "goal": "FIXTURE_GOAL"}),
        {"content": "Fixture complete."},
    ])
    tool_messages = json.dumps([message for message in model.requests[-1]["messages"] if message["role"] == "tool"], ensure_ascii=False)
    assert "SYNTHETIC_SRC" in tool_messages and "FIXTURE_GOAL" in tool_messages and "review-checklist" in tool_messages
    print("PASS confirmed import, disabled by default, stale revision guard and effective model skill")

    selection = {"plugin_id": plugin_id, "version": "1.0.0", "preset_id": "reviewer"}
    change({"action": "select_preset", "selection": selection})
    _, context = chat(base, model, "Review fixture.")
    assert "项目代码审查员" in context
    names = [tool["function"]["name"] for tool in model.requests[0]["tools"]]
    assert "extension_catalog" in names and "apply_patch" not in names and "exec_cmd" not in names

    request(base, "/api/projects/select", "POST", {"project_id": "second"})
    request(base, path, expected=409)
    assert request(base, "/api/projects/second/extensions")["state"]["plugins"] == {}
    _, context = chat(base, model, "Review fixture.")
    assert "项目代码审查员" not in context
    assert not (second / ".lizi" / "extensions.json").exists()
    request(base, "/api/projects/select", "POST", {"project_id": "first"})
    assert request(base, path)["state"]["selected_preset"] == selection
    print("PASS effective read-only preset and project selection isolation")

    updated = {**manifest, "version": "1.1.0", "description": "Synthetic update"}
    change({"action": "install", "manifest": updated, "source": "local_manifest"})
    assert state["selected_preset"] is None and not state["plugins"][plugin_id]["enabled"]
    change(enable)
    change({"action": "rollback", "plugin_id": plugin_id, "version": "1.0.0"})
    assert state["plugins"][plugin_id]["active_version"] == "1.0.0"
    assert not state["plugins"][plugin_id]["enabled"]
    change(enable)
    change({"action": "disable", "plugin_id": plugin_id})
    _, _ = chat(base, model, "Try disabled fixture skill.", [
        tool_reply("disabled", "extension_use", plugin_id=plugin_id, version="1.0.0", skill_id="review-checklist",
                   inputs={"scope": "SYNTHETIC_SRC", "goal": "FIXTURE_GOAL"}),
        {"content": "Disabled fixture complete."},
    ])
    disabled_messages = json.dumps([message for message in model.requests[-1]["messages"] if message["role"] == "tool"], ensure_ascii=False)
    assert "未启用" in disabled_messages
    change({"action": "uninstall", "plugin_id": plugin_id})
    assert state["plugins"] == {} and request(base, path)["state"] == state
    print("PASS version update, rollback, disable and uninstall")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", required=True, type=Path)
    binary = parser.parse_args().bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-extension-") as temporary, ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model:
        model.requests, model.unexpected, model.replies, model.callback = [], [], deque(), None
        thread = Thread(target=model.serve_forever, daemon=True)
        thread.start()
        root = Path(temporary).resolve()
        fixture = OfflineChecks(binary, root, model, 30)
        first, second = fixture.workspace("first"), fixture.workspace("second")
        (root / ".lizi").mkdir()
        write_json(root / ".lizi" / "config.json", {
            "active_profile_id": "fixture", "max_steps": 8,
            "execution_mode": "auto", "repo_map_enabled": False,
            "profiles": [{"id": "fixture", "model": "offline-fixture", "api_key": "offline-placeholder",
                          "provider": "openai", "api_base": f"http://127.0.0.1:{model.server_port}/v1", "label": "Offline fixture"}],
            "projects": [{"id": "first", "name": "First", "path": str(first)}, {"id": "second", "name": "Second", "path": str(second)}],
            "active_project_id": "first",
        })
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        base = f"http://127.0.0.1:{port}"
        process = subprocess.Popen([str(binary), "--workspace", str(root), "ui", "--port", str(port)],
                                   cwd=root, env=fixture.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                   creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
        try:
            deadline = time.monotonic() + 15
            while True:
                try:
                    request(base, "/api/health")
                    break
                except URLError:
                    assert process.poll() is None and time.monotonic() < deadline, "fixture service failed to start"
                    time.sleep(0.1)
            check(base, model, first, second)
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
            model.shutdown()
            thread.join()


if __name__ == "__main__":
    main()
