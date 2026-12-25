"""Verify approval previews against an already built Lizi binary.

Usage: python scripts/verify-preview.py --bin path/to/lizi.exe
Creates a temporary project and uses only a loopback model fixture and local HTTP API.
"""

import argparse
import hashlib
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
from urllib.request import Request, ProxyHandler, build_opener


offline = runpy.run_path(str(Path(__file__).with_name("verify-offline.py")))
MockHandler = offline["MockHandler"]
tool_reply = offline["tool_reply"]
require = offline["require"]
write_json = offline["write_json"]
OfflineChecks = offline["OfflineChecks"]
opener = build_opener(ProxyHandler({}))


def send(base, path, payload=None):
    request = Request(base + path, method="GET" if payload is None else "POST")
    if payload is not None:
        request.add_header("Content-Type", "application/json")
        request.data = json.dumps(payload).encode("utf-8")
    return opener.open(request, timeout=30)


def stream_events(response):
    event, data = None, []
    for line in response:
        line = line.decode("utf-8").rstrip("\r\n")
        if line.startswith("event:"):
            event = line[6:].strip()
        elif line.startswith("data:"):
            data.append(line[5:].lstrip())
        elif not line and event and data:
            yield event, json.loads("\n".join(data))
            event, data = None, []


def digest(data):
    return hashlib.sha256(data).hexdigest() if data is not None else None


def read_file(path):
    return path.read_bytes() if path.is_file() else None


def expected_text(data):
    return data.decode("utf-8-sig") if data is not None else None


def check_case(base, model, project, name, args, before, after, *, conflict=None,
               deny=False, error=None):
    path = project / args["path"]
    if before is not None:
        path.write_bytes(before)
    require(read_file(path) == before, f"{name}: bad fixture")
    model.replies = deque([tool_reply(name, "apply_patch", **args), {"content": "Fixture done."}])
    model.unexpected.clear()
    session_id = None
    events = []
    requested = []
    with send(base, "/api/chat/stream", {"prompt": name, "execution_mode": "ask"}) as response:
        for event, payload in stream_events(response):
            if event == "meta":
                session_id = payload["session_id"]
            if event != "trace":
                continue
            kind = payload["kind"]
            events.append(kind)
            if kind["type"] != "tool_approval_requested":
                continue
            requested.append(kind)
            require(session_id, f"{name}: missing session id")
            require(read_file(path) == before, f"{name}: target changed before approval")
            require(not any(item["type"] == "checkpoint_created" for item in events),
                    f"{name}: checkpoint created before approval")
            preview = kind["preview"]
            if error:
                require(error in preview["error"], f"{name}: wrong preview error {preview}")
            else:
                require(preview["path"] == args["path"], f"{name}: wrong preview path")
                require(preview["before"] == expected_text(before), f"{name}: wrong full old text")
                require(preview["after"] == expected_text(after), f"{name}: wrong full new text")
                require(preview["before_sha256"] == digest(before), f"{name}: wrong old SHA-256")
                require(preview["after_sha256"] == digest(after), f"{name}: wrong new SHA-256")
                require(preview["changed"] == (before != after), f"{name}: wrong changed status")
                require(preview["before_bom"] == bool(before and before.startswith(b"\xef\xbb\xbf")),
                        f"{name}: wrong old BOM status")
                require(preview["after_bom"] == after.startswith(b"\xef\xbb\xbf"),
                        f"{name}: wrong new BOM status")
            if conflict is not None:
                path.write_bytes(conflict)
            decision = "deny" if deny else "allow_once"
            with send(base, f"/api/sessions/{session_id}/approve",
                      {"request_id": kind["request_id"], "decision": decision}) as approval:
                require(approval.status == 200, f"{name}: approval request failed")
    require(len(requested) == 1, f"{name}: unexpected number of approval requests {len(requested)}")
    require(not model.unexpected and not model.replies, f"{name}: mock requests did not complete normally")
    results = [item["result"] for item in events if item["type"] == "tool_call_completed"
               and item["result"]["tool_name"] == "apply_patch"]
    require(len(results) == 1, f"{name}: missing or duplicate patch result")
    rejected = bool(error or deny or conflict is not None)
    require(results[0]["ok"] != rejected, f"{name}: unexpected result {results[0]}")
    want = conflict if conflict is not None else before if rejected else after
    require(read_file(path) == want, f"{name}: actual file bytes differ from expected outcome")
    if conflict is not None:
        require("file version conflict" in results[0]["content"], f"{name}: missing version conflict reason")
    if rejected:
        require(not any(item["type"] == "checkpoint_created" for item in events),
                f"{name}: rejected write made a checkpoint")
    with send(base, f"/api/sessions/{session_id}/events") as response:
        history = json.load(response)["events"]
    saved = [item["kind"] for item in history if item["kind"]["type"] == "tool_approval_requested"]
    require(saved == requested, f"{name}: persisted approval preview differs from live event")
    print(f"PASS {name}", flush=True)


def command_case(base, model, project, decision):
    """These are real isolated shell commands. Only the model response is simulated."""
    original = {"current.txt": b"old\n", "added.txt": None, "removed.txt": b"to recover"}
    nl = b"\r\n" if os.name == "nt" else b"\n"
    changed = {"current.txt": b"CHANGED" + nl, "added.txt": b"ADDED" + nl, "removed.txt": None}
    for name, contents in original.items():
        if contents is None:
            (project / name).unlink(missing_ok=True)
        else:
            (project / name).write_bytes(contents)

    def snapshot():
        return {name: read_file(project / name) for name in original}

    def post(endpoint, payload=None):
        with send(base, endpoint, payload) as response:
            return json.load(response)

    command = ("ren removed.txt added.txt && echo CHANGED>current.txt&& echo ADDED>added.txt" if os.name == "nt"
               else "echo CHANGED > current.txt && echo ADDED > added.txt && rm removed.txt")
    model.replies = deque([tool_reply("shell", "exec_cmd", command=command), {"content": "Fixture done."}])
    model.unexpected.clear()
    sid, events, prompts = None, [], []
    mode = "auto" if decision == "auto" else "ask"
    with send(base, "/api/chat/stream", {"prompt": f"real shell {decision}", "execution_mode": mode}) as response:
        for event, body in stream_events(response):
            if event == "meta":
                sid = body["session_id"]
            if event != "trace":
                continue
            kind = body["kind"]
            events.append(kind)
            if kind["type"] != "tool_approval_requested":
                continue
            name = kind["call"]["name"]
            prompts.append(name)
            require(snapshot() == original, "real project changed before publication")
            answer = "allow_once"
            if name == "publish_command":
                files = {item["path"]: item for item in kind["preview"]["files"]}
                require(set(files) == set(original), f"unexpected publication paths: {list(files)}")
                for filename, file in files.items():
                    require(file["before"] == expected_text(original[filename]), "incorrect before text")
                    require(file["after"] == expected_text(changed[filename]), f"incorrect after text: {filename} {file['after']!r}")
                    require(file["before_sha256"] == digest(original[filename]), "incorrect before hash")
                    require(file["after_sha256"] == digest(changed[filename]), "incorrect after hash")
                if decision == "deny":
                    answer = "deny"
                if decision == "conflict":
                    (project / "current.txt").write_bytes(b"manual")
            if name == "publish_command" and decision == "cancel":
                result = post(f"/api/sessions/{sid}/abort", {})
                require(result["aborted"], "could not cancel command publication")
            else:
                post(f"/api/sessions/{sid}/approve", {"request_id": kind["request_id"], "decision": answer})
    results = [k["result"] for k in events if k["type"] == "tool_call_completed" and k["result"]["tool_name"] == "exec_cmd"]
    require(prompts == ([] if mode == "auto" else ["exec_cmd", "publish_command"]),
            f"unexpected command approvals: {prompts}; {results}")
    checkpoints = [k["path"] for k in events if k["type"] == "checkpoint_created"]
    if decision == "cancel":
        require(any(k["type"] == "run_aborted" for k in events), "aborted publication has no final receipt")
        require(snapshot() == original and not checkpoints, "cancelled publication touched the project")
        require(not any(item["ok"] for item in results), "cancelled publication reported success")
        print("PASS cancellation during write-back review preserved all original files", flush=True)
        return
    accepted = decision in ("allow", "auto")
    require(len(results) == 1 and results[0]["ok"] == accepted, f"unexpected command outcome: {results}")
    require(not model.replies and not model.unexpected, "unexpected model call")
    if accepted:
        require(snapshot() == changed, f"unexpected command output: {snapshot()}")
        require(sorted(checkpoints) == sorted(changed), f"incomplete checkpoints: {checkpoints}")
        endpoint = f"/api/sessions/{sid}/recovery"
        turn = post(endpoint)["turns"][0]
        plan = post(endpoint + "/preview", {"turn_event_id": turn["event_id"]})
        result = post(endpoint, {"head_event_id": plan["head_event_id"], "mode": "files",
                                 "selections": [{"checkpoint_id": f["checkpoint_id"], "token": f["token"]}
                                                for f in plan["files"]]})
        require(result["restored_files"] == 3 and snapshot() == original, "command rewind failed")
    else:
        if decision == "conflict":
            original["current.txt"] = b"manual"
        require(not checkpoints and snapshot() == original, f"failed approval wrote files: {snapshot()}")
    print(f"PASS isolated command review and file checkpoints ({decision})", flush=True)


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    binary = parser.parse_args().bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-approval-preview-") as temporary, \
            ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model:
        model.requests, model.unexpected, model.replies, model.callback = [], [], deque(), None
        thread = Thread(target=model.serve_forever, daemon=True)
        thread.start()
        root = Path(temporary).resolve()
        # Reuse the credential-free environment and fixture conventions from verify-offline.
        fixture = OfflineChecks(binary, root, model, 30)
        project = fixture.workspace("project")
        (root / ".lizi").mkdir()
        write_json(root / ".lizi" / "config.json", {
            "active_profile_id": "fixture", "max_steps": 8,
            "execution_mode": "ask", "sandbox_mode": "local_guarded", "repo_map_enabled": False,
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
                    with send(base, "/api/health") as response:
                        require(response.status == 200, "local health check failed")
                    break
                except URLError:
                    require(process.poll() is None and time.monotonic() < deadline, "local service did not start")
                    time.sleep(0.1)
            original = "\ufeff[A]\r\nflag=0\r\n# 中文注释\n[B]\r\nflag=0\r\n".encode("utf-8")
            check_case(base, model, project, "unique target preserves BOM and mixed line endings",
                       {"path": "unique.txt", "target": "[B]\nflag=0", "replacement": "[B]\nflag=1"},
                       original, original.replace(b"[B]\r\nflag=0", b"[B]\r\nflag=1"))
            check_case(base, model, project, "multiple edits against one snapshot",
                       {"path": "multiple.txt", "edits": [{"target": "first", "replacement": "FIRST"},
                                                           {"target": "last", "replacement": "LAST"}]},
                       b"first\nmiddle\nlast\n", b"FIRST\nmiddle\nLAST\n")
            # Full preview also covers the end of a large file without truncating it.
            large = ("<img src=x onerror=alert(1)>\n" + "unchanged\n" * 2500 + "END\n").encode("utf-8")
            check_case(base, model, project, "whole-file overwrite and complete long new text",
                       {"path": "whole.txt", "full_content": large.decode("utf-8")}, b"old\n", large)
            check_case(base, model, project, "empty new file", {"path": "created.txt", "full_content": ""}, None, b"")
            check_case(base, model, project, "no byte changes", {"path": "same.txt", "full_content": "same\n"},
                       b"same\n", b"same\n")
            check_case(base, model, project, "manual edit after preview rejects stale approval",
                       {"path": "race.txt", "full_content": "proposed\n"}, b"original\n", b"proposed\n",
                       conflict=b"manual\n")
            check_case(base, model, project, "denied proposal leaves file intact",
                       {"path": "denied.txt", "full_content": "proposed\n"}, b"original\n", b"proposed\n", deny=True)
            check_case(base, model, project, "ambiguous target preview fails without write",
                       {"path": "ambiguous.txt", "target": "flag=0", "replacement": "flag=1"},
                       original, None, error="2 matches")
            for decision in ("deny", "allow", "conflict", "auto", "cancel"):
                command_case(base, model, project, decision)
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
