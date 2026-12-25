"""Exercise the P0 through P3 CLI contracts with an existing binary and Python 3.

Usage: python scripts/verify-offline.py --bin ./target/debug/lizi
All workspaces are disposable. The only HTTP endpoint is a scripted loopback mock.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
from collections import deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread


DONE = {"content": "Done."}
SECRET = "synthetic-password-not-for-export"
ORIGINAL = f"SERVICE=lizi-core\nSTATUS=BROKEN\npassword={SECRET}\n"
FIXED = ORIGINAL.replace("STATUS=BROKEN", "STATUS=FIXED")
CRLF_FIXTURE = "\ufeff[A]\r\nflag=0\r\n# 保留中文备注\r\n[B]\r\nflag=0\r\n"


class CheckFailed(Exception):
    pass


def require(condition, detail):
    if not condition:
        raise CheckFailed(detail)


def write_json(path, value):
    path.write_text(json.dumps(value), encoding="utf-8")


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def trace_path(workspace):
    traces = sorted((workspace / ".lizi" / "sessions").glob("*/trace.jsonl"))
    require(len(traces) == 1, f"{workspace.name}: expected one session trace, got {len(traces)}")
    return traces[0]


def read_events(path):
    return [json.loads(line)["kind"] for line in path.read_text(encoding="utf-8").splitlines()]


def events_of(events, kind):
    return [event for event in events if event["type"] == kind]


def tool_reply(call_id, name, **arguments):
    return {
        "content": "",
        "tool_calls": [{
            "id": call_id,
            "type": "function",
            "function": {"name": name, "arguments": json.dumps(arguments)},
        }],
    }


def mock_response(message=None, *, status=200, usage=None, headers=None):
    if status == 200:
        body = {
            "choices": [{"message": {"role": "assistant", **message}}],
            "usage": usage if usage is not None else {"prompt_tokens": 30, "completion_tokens": 10},
        }
    else:
        body = {"error": "offline synthetic model error"}
    return status, body, headers or {}


def paired_tool_calls(messages):
    """Validate the on-wire order as well as the one-to-one tool ID mapping."""
    seen, pending = set(), set()
    for message in messages:
        if message["role"] == "tool":
            call_id = message.get("tool_call_id")
            require(call_id in pending, f"orphan or duplicate tool result {call_id!r}")
            pending.remove(call_id)
        else:
            require(not pending, f"missing results before the next message: {sorted(pending)}")
            for call in message.get("tool_calls") or []:
                call_id = call["id"]
                require(call_id not in seen, f"duplicate tool call {call_id!r}")
                seen.add(call_id)
                pending.add(call_id)
    require(not pending, f"missing results at the end of the request: {sorted(pending)}")
    return seen


class MockHandler(BaseHTTPRequestHandler):
    def setup(self):
        self.request.settimeout(5)
        super().setup()

    def log_message(self, *args):
        pass

    def do_POST(self):
        mock = self.server
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        mock.requests.append(request)
        if self.path != "/v1/chat/completions" or (not mock.replies and mock.callback is None):
            mock.unexpected.append(self.path)
            status, body, headers = mock_response(status=400)
        else:
            reply = mock.callback if mock.callback is not None else mock.replies.popleft()
            try:
                if callable(reply):
                    reply = reply(request)
                status, body, headers = mock_response(reply) if isinstance(reply, dict) else reply
            except (CheckFailed, OSError, ValueError, KeyError, TypeError) as exc:
                mock.unexpected.append(str(exc))
                status, body, headers = mock_response(status=400)
        payload = json.dumps(body).encode("utf-8")
        self.send_response(status)
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


class OfflineChecks:
    def __init__(self, binary, root, mock, timeout):
        self.binary = binary
        self.root = root
        self.mock = mock
        self.timeout = timeout
        self.model_args = (
            "--provider", "openai", "--model", "offline-fixture",
            "--api-base", f"http://127.0.0.1:{mock.server_port}/v1",
            "--api-key", "offline-placeholder",
        )
        home = root / "home"
        temp = root / "temp"
        home.mkdir()
        temp.mkdir()
        # Preserve OS and command lookup settings without inheriting provider credentials,
        # proxies, shell startup files, or the user's application data paths.
        system = {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "SYSTEMDRIVE", "LANG", "LC_ALL"}
        self.env = {key: value for key, value in os.environ.items() if key.upper() in system}
        self.env.update({key: str(home) for key in (
            "HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
        )})
        self.env.update({key: str(temp) for key in ("TMP", "TEMP", "TMPDIR")})
        self.env["NO_PROXY"] = "127.0.0.1,localhost"

    def workspace(self, name, verifier=None):
        path = self.root / name
        path.mkdir()
        if verifier is not None:
            store = path / ".lizi"
            store.mkdir()
            write_json(store / "config.json", {
                "active_profile_id": "mock",
                "max_steps": 16,
                "profiles": [],
                "execution_mode": "ask",
                "sandbox_mode": "local_guarded",
                "auto_verify_command": verifier,
            })
        return path

    def cli(self, workspace, *args, expected_exit=0):
        cmd = [str(self.binary), "--workspace", str(workspace), *map(str, args)]
        # v1 compatibility cases intentionally verify the two-attempt baseline.
        if args and args[0] == "run" and "--autonomy" not in args:
            cmd.extend(["--autonomy", "basic"])
        try:
            outcome = subprocess.run(
                cmd, cwd=workspace, env=self.env, stdin=subprocess.DEVNULL,
                capture_output=True, encoding="utf-8", errors="replace", timeout=self.timeout,
            )
        except subprocess.TimeoutExpired:
            raise CheckFailed(f"{workspace.name}/{args[0]} exceeded {self.timeout:g}s") from None
        allowed = outcome.returncode != 0 if expected_exit is None else outcome.returncode == expected_exit
        expected = "nonzero" if expected_exit is None else expected_exit
        require(allowed, f"{workspace.name}/{args[0]}: expected exit {expected}, got {outcome.returncode}\n"
                f"stdout: {outcome.stdout[-1800:]}\nstderr: {outcome.stderr[-1800:]}")
        return outcome

    def with_mock(self, workspace, replies, *args, expected_exit=0):
        self.mock.requests.clear()
        self.mock.unexpected.clear()
        self.mock.callback = replies if callable(replies) else None
        self.mock.replies = deque() if self.mock.callback else deque(replies)
        try:
            outcome = self.cli(workspace, *args, *self.model_args, expected_exit=expected_exit)
        finally:
            self.mock.callback = None
        require(not self.mock.unexpected, f"{workspace.name}: mock rejected {self.mock.unexpected}")
        require(not self.mock.replies, f"{workspace.name}: {len(self.mock.replies)} mock responses were unused")
        return outcome

    def check_status(self, workspace, outcome, expected):
        events = read_events(trace_path(workspace))
        finished = events_of(events, "turn_completed")
        statuses = [event.get("status") for event in finished]
        require(statuses == [expected], f"{workspace.name}: expected trace status {expected}, got {statuses}")
        label = "".join(word.title() for word in expected.split("_"))
        require(f"status={label}" in outcome.stdout, f"{workspace.name}: CLI status {label} missing")
        return events

    def check_default_ask(self):
        path = self.workspace("first-run")
        reply = tool_reply("edit", "apply_patch", path="denied.txt", full_content="denied")
        self.with_mock(path, [reply, DONE], "run", "Try an offline write without granting approval.",
                       expected_exit=5)
        require(not (path / "denied.txt").exists(), "first-run Ask allowed an unapproved write")
        events = read_events(trace_path(path))
        requested = events_of(events, "tool_approval_requested")
        resolved = events_of(events, "tool_approval_resolved")
        require(len(requested) == len(resolved) == 1
                and requested[0]["request_id"] == resolved[0]["request_id"]
                and resolved[0]["decision"] == "deny", "first-run Ask did not record a matching denial")

    def check_child_ask(self):
        path = self.workspace("child-ask")
        replies = [tool_reply("spawn", "spawn_subagent", task="Write denied.txt", read_only=False),
                   tool_reply("edit", "apply_patch", path="denied.txt", full_content="denied"), DONE, DONE]
        self.with_mock(path, replies, "run", "Delegate the fixture write.", "--mode", "ask", expected_exit=5)
        require(not (path / "denied.txt").exists(), "the Ask child wrote without approval")
        traces = (path / ".lizi" / "sessions").glob("*/trace.jsonl")
        events = [event for trace in traces for event in read_events(trace)]
        requested = [event for event in events_of(events, "tool_approval_requested")
                     if event["call"]["name"] == "apply_patch"]
        denied = {event["request_id"] for event in events_of(events, "tool_approval_resolved")
                  if event["decision"] == "deny"}
        require(requested and all(event["request_id"] in denied for event in requested),
                "the parent Ask approval channel did not deny the child's write")

    def check_verification(self):
        path = self.workspace("verify-command-write", "exit 0")
        command = (">exec.txt echo changed" if os.name == "nt"
                   else "printf '%s\\n' changed > exec.txt")
        outcome = self.with_mock(path, [tool_reply("exec", "exec_cmd", command=command), DONE],
                                 "run", "Write the verification fixture via the command tool.", "--mode", "auto")
        require((path / "exec.txt").read_text(encoding="utf-8").strip() == "changed",
                "the command tool did not create the expected fixture")
        events = self.check_status(path, outcome, "verified")
        checks = events_of(events, "verifier_completed")
        require(len(checks) == 1 and checks[0]["passed"] is True,
                "an exec_cmd modification did not trigger a successful verifier")

        marker = "offline-verification-failure"
        path = self.workspace("verify-fails-twice", f"echo {marker} & exit /b 1" if os.name == "nt" else f"echo {marker}; exit 1")
        replies = [tool_reply("edit-1", "apply_patch", path="bad.txt", full_content="first failure"), DONE,
                   tool_reply("edit-2", "apply_patch", path="bad.txt", full_content="second failure"), DONE]
        outcome = self.with_mock(path, replies, "run", "Try two edits against a failing verifier.",
                                 "--mode", "auto", expected_exit=3)
        events = self.check_status(path, outcome, "verification_failed")
        checks = events_of(events, "verifier_completed")
        require([(item["attempt"], item["passed"]) for item in checks] == [(1, False), (2, False)],
                "verification did not fail on both attempts")
        require(marker in checks[-1]["output"], "the final verifier failure output was lost")
        require((path / "bad.txt").read_text(encoding="utf-8") == "second failure", "second edit did not run")

    def check_budget(self):
        path = self.workspace("step-budget", "exit 0")
        reply = tool_reply("edit", "apply_patch", path="pending.txt", full_content="pending verification")
        outcome = self.with_mock(path, [reply], "run", "Edit a fixture and continue.", "--mode", "auto", "--max-steps", 1,
                                 expected_exit=4)
        events = self.check_status(path, outcome, "budget_exhausted")
        require(len(events_of(events, "budget_guard_triggered")) == 1, "missing budget guard event")
        require((path / "pending.txt").is_file(), "the edit did not happen before the budget stop")

    def check_rewind(self):
        path = self.workspace("rewind-source")
        bug = path / "bug.txt"
        bug.write_bytes(ORIGINAL.encode("utf-8"))
        outcome = self.cli(path, "run", "Inspect bug.txt and fix the status defect.",
                           "--provider", "mock", "--mode", "auto")
        require(bug.read_bytes() == FIXED.encode("utf-8"), "Mock did not make the expected surgical fix")
        events = self.check_status(path, outcome, "unverified")
        trace = trace_path(path)
        session_id = trace.parent.name

        checkpoints = events_of(events, "checkpoint_created")
        require(len(checkpoints) == 1, "repair run should record one checkpoint")
        checkpoint = checkpoints[0]["checkpoint_id"]
        self.cli(path, "rewind", session_id, checkpoint)
        require(bug.read_bytes() == ORIGINAL.encode("utf-8"), "rewind did not restore the exact original bytes")
        rewound = events_of(read_events(trace), "checkpoint_rewound")
        require(len(rewound) == 1 and rewound[0]["checkpoint_id"] == checkpoint
                and rewound[0]["restored_files"] == 1, "rewind did not append the matching event")

    def check_patch_matching(self):
        path = self.workspace("patch-crlf")
        file = path / "开发 设置.ini"
        original = CRLF_FIXTURE.encode("utf-8")
        file.write_bytes(original)
        intermediate = []

        def after_duplicate(_request):
            intermediate.append(file.read_bytes())
            return tool_reply("unique", "apply_patch", path=file.name,
                              target="[B]\nflag=0", replacement="[B]\nflag=1")

        duplicate = tool_reply("duplicate", "apply_patch", path=file.name, target="flag=0", replacement="flag=9")
        outcome = self.with_mock(path, [duplicate, after_duplicate, DONE],
                                 "run", "Edit only the unique section in the fixture.", "--mode", "auto")
        events = self.check_status(path, outcome, "unverified")
        results = [event["result"] for event in events_of(events, "tool_call_completed")]
        require([(r["call_id"], r["ok"]) for r in results] == [("duplicate", False), ("unique", True)],
                "duplicate target was accepted or the unique LF target was rejected")
        require(intermediate == [original], "the rejected duplicate edit changed bytes")
        expected = CRLF_FIXTURE.replace("[B]\r\nflag=0", "[B]\r\nflag=1").encode("utf-8")
        require(file.read_bytes() == expected, "the unique edit did not preserve the UTF-8 BOM, CRLF and other bytes")

    def check_multiple_edits(self):
        path = self.workspace("patch-multiple")
        file = path / "multi.txt"
        original = b"first=old\nkeep this line\nsecond=old\n"
        file.write_bytes(original)
        first = {"target": "first=old", "replacement": "first=new"}
        missing = {"target": "second=absent", "replacement": "second=new"}
        second = {"target": "second=old", "replacement": "second=new"}
        intermediate = []

        def after_rejected_batch(_request):
            intermediate.append(file.read_bytes())
            return tool_reply("valid", "apply_patch", path=file.name, edits=[first, second])

        rejected = tool_reply("invalid", "apply_patch", path=file.name, edits=[first, missing])
        outcome = self.with_mock(path, [rejected, after_rejected_batch, DONE],
                                 "run", "Perform two edits together.", "--mode", "auto")
        events = self.check_status(path, outcome, "unverified")
        results = [event["result"] for event in events_of(events, "tool_call_completed")]
        require([(r["call_id"], r["ok"]) for r in results] == [("invalid", False), ("valid", True)],
                "a missing hunk did not reject the whole batch or the corrected batch failed")
        require(intermediate == [original], "a rejected group of edits partially modified the file")
        require(file.read_bytes() == b"first=new\nkeep this line\nsecond=new\n", "both valid edits were not applied")
        require(len(events_of(events, "checkpoint_created")) == 1, "a multi-edit write should make one checkpoint")

    def check_external_changes(self):
        path = self.workspace("manual-edit")
        file = path / "work.txt"
        original = b"status=old\nnote=before\n"
        manual = b"status=old\nnote=manual\n"
        file.write_bytes(original)

        def after_read(_request):
            timestamp = file.stat()
            file.write_bytes(manual)
            os.utime(file, ns=(timestamp.st_atime_ns, timestamp.st_mtime_ns))
            # The target still matches and neither the file size nor mtime changes.
            return tool_reply("conflict", "apply_patch", path=file.name,
                              target="status=old", replacement="status=new")

        self.with_mock(path, [tool_reply("read", "read_file", path=file.name), after_read, DONE],
                       "run", "Read and edit the fixture.", "--mode", "auto")
        events = read_events(trace_path(path))
        results = [event["result"] for event in events_of(events, "tool_call_completed")]
        require([(r["call_id"], r["ok"]) for r in results] == [("read", True), ("conflict", False)],
                "apply_patch accepted an external edit after read_file")
        require(file.read_bytes() == manual, "the external edit was overwritten")

        path = self.workspace("manual-rewind")
        file = path / "work.txt"
        file.write_bytes(original)
        change = tool_reply("change", "apply_patch", path=file.name, target="status=old", replacement="status=new")
        self.with_mock(path, [change, DONE], "run", "Edit the checkpoint fixture.", "--mode", "auto")
        trace = trace_path(path)
        events = read_events(trace)
        checkpoints = events_of(events, "checkpoint_created")
        require(file.read_bytes() == original.replace(b"status=old", b"status=new") and len(checkpoints) == 1,
                "rewind conflict test did not first record a successful write and checkpoint")
        manual = manual.replace(b"status=old", b"status=new")
        timestamp = file.stat()
        file.write_bytes(manual)
        os.utime(file, ns=(timestamp.st_atime_ns, timestamp.st_mtime_ns))
        self.cli(path, "rewind", trace.parent.name, checkpoints[0]["checkpoint_id"], expected_exit=None)
        require(file.read_bytes() == manual, "rewind overwrote the manual edit")
        require(not events_of(read_events(trace), "checkpoint_rewound"), "rewind recorded success despite conflict")

    def check_large_tool_group(self):
        path = self.workspace("compaction-tools")
        (path / "read.txt").write_bytes(b"offline fixture for parallel reads\n")
        call_ids = {f"batch_{index}" for index in range(11)}
        marker = "OFFLINE-LARGE-GROUP-END"
        batch = {
            "content": "Z" * (160_000 - len(marker)) + marker,
            "tool_calls": [tool_reply(call_id, "read_file", path="read.txt")["tool_calls"][0]
                           for call_id in sorted(call_ids)],
        }

        def response(request):
            if not request.get("tools"):
                return {"content": "Earlier work issued eleven reads of the offline fixture."}
            return batch if len(self.mock.requests) == 1 else DONE

        outcome = self.with_mock(path, response, "run", "Inspect the eleven parallel reads.", "--mode", "auto")
        events = self.check_status(path, outcome, "unverified")
        compactions = events_of(events, "compaction_performed")
        require(compactions and compactions[-1]["summary"].strip(), "160,000 characters did not trigger compaction")
        read_results = [event["result"] for event in events_of(events, "tool_call_completed")
                        if event["result"]["tool_name"] == "read_file"]
        require(len(read_results) == 11 and {result["call_id"] for result in read_results} == call_ids
                and all(result["ok"] for result in read_results), "the mock did not exercise all eleven reads")
        requests = self.mock.requests
        for request in requests:
            paired_tool_calls(request["messages"])
        require(len(requests) >= 2 and requests[-1].get("tools"), "no normal model request followed compression")
        last = requests[-1]
        retained = paired_tool_calls(last["messages"])
        require(retained == call_ids or not retained, "compaction retained only a subset of the original tool batch")
        if not retained:
            references = re.findall(r"artifact_id=(art_[\w-]+)", json.dumps(last["messages"]))
            directory = trace_path(path).parent / "artifacts"
            require(any((directory / f"{ref}.txt").is_file() and
                        marker in (directory / f"{ref}.txt").read_text(encoding="utf-8") for ref in references),
                    "the summarized group lacked a model-visible reference to its original content")

    def check_retry_and_cache(self):
        path = self.workspace("retry-cache")
        retry = mock_response(status=503, headers={"Retry-After": "0"})
        success = mock_response(DONE, usage={
            "prompt_tokens": 1_000, "prompt_tokens_details": {"cached_tokens": 600}, "completion_tokens": 20,
        })
        outcome = self.with_mock(path, [retry, success], "run", "Exercise an offline provider retry.", "--mode", "auto")
        require(len(self.mock.requests) == 2 and self.mock.requests[0] == self.mock.requests[1],
                "HTTP 503 was not retried with the original model request")
        events = self.check_status(path, outcome, "unverified")
        responses = events_of(events, "llm_response")
        require(len(responses) == 1 and not events_of(events, "error"), "retry did not recover the model step")
        usage = responses[0]["usage"]
        counts = tuple(usage.get(field) for field in (
            "raw_input_tokens", "input_tokens", "cache_read_tokens", "output_tokens",
        ))
        require(counts == (1_000, 400, 600, 20), f"unexpected cached and uncached token counts: {counts}")
        require("cache_read=600 (60%)" in outcome.stdout, "CLI did not report a 60% cache hit rate")


    def check_repeated_patch_failure(self):
        path = self.workspace("repeated-patch-failure")
        fixture = path / "repair.txt"
        original = b"enabled=false\n"
        fixture.write_bytes(original)
        edits = [tool_reply(call_id, "apply_patch", path=fixture.name,
                            target="missing-target", replacement="enabled=true")
                 for call_id in ("attempt-one", "attempt-two")]
        outcome = self.with_mock(path, edits, "run", "Repair the fixture with the same edit.",
                                 "--mode", "auto", expected_exit=None)
        require(len(self.mock.requests) == 2, "the runtime did not stop after the second patch failure")
        events = self.check_status(path, outcome, "error")
        results = [event["result"] for event in events_of(events, "tool_call_completed")]
        require([(item["call_id"], item["tool_name"], item["ok"]) for item in results] == [
            ("attempt-one", "apply_patch", False), ("attempt-two", "apply_patch", False),
        ], f"the trace lacked both failed patch attempts: {results}")
        require(fixture.read_bytes() == original and not events_of(events, "checkpoint_created"),
                "the repeated failed patch changed the fixture or created a checkpoint")
        require(all("target text not found" in item["content"].lower() for item in results),
                "the two patch attempts did not fail because of the missing target")
        terminal_answer = events_of(events, "turn_completed")[0]["final_answer"]
        for channel, message in (("trace", terminal_answer), ("CLI", outcome.stdout)):
            require(re.search(r"target text not found", message, re.IGNORECASE)
                    and re.search(r"\b(?:diff|changes?)\b|差异|变更", message, re.IGNORECASE)
                    and re.search(r"\brepro(?:duce|duction)?\b|复现", message, re.IGNORECASE),
                    f"{channel} lacks the failure, workspace diff or reproduction details: {message[-1200:]}")

    def check_parallel_write_children_rejected(self):
        path = self.workspace("parallel-write-children")
        filenames = ("first-child.txt", "second-child.txt")
        call_ids = ("write-first", "write-second")
        batch = {"content": "", "tool_calls": [
            tool_reply(call_id, "spawn_subagent", task=f"Write {filename}.",
                       read_only=False)["tool_calls"][0]
            for call_id, filename in zip(call_ids, filenames)
        ]}
        outcome = self.with_mock(path, [batch, DONE], "run", "Request two concurrent fixture writers.",
                                 "--mode", "auto")
        require(len(self.mock.requests) == 2, "a concurrent writer made a model request")
        require("spawn_subagent" in {tool["function"]["name"] for tool in self.mock.requests[0].get("tools", [])},
                "normal mode did not advertise the subagent tool")
        events = self.check_status(path, outcome, "unverified")
        results = [event["result"] for event in events_of(events, "tool_call_completed")]
        require(len(results) == 2 and {result["call_id"] for result in results} == set(call_ids)
                and all(result["tool_name"] == "spawn_subagent" and result["ok"] is False for result in results),
                f"both parallel writable subagent calls were not rejected: {results}")
        require(not events_of(events, "subagent_started") and not any((path / name).exists() for name in filenames),
                "the runtime launched a concurrent writer or wrote its fixture")


    def check_terminal(self):
        """An interactive command must see a terminal, prompt, consume input and exit."""
        import time
        path = self.workspace("interactive-pty")
        if os.name == "nt":
            command = "set /p LIZI-ANSWER=LIZI-PROMPT: & set LIZI-ANSWER & exit /b 0"
        else:
            command = "printf 'LIZI-PROMPT: '; IFS= read -r value; printf 'LIZI-ANSWER=%s\\n' \"$value\""
        state = {"id": "", "sent": False, "found": False}

        def respond(request):
            step = len(self.mock.requests)
            if step == 1:
                return tool_reply("start", "bg_exec", pty=True, command=command)
            message = request["messages"][-1]["content"]
            if not state["id"]:
                match = re.search(r"proc_id: (proc_[a-z0-9]+)", message)
                require(match is not None, f"failed to open terminal: {message[:350]}")
                state["id"] = match[1]
            if "LIZI-ANSWER=42" in message and "exit_code: 0" in message:
                state["found"] = True
                return DONE
            if not state["sent"] and "LIZI-PROMPT" in message.partition("--- logs")[2]:
                state["sent"] = True
                return tool_reply("input", "bg_input", proc_id=state["id"], text="42", append_enter=True)
            if "running: false" in message:
                raise CheckFailed(f"terminal exited without expected result: {message[-420:]}")
            time.sleep(0.20)
            return tool_reply(f"poll-{step}", "bg_logs", proc_id=state["id"])
        outcome = self.with_mock(path, respond, "run", "Use one local interactive terminal.",
                                 "--mode", "auto", "--max-steps", "50")
        require(state["sent"] and state["found"], "terminal prompt, input or line delivery failed")
        self.check_status(path, outcome, "unverified")



def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bin", type=Path, required=True, help="Path to an already built lizi executable")
    parser.add_argument("--timeout", type=float, default=30, help="Timeout per CLI invocation in seconds")
    parser.add_argument("--through", choices=("p0", "p1", "p2", "p3"), default="p3",
                        help="Latest milestone to check (default: p3)")
    args = parser.parse_args()
    binary = args.bin.expanduser().resolve()
    if not binary.is_file():
        parser.error(f"lizi executable not found: {binary}")
    if not 0 < args.timeout < float("inf"):
        parser.error("--timeout must be positive and finite")

    with tempfile.TemporaryDirectory(prefix="lizi-offline-") as directory, \
            ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as mock:
        mock.requests = []
        mock.unexpected = []
        mock.replies = deque()
        mock.callback = None
        thread = Thread(target=mock.serve_forever, daemon=True)
        thread.start()
        checks = OfflineChecks(binary, Path(directory).resolve(), mock, args.timeout)
        cases = (
            ("First-run noninteractive Ask", checks.check_default_ask),
            ("Child write under parent Ask", checks.check_child_ask),
            ("Mutation verification and terminal status", checks.check_verification),
            ("Step budget exhaustion", checks.check_budget),
            ("File repair and rewind", checks.check_rewind),
        )
        if args.through in ("p1", "p2", "p3"):
            cases += (
                ("Duplicate and unique targets in UTF-8 BOM / CRLF files", checks.check_patch_matching),
                ("Atomic multi-edit patch", checks.check_multiple_edits),
                ("Manual edit protection for apply_patch and rewind", checks.check_external_changes),
                ("Compaction of an eleven-call tool group", checks.check_large_tool_group),
                ("HTTP 503 retry and 60% prompt cache accounting", checks.check_retry_and_cache),
            )
        if args.through in ("p2", "p3"):
            cases += (
                ("Stop after two unchanged patch failures", checks.check_repeated_patch_failure),
                ("Parallel writable subagents are rejected", checks.check_parallel_write_children_rejected),
            )
        if args.through == "p3":
            cases += (("Interactive PTY prompt, input and exit", checks.check_terminal),)
        failures = 0
        try:
            for label, check in cases:
                try:
                    check()
                except (CheckFailed, OSError, ValueError, KeyError) as exc:
                    failures += 1
                    print(f"FAIL {label}: {exc}", file=sys.stderr, flush=True)
                else:
                    print(f"PASS {label}", flush=True)
        finally:
            mock.shutdown()
            thread.join()
    print(f"{len(cases) - failures}/{len(cases)} offline checks passed.")
    return bool(failures)


if __name__ == "__main__":
    sys.exit(main())
