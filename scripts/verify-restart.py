"""Verify interrupted read-only turns against a built Lizi binary.

All credentials, projects, trace variants and provider requests are disposable
loopback fixtures. No real project or model account is used.
"""
import argparse
import copy
import json
import os
import runpy
import subprocess
import tempfile
import time
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Event, Thread
from urllib.error import HTTPError, URLError


helpers = runpy.run_path(str(Path(__file__).with_name("verify-preview.py")))
send = helpers["send"]
free_port = helpers["free_port"]
MockHandler = helpers["MockHandler"]
Checks = helpers["OfflineChecks"]
tool_reply = helpers["tool_reply"]
stream_events = helpers["stream_events"]
require = helpers["require"]
check_pairs = helpers["offline"]["paired_tool_calls"]


def through(events, predicate):
    for index, event in enumerate(events):
        if predicate(event["kind"]):
            return copy.deepcopy(events[:index + 1])
    raise AssertionError("fixture event was not persisted")


def append_fixture_event(events, kind):
    # Simulate a crash immediately after a particular durable transition. Keep
    # the actual prefix, session identity and parent relationship unchanged.
    result = copy.deepcopy(events)
    event = result[-1].copy()
    event["event_id"] = "evt_restart_fixture_" + kind["type"]
    event["parent_id"] = result[-1]["event_id"]
    event["kind"] = kind
    result.append(event)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    binary = parser.parse_args().bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-restart-") as folder, \
            ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model:
        model.replies, model.requests, model.unexpected, model.callback = deque(), [], [], None
        thread = Thread(target=model.serve_forever, daemon=True)
        thread.start()
        root = Path(folder).resolve()
        fixture = Checks(binary, root, model, 60)
        project = fixture.workspace("read-only project")
        target = project / "fixture.txt"
        original = b"fixture observation\n"
        target.write_bytes(original)
        config = root / ".lizi"
        config.mkdir()
        helpers["write_json"](config / "config.json", {
            "active_profile_id": "local", "execution_mode": "plan", "max_steps": 6,
            "profiles": [{"id": "local", "provider": "openai", "label": "fixture", "model": "fixture",
                          "api_key": "synthetic", "api_base": f"http://127.0.0.1:{model.server_port}/v1"}],
            "active_project_id": "fixture",
            "projects": [{"id": "fixture", "name": "test", "path": str(project)}],
        })
        child, base = None, ""
        provider_entered, release_provider = Event(), Event()

        def stop():
            nonlocal child
            if child is not None and child.poll() is None:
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
                if child.poll() is not None:
                    raise RuntimeError("studio exited before startup")
                try:
                    if request("/api/health")["ok"]:
                        return
                except URLError:
                    time.sleep(0.06)
            raise RuntimeError("studio startup timed out")

        def still_pending(_request):
            provider_entered.set()
            release_provider.wait(20)
            return {"content": "This reply never reached the interrupted process."}

        try:
            launch()
            model.replies.extend([tool_reply("read", "read_file", path=target.name), still_pending])
            sid, resume_token = None, None
            with send(base, "/api/chat/stream", {"prompt": "Inspect fixture.txt without edits.",
                                                 "execution_mode": "plan", "project_id": "fixture",
                                                 "supports_reconnect": True}) as stream:
                for name, body in stream_events(stream):
                    if name == "meta":
                        sid = body["session_id"]
                        resume_token = body.get("resume_token")
                    if name == "trace" and body["kind"]["type"] == "llm_request_started" and body["kind"]["step"] == 2:
                        require(provider_entered.wait(10), "second request never reached the local provider")
                        stop()
                        release_provider.set()
                        break
            require(sid and resume_token and child is None, "did not establish an authorized read-only turn and real process loss")
            trace = project / ".lizi" / "sessions" / sid / "trace.jsonl"
            history = [json.loads(line) for line in trace.read_text(encoding="utf-8").splitlines()]
            require(history[-1]["kind"]["type"] == "llm_request_started", "unexpected tail after real crash")
            require(len(model.requests) == 2, "wrong original provider dispatch count")
            endpoint = f"/api/sessions/{sid}/events"

            def auto_payload(info, session_id=sid, token=resume_token):
                return {"session_id": session_id, "continue_from": info["last_event_id"],
                        "execution_mode": "plan", "project_id": "fixture",
                        "supports_reconnect": True, "auto_resume_token": token}

            def require_rejected(payload):
                before = len(model.requests)
                try:
                    with send(base, "/api/chat/stream", payload) as stream:
                        done = next((body for name, body in stream_events(stream) if name == "done"), None)
                        require(done and not done["ok"], f"unsafe automatic request was accepted: {done}")
                except HTTPError as error:
                    require(error.code in (400, 403, 409), f"wrong rejection status: {error.code}")
                require(len(model.requests) == before, "rejected continuation dispatched a provider request")

            def verify_reason(expected, reject_auto=False):
                launch()
                try:
                    info = request(endpoint)["interruption"]
                    require(info and info["auto_resume"]["reason"] == expected,
                            f"expected {expected}, got {info}")
                    require(info["auto_resume"]["eligible"] == (expected == "eligible"),
                            "reason and eligibility disagree")
                    # Opening the app or fetching history cannot spend model budget.
                    require(len(model.requests) == 2, "startup or history load dispatched a provider request")
                    if reject_auto:
                        require_rejected(auto_payload(info))
                    print(f"PASS restart: {expected}", flush=True)
                    return info
                finally:
                    stop()

            def trace_variant(events):
                trace.write_text("".join(json.dumps(event) + "\n" for event in events), encoding="utf-8")

            verify_reason("unknown_provider_request", reject_auto=True)
            pending = through(history, lambda kind: kind["type"] == "llm_response")
            safe = through(history, lambda kind: kind["type"] == "tool_call_completed" and kind["result"]["call_id"] == "read")
            trace_variant(pending)
            verify_reason("eligible")
            launch()
            try:
                info = request(endpoint)["interruption"]
                require_rejected(auto_payload(info, token="A" * 44))
                fork = request(f"/api/sessions/{sid}/fork", {"from_event_id": info["last_event_id"]})
                fork_sid = fork["session_id"]
                fork_info = request(f"/api/sessions/{fork_sid}/events")["interruption"]
                require(fork_info["auto_resume"]["eligible"], "fork did not establish an otherwise safe breakpoint")
                require_rejected(auto_payload(fork_info, session_id=fork_sid))
                print("PASS wrong token and different fork rejected without another provider request", flush=True)
            finally:
                stop()
            trace_variant(safe)
            require(verify_reason("eligible")["completed_tools"] == 1, "completed read receipt was lost")

            target.write_bytes(b"independent manual edit\n")
            verify_reason("workspace_changed", reject_auto=True)
            target.write_bytes(original)

            trace_variant(append_fixture_event(safe, {"type": "run_aborted", "reason": "synthetic explicit stop"}))
            verify_reason("user_stopped", reject_auto=True)
            trace_variant(append_fixture_event(safe, {"type": "budget_guard_triggered", "reason": "synthetic original budget stop"}))
            verify_reason("budget_exhausted", reject_auto=True)
            trace_variant(append_fixture_event(safe, {"type": "recovery_guard", "uncertain": False, "read_only": True}))
            verify_reason("already_resumed", reject_auto=True)
            trace_variant(append_fixture_event(safe, {"type": "auxiliary_request_started", "source": "compaction"}))
            verify_reason("unknown_provider_request", reject_auto=True)

            exhausted = copy.deepcopy(safe)
            for event in exhausted:
                if event["kind"]["type"] == "inference_configured":
                    event["kind"]["step_limit"] = 1
            trace_variant(exhausted)
            verify_reason("budget_exhausted", reject_auto=True)

            # The original window can request one safe continuation. Reuse the
            # real prior read receipt, never repeat the user message or read.
            trace_variant(safe)
            launch()
            info = request(endpoint)["interruption"]
            manual_fork = request(f"/api/sessions/{sid}/fork", {"from_event_id": info["last_event_id"]})
            payload = auto_payload(info)
            model.replies.append({"content": "The already recorded observation is preserved."})
            kinds, done = [], None
            with send(base, "/api/chat/stream", payload) as stream:
                for name, body in stream_events(stream):
                    if name == "trace":
                        kinds.append(body["kind"])
                    elif name == "done":
                        done = body
            require(done and done["status"] == "unverified", f"authorized automatic continuation failed: {done}")
            require(any(kind["type"] == "turn_resumed" for kind in kinds), "no durable resume receipt")
            configured = next(kind for kind in kinds if kind["type"] == "inference_configured")
            require(configured["step_limit"] == info["auto_resume"]["remaining_steps"], "step allowance was reset")
            require(not any(kind["type"] in ("user_message", "tool_call_started") for kind in kinds),
                    "continuation replayed an existing message or tool")
            require(check_pairs(model.requests[-1]["messages"]) == {"read"}, "historical read result not reused")
            require_rejected(payload)
            require(len(model.requests) == 3 and not model.unexpected and not model.replies,
                    "unexpected extra provider requests")
            require(target.read_bytes() == original, "recovery mutated the fixture")
            require(request(endpoint)["interruption"] is None, "finished turn still advertises interruption")
            print("PASS one authorized automatic continuation preserved receipt and remaining allowance, duplicate blocked", flush=True)

            # A new explicit confirmation remains possible on another unfinished branch.
            manual_sid = manual_fork["session_id"]
            manual_info = request(f"/api/sessions/{manual_sid}/events")["interruption"]
            model.replies.append({"content": "Continued by the original manual action."})
            done = None
            with send(base, "/api/chat/stream", {"session_id": manual_sid,
                                                 "continue_from": manual_info["last_event_id"],
                                                 "execution_mode": "plan", "project_id": "fixture"}) as stream:
                for name, body in stream_events(stream):
                    if name == "done":
                        done = body
            require(done and done["status"] == "unverified", f"explicit continue failed: {done}")
            require(len(model.requests) == 4 and not model.replies and not model.unexpected, "unexpected manual request count")
            print("PASS explicit continuation remains available after fork", flush=True)
        finally:
            release_provider.set()
            stop()
            model.shutdown()
            thread.join()


if __name__ == "__main__":
    main()
