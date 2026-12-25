"""Exercise interrupted approvals, durable recovery evidence and manual edits with a loopback provider."""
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


helpers = runpy.run_path(str(Path(__file__).with_name("verify-preview.py")))
send, free_port = helpers["send"], helpers["free_port"]
MockHandler, Checks = helpers["MockHandler"], helpers["OfflineChecks"]
tool_reply, stream_events = helpers["tool_reply"], helpers["stream_events"]
require = helpers["require"]
paired = helpers["offline"]["paired_tool_calls"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    binary = parser.parse_args().bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-continuity-") as folder, \
            ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model:
        model.replies, model.requests, model.unexpected, model.callback = deque(), [], [], None
        thread = Thread(target=model.serve_forever, daemon=True)
        thread.start()
        root = Path(folder).resolve()
        fixture = Checks(binary, root, model, 60)
        project = fixture.workspace("continuity-project")
        committed = project / "existing.txt"
        denied = project / "denied.txt"
        pending = project / "pending.txt"
        committed.write_text("initial fixture", encoding="utf-8")
        state = root / ".lizi"
        state.mkdir()
        helpers["write_json"](state / "config.json", {
            "active_profile_id": "local", "execution_mode": "ask", "max_steps": 8,
            "autonomy": {"mode": "adaptive"},
            "profiles": [{"id": "local", "provider": "openai", "label": "fixture", "model": "fixture",
                          "api_key": "synthetic", "api_base": f"http://127.0.0.1:{model.server_port}/v1"}],
            "active_project_id": "fixture",
            "projects": [{"id": "fixture", "name": "Continuity", "path": str(project)}],
        })
        child, base = None, ""

        def stop():
            nonlocal child
            if child and child.poll() is None:
                child.kill()
                child.wait(10)
            child = None

        def request(path, data=None):
            with send(base, path, data) as response:
                return json.load(response)

        def launch():
            nonlocal child, base
            port = free_port()
            base = f"http://127.0.0.1:{port}"
            child = subprocess.Popen([str(binary), "--workspace", str(root), "ui", "--port", str(port)],
                                     env=fixture.env, cwd=root, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL,
                                     creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
            for _ in range(150):
                try:
                    if request("/api/health")["ok"]:
                        return
                except URLError:
                    time.sleep(0.06)
            raise RuntimeError("studio startup timed out")

        def call(cid, **arguments):
            return tool_reply(cid, "apply_patch", **arguments)["tool_calls"][0]

        try:
            launch()
            plan = tool_reply("plan", "update_task_plan", goal="Update fixture", steps=[
                {"id": "one", "task": "Update primary", "status": "in_progress"},
                {"id": "two", "task": "Review other changes", "status": "pending"},
            ])["tool_calls"][0]
            rejected_args = {"path": denied.name, "full_content": "rejected fixture"}
            calls = [
                plan,
                call("committed", path=committed.name, full_content="new fixture"),
                call("denied", **rejected_args),
                call("pending", path=pending.name, full_content="cancelled fixture"),
            ]
            model.replies.append({"content": "", "tool_calls": calls})
            sid = None
            approvals = []
            with send(base, "/api/chat/stream", {"prompt": "Process fixture files.", "execution_mode": "ask"}) as stream:
                for event, body in stream_events(stream):
                    if event == "meta":
                        sid = body["session_id"]
                    if event != "trace" or body["kind"]["type"] != "tool_approval_requested":
                        continue
                    approval = body["kind"]
                    name = approval["call"]["id"]
                    approvals.append(name)
                    if name == "pending":
                        stop()
                        break
                    decision = "allow_once" if name == "committed" else "deny"
                    request(f"/api/sessions/{sid}/approve",
                            {"request_id": approval["request_id"], "decision": decision})
            require(approvals == ["committed", "denied", "pending"], "interruption fixture did not reach all approvals")
            require(committed.read_text(encoding="utf-8") == "new fixture", "durable write not performed")
            require(not denied.exists() and not pending.exists(), "unapproved write performed")
            manual = "synthetic manual edit"
            committed.write_text(manual, encoding="utf-8")
            launch()
            endpoint = f"/api/sessions/{sid}/events"
            interruption = request(endpoint)["interruption"]
            require(interruption and not interruption["uncertain"], "wrong recovery classification for pending approval")
            model.replies.extend([
                {"content": "", "tool_calls": [call("retry-denied", **rejected_args)]},
                {"content": "Fixture state reviewed."},
            ])
            events = []
            with send(base, "/api/chat/stream", {
                    "session_id": sid, "continue_from": interruption["last_event_id"],
                    "execution_mode": "auto", "project_id": "fixture",
            }) as stream:
                for event, body in stream_events(stream):
                    if event == "trace":
                        kind = body["kind"]
                        events.append(kind)
                        require(kind["type"] != "tool_approval_requested", "rejected operation re-requested approval")
            resumes = [kind["message"] for kind in events if kind["type"] == "turn_resumed"]
            require(len(resumes) == 1, "missing unique continuation receipt")
            message = resumes[0]
            require("stale_or_manual_change" in message and "existing.txt" in message, "manual change was not detected")
            require("approval_denied" in message and "working_plan" in message, "recovery lost durable task facts")
            require("cancelled_before_execution" in message, "pending cancellation was not recorded")
            require(manual not in message, "recovery copied private file contents")
            require(not any(kind["type"] == "user_message" for kind in events), "duplicated user prompt")
            require(any(kind["type"] == "tool_call_completed" and kind["result"]["call_id"] == "retry-denied"
                        and not kind["result"]["ok"] for kind in events), "duplicate rejection lacked a failed receipt")
            require(not denied.exists() and not pending.exists() and committed.read_text(encoding="utf-8") == manual,
                    "continuation repeated a write or overwrote manual edits")
            require(paired(model.requests[1]["messages"]) >= {"plan", "committed", "denied", "pending"},
                    "historical tool group is unpaired")
            require(not model.unexpected and not model.replies, "unexpected mock provider calls")
            print("PASS durable recovery evidence, manual edit conflict, identical rejected write blocked", flush=True)
        finally:
            stop()
            model.shutdown()
            thread.join()


if __name__ == "__main__":
    main()
