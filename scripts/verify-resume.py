"""Crash a disposable process during a real approval, reopen its trace and check idempotent continuation."""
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
from urllib.error import HTTPError, URLError

helpers = runpy.run_path(str(Path(__file__).with_name("verify-preview.py")))
send, free_port = helpers["send"], helpers["free_port"]
MockHandler, Checks = helpers["MockHandler"], helpers["OfflineChecks"]
tool_reply, stream_events = helpers["tool_reply"], helpers["stream_events"]
require = helpers["require"]
check_pairs = helpers["offline"]["paired_tool_calls"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    binary = parser.parse_args().bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-resume-") as folder, \
            ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model:
        model.replies, model.requests, model.unexpected, model.callback = deque(), [], [], None
        thread = Thread(target=model.serve_forever, daemon=True)
        thread.start()
        root = Path(folder).resolve()
        fixture = Checks(binary, root, model, 60)
        project = fixture.workspace("报价 项目")
        first, second = project / "报价.txt", project / "附注.txt"
        first.write_bytes("单价 18\r\n".encode())
        state = root / ".lizi"
        state.mkdir()
        helpers["write_json"](state / "config.json", {
            "active_profile_id": "local", "execution_mode": "auto", "max_steps": 8,
            "profiles": [{"id": "local", "provider": "openai", "label": "fixture", "model": "fixture",
                          "api_key": "synthetic", "api_base": f"http://127.0.0.1:{model.server_port}/v1"}],
            "active_project_id": "fixture",
            "projects": [{"id": "fixture", "name": "报价", "path": str(project)}],
        })
        child = None
        base = ""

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

        def continue_once(sid, info, fresh_call=None, expected_mode="plan"):
            token = info["last_event_id"]
            payload = {"session_id": sid, "continue_from": token, "execution_mode": "auto", "project_id": "fixture"}
            events, done, actual_mode = [], None, None
            with send(base, "/api/chat/stream", payload) as stream:
                for event, body in stream_events(stream):
                    if event == "meta":
                        actual_mode = body["mode"]
                    if event == "done":
                        done = body
                    if event != "trace":
                        continue
                    kind = body["kind"]
                    events.append(kind)
                    if kind["type"] == "tool_approval_requested":
                        require(fresh_call and kind["call"]["id"] == fresh_call, "replayed an old approval")
                        request(f"/api/sessions/{sid}/approve", {"request_id": kind["request_id"], "decision": "deny"})
            require(actual_mode == expected_mode, f"incorrect effective continuation mode: {actual_mode}")
            require(done and done["status"] == "unverified", f"continuation failed: {done}")
            require(any(e["type"] == "turn_resumed" for e in events), "resume receipt is missing")
            require(not any(e["type"] == "user_message" for e in events), "duplicated user input")
            if fresh_call:
                require(any(e["type"] == "tool_approval_requested" for e in events), "resume inherited Auto permission")
            try:
                send(base, "/api/chat/stream", payload)
            except HTTPError as error:
                require(error.code == 409, "wrong response to duplicate resume")
            else:
                raise AssertionError("same persisted continuation token accepted twice")
            return events

        try:
            launch()
            calls = [tool_reply("edit", "apply_patch", path=first.name, target="18", replacement="24")["tool_calls"][0],
                     tool_reply("pending", "apply_patch", path=second.name, full_content="not approved")["tool_calls"][0]]
            model.replies.append({"content": "", "tool_calls": calls})
            sid, approved = None, 0
            with send(base, "/api/chat/stream", {"prompt": "更新报价并保留附注。", "execution_mode": "ask"}) as stream:
                for event, body in stream_events(stream):
                    if event == "meta":
                        sid = body["session_id"]
                    if event != "trace" or body["kind"]["type"] != "tool_approval_requested":
                        continue
                    approved += 1
                    if approved == 2:
                        stop()
                        break
                    request(f"/api/sessions/{sid}/approve", {
                        "request_id": body["kind"]["request_id"], "decision": "allow_once"})
            require(approved == 2 and first.read_bytes() == "单价 24\r\n".encode() and not second.exists(),
                    "could not establish the interrupted approval fixture")
            original_time = first.stat().st_mtime_ns
            launch()
            endpoint = f"/api/sessions/{sid}/events"
            info = request(endpoint)["interruption"]
            require(info["completed_tools"] == 1 and info["remaining_calls"] == 1 and not info["uncertain"],
                    f"wrong pending group analysis: {info}")
            # A forged or changed Auto selection cannot raise the original Ask
            # permission. Crash again at the fresh approval and verify that the
            # narrowed permission survives the next restart as well.
            model.replies.append(tool_reply("fresh", "apply_patch", path=second.name, full_content="re-proposed"))
            payload = {"session_id": sid, "continue_from": info["last_event_id"], "execution_mode": "auto", "project_id": "fixture"}
            saw_fresh_approval = False
            with send(base, "/api/chat/stream", payload) as stream:
                for event, body in stream_events(stream):
                    if event == "meta":
                        require(body["mode"] == "ask", "changed Auto setting overrode original Ask")
                    if event == "trace" and body["kind"]["type"] == "tool_approval_requested":
                        require(body["kind"]["call"]["id"] == "fresh", "previous approval was replayed")
                        saw_fresh_approval = True
                        stop()
                        break
            require(saw_fresh_approval and not second.exists(), "second interruption did not preserve original authorization")
            launch()
            info = request(endpoint)["interruption"]
            require(info["execution_mode"] == "ask" and not info["uncertain"], "second interruption lost the Ask permission ceiling")
            model.replies.extend([tool_reply("fresh-again", "apply_patch", path=second.name, full_content="re-proposed"),
                                  {"content": "The previous change is preserved."}])
            continue_once(sid, info, fresh_call="fresh-again", expected_mode="ask")
            require(first.stat().st_mtime_ns == original_time and not second.exists(), "resume repeated an effect")
            require(request(endpoint)["interruption"] is None, "finished turn still advertises resume")
            require(check_pairs(model.requests[1]["messages"]) >= {"edit", "pending"}, "unpaired tool transcript")
            require(check_pairs(model.requests[2]["messages"]) >= {"edit", "pending", "fresh"}, "second restart lost its prior receipt")
            print("PASS repeated process loss during approval, Ask retained despite Auto request, duplicate blocked", flush=True)
            stop()
            trace = project / ".lizi" / "sessions" / sid / "trace.jsonl"
            before = trace.read_bytes()
            with trace.open("ab") as out:
                out.write(b'{"event_id":"torn","kind":{"type":"tool_call_st')
            launch()
            info = request(endpoint)["interruption"]
            require(info["uncertain"] and info["read_only"], "torn trace failed to enter conservative recovery")
            require(trace.read_bytes().startswith(before), "valid history was overwritten")
            require(any(trace.parent.glob("trace-torn*.bin")), "incomplete tail was not preserved")
            model.replies.extend([tool_reply("should-not-run", "apply_patch", path=second.name, full_content="ignored"),
                                  {"content": "Only inspected."}])
            events = continue_once(sid, info)
            require("apply_patch" not in {t["function"]["name"] for t in model.requests[-1]["tools"]},
                    "read-only recovery advertised a mutation")
            require(not second.exists() and first.stat().st_mtime_ns == original_time, "uncertain recovery wrote files")
            require(any(e["type"] == "tool_call_completed" and not e["result"]["ok"] for e in events),
                    "forced mutation was not rejected")
            require(not model.unexpected and not model.replies, "wrong number of provider requests")
            print("PASS torn last append backed up, prior history intact, uncertain effect stays read-only", flush=True)

            # Genuine original Auto permission remains available to an explicit
            # continuation. Increase the disposable fixture's stopped step cap
            # to simulate the user confirming additional work after exhaustion.
            stop()
            config_path = state / "config.json"
            config = json.loads(config_path.read_text(encoding="utf-8"))
            config["max_steps"] = 1
            helpers["write_json"](config_path, config)
            launch()
            auto_first, auto_second = project / "auto-first.txt", project / "auto-second.txt"
            model.replies.append(tool_reply("auto-first", "apply_patch", path=auto_first.name, full_content="part 1"))
            auto_sid, done = None, None
            with send(base, "/api/chat/stream", {"prompt": "Create two fixture files.", "execution_mode": "auto", "project_id": "fixture"}) as stream:
                for event, body in stream_events(stream):
                    if event == "meta":
                        auto_sid = body["session_id"]
                        require(body["mode"] == "auto", "original Auto mode was not applied")
                    elif event == "trace":
                        require(body["kind"]["type"] != "tool_approval_requested", "original Auto requested approval")
                    elif event == "done":
                        done = body
            require(auto_sid and done and done["status"] == "budget_exhausted", f"failed to establish original Auto interruption: {done}")
            require(auto_first.read_bytes() == b"part 1" and not auto_second.exists(), "original Auto fixture was not interrupted after first change")
            stop()
            config["max_steps"] = 8
            helpers["write_json"](config_path, config)
            launch()
            info = request(f"/api/sessions/{auto_sid}/events")["interruption"]
            require(info["execution_mode"] == "auto", "original Auto authorization was lost")
            model.replies.extend([tool_reply("auto-second", "apply_patch", path=auto_second.name, full_content="part 2"),
                                  {"content": "Both fixture files exist."}])
            continue_once(auto_sid, info, expected_mode="auto")
            require(auto_first.read_bytes() == b"part 1" and auto_second.read_bytes() == b"part 2", "original Auto continuation did not finish the authorized files")
            require(not model.replies and not model.unexpected, "unexpected Auto continuation requests")
            print("PASS genuine original Auto permission preserved for explicitly confirmed continuation", flush=True)
        finally:
            stop()
            model.shutdown()
            thread.join()


if __name__ == "__main__":
    main()
