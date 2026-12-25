"""Verify browser tools, screenshot retrieval and configured browser checks using a built lizi binary.

Usage: python scripts/verify-browser.py --bin path/to/lizi.exe
All workspaces, model replies, local preview content and profiles are disposable fixtures.
Chrome or Edge must be installed. No user account or public site is used.
"""

import argparse
import json
import os
import runpy
import subprocess
import tempfile
import time
from collections import deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread
from urllib.error import HTTPError, URLError
from urllib.request import Request, ProxyHandler, build_opener


helpers = runpy.run_path(str(Path(__file__).with_name("verify-preview.py")))
MockHandler = helpers["MockHandler"]
OfflineChecks = helpers["OfflineChecks"]
tool_reply = helpers["tool_reply"]
require = helpers["require"]
write_json = helpers["write_json"]
stream_events = helpers["stream_events"]
free_port = helpers["free_port"]
opener = build_opener(ProxyHandler({}))

PAGE = """<!doctype html><meta charset=utf-8><title>Fixture</title>
<h1>Browser fixture</h1><input id=name value=old>
<button id=save onclick="result.textContent='Saved '+document.querySelector('#name').value">Save</button>
<p id=result>Ready</p><footer id=status>Before</footer>"""
STEPS = [{"action": "fill", "selector": "#name", "text": "栗子"},
         {"action": "click", "selector": "#save"},
         {"action": "assert_text", "selector": "#result", "text": "Saved 栗子"}]


class PreviewHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/":
            body = PAGE.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_error(404)

    def log_message(self, *args):
        pass


def send(base, path, payload=None):
    data = None if payload is None else json.dumps(payload).encode("utf-8")
    req = Request(base + path, data=data, method="GET" if data is None else "POST")
    if data is not None:
        req.add_header("Content-Type", "application/json")
    return opener.open(req, timeout=120)


def get_json(base, path, payload=None):
    with send(base, path, payload) as response:
        return json.load(response)


def check_png(base, session_id, report):
    screenshot_id = report.get("screenshot_id")
    require(screenshot_id, f"missing screenshot: {report}")
    with send(base, f"/api/sessions/{session_id}/screenshots/{screenshot_id}") as response:
        require(response.status == 200, "screenshot request failed")
        require(response.headers["Content-Type"].startswith("image/png"), "wrong screenshot media type")
        require(response.read().startswith(b"\x89PNG\r\n\x1a\n"), "screenshot is not a PNG")


def check_report(base, response, expected):
    report = response["report"]
    require(report["ok"] == expected, f"unexpected report: {report}")
    require(report["steps"] and report["steps"][0]["action"] == "open", "missing initial page-opening step")
    check_png(base, response["session_id"], report)
    return report


def check_disposable_profiles(root):
    leftovers = list((root / "temp").glob("lizi-browser-*"))
    require(not leftovers, "a completed browser run retained its disposable profile")
    home = root / "home"
    for app_data in (home, home / "AppData" / "Local", home / "AppData" / "Roaming"):
        for relative in ("Google/Chrome/User Data", "Microsoft/Edge/User Data"):
            require(not (app_data / relative).exists(), "browser wrote to the synthetic user's default profile")


def rejected(base, path, payload):
    try:
        result = get_json(base, path, payload)
    except HTTPError as error:
        require(400 <= error.code < 500, f"unexpected HTTP error {error.code}")
        return
    require(result.get("report", {}).get("ok") is False, f"unsafe request accepted: {result}")


def chat(base, model, replies, prompt):
    model.replies, model.unexpected = deque(replies), []
    events, session = [], None
    with send(base, "/api/chat/stream", {"prompt": prompt, "execution_mode": "ask"}) as response:
        for event, payload in stream_events(response):
            if event == "meta":
                session = payload["session_id"]
            if event != "trace":
                continue
            kind = payload["kind"]
            events.append(kind)
            if kind["type"] == "tool_approval_requested":
                require(session, "approval event had no session")
                get_json(base, f"/api/sessions/{session}/approve", {
                    "request_id": kind["request_id"], "decision": "allow_once"})
    require(session, "chat lacked a session ID")
    require(not model.unexpected and not model.replies, "mock model did not complete as expected")
    return session, events


def check_events(base, session, events, automatic):
    reports = [event["report"] for event in events
               if event["type"] == "browser_checked" and event["automatic"] == automatic]
    require(len(reports) == 1, f"expected one browser_checked event: {events}")
    require(reports[0]["ok"], f"browser check failed: {reports[0]}")
    check_png(base, session, reports[0])
    history = get_json(base, f"/api/sessions/{session}/events")["events"]
    require(any(event["kind"]["type"] == "browser_checked" and event["kind"]["report"] == reports[0]
                for event in history), "browser report was not persisted")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    binary = parser.parse_args().bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-browser-e2e-") as temporary, \
            ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model, \
            ThreadingHTTPServer(("127.0.0.1", 0), PreviewHandler) as preview:
        model.requests, model.unexpected, model.replies, model.callback = [], [], deque(), None
        threads = [Thread(target=server.serve_forever, daemon=True) for server in (model, preview)]
        for thread in threads:
            thread.start()
        root = Path(temporary).resolve()
        fixture = OfflineChecks(binary, root, model, 120)
        # Only retain browser executable discovery values from the host. The real
        # browser profile, app-data path and model credentials remain unavailable.
        for name in ("ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"):
            if name in os.environ:
                fixture.env[name] = os.environ[name]
        project = fixture.workspace("project")
        (project / "index.html").write_text(PAGE, encoding="utf-8")
        (project / ".lizi").mkdir()
        (project / ".lizi" / "private.html").write_text("synthetic private marker", encoding="utf-8")
        (root / ".lizi").mkdir()
        write_json(root / ".lizi" / "config.json", {
            "active_profile_id": "fixture", "max_steps": 8, "execution_mode": "ask",
            "sandbox_mode": "local_guarded", "repo_map_enabled": False,
            "profiles": [{"id": "fixture", "model": "offline-fixture", "api_key": "offline-placeholder",
                          "provider": "openai", "api_base": f"http://127.0.0.1:{model.server_port}/v1",
                          "label": "Offline fixture"}],
            "projects": [{"id": "project", "name": "Fixture project", "path": str(project)}],
            "active_project_id": "project",
        })
        port = free_port()
        base = f"http://127.0.0.1:{port}"
        process = subprocess.Popen([str(binary), "--workspace", str(root), "ui", "--port", str(port)],
                                   cwd=root, env=fixture.env, stdout=subprocess.DEVNULL,
                                   stderr=subprocess.DEVNULL,
                                   creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
        try:
            deadline = time.monotonic() + 10
            while True:
                try:
                    get_json(base, "/api/health")
                    break
                except URLError:
                    require(process.poll() is None and time.monotonic() < deadline, "Lizi did not start")
                    time.sleep(0.1)
            (project / ".private.html").write_text("synthetic", encoding="utf-8")
            (project / "package.json").write_text("{}", encoding="utf-8")
            os.link(project / ".lizi" / "private.html", project / "linked.html")
            hints = get_json(base, "/api/projects/project/checks")
            require(hints["pages"] == ["index.html"] and hints["commands"] == ["npm test"],
                    f"unexpected project recommendations: {hints}")
            rejected(base, "/api/browser/run", {"request": {"path": "linked.html", "steps": []}})
            print("PASS scoped recommendations omit hidden and hard-linked files", flush=True)
            response = get_json(base, "/api/browser/run", {"request": {"path": "index.html", "steps": []}})
            report = check_report(base, response, True)
            require(len(report["steps"]) == 1, "unexpected initial-only report")
            response = get_json(base, "/api/browser/run", {"request": {"path": "index.html", "steps": STEPS}})
            check_report(base, response, True)
            failure = get_json(base, "/api/browser/run", {"request": {"path": "index.html", "steps": [
                {"action": "assert_text", "selector": "#result", "text": "Missing", "timeout_ms": 500}]}})
            failed = check_report(base, failure, False)
            require(failed["steps"][-1].get("screenshot_id"), "failed assertion had no step screenshot")
            check_disposable_profiles(root)
            print("PASS manual browser interaction and failure PNG", flush=True)

            url = f"http://127.0.0.1:{preview.server_port}/"
            rejected(base, "/api/browser/run", {"request": {"url": url, "steps": []}})
            response = get_json(base, "/api/browser/run", {"confirmed_preview": True,
                                "request": {"url": url, "steps": STEPS}})
            check_report(base, response, True)
            rejected(base, "/api/browser/run", {"request": {"path": ".lizi/private.html", "steps": []}})
            rejected(base, "/api/browser/run", {"confirmed_preview": True,
                     "request": {"url": f"{base}/api/config", "steps": []}})
            for route in ["channels", "execution", "jobs", "browser/run"]:
                rejected(base, "/api/browser/run", {"confirmed_preview": True,
                         "request": {"url": f"{url}api/{route}", "steps": []}})
            print("PASS local preview confirmation and private-resource protection", flush=True)

            session, events = chat(base, model, [tool_reply("browser", "browser_run", path="index.html", steps=STEPS),
                                                 {"content": "Fixture browser task done."}], "Check fixture page")
            check_events(base, session, events, False)
            result = [event["result"] for event in events if event["type"] == "tool_call_completed"
                      and event["result"]["tool_name"] == "browser_run"]
            require(len(result) == 1 and result[0]["ok"], "normal browser tool did not succeed")
            print("PASS approved browser tool and persisted event", flush=True)

            config = get_json(base, "/api/config")["config"]
            config.setdefault("browser_checks", {})["project"] = {"path": "index.html", "steps": [
                {"action": "assert_text", "selector": "#status", "text": "After"}]}
            get_json(base, "/api/config", config)
            session, events = chat(base, model, [tool_reply("edit", "apply_patch", path="index.html",
                target="<footer id=status>Before</footer>", replacement="<footer id=status>After</footer>"),
                {"content": "Fixture update done."}], "Update and check fixture page")
            check_events(base, session, events, True)
            kinds = {event["type"] for event in events}
            require({"verifier_started", "verifier_completed"} <= kinds, "automatic verifier events missing")
            require("<footer id=status>After</footer>" in (project / "index.html").read_text(encoding="utf-8"),
                    "fixture edit did not persist")
            check_disposable_profiles(root)
            print("PASS project-configured automatic browser acceptance", flush=True)
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
            for server in (model, preview):
                server.shutdown()
            for thread in threads:
                thread.join()


if __name__ == "__main__":
    main()
