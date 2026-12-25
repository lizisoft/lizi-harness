"""Exercise adaptive scheduling and continuity against a built Lizi binary.

Only synthetic workspaces, placeholder credentials and a loopback model are used.
Example: python -I -B -X utf8 scripts/verify-autonomy.py --bin dist/lizi.exe
"""

import argparse
import os
import runpy
import sys
import tempfile
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread


offline = runpy.run_path(str(Path(__file__).with_name("verify-offline.py")))
Checks, MockHandler = offline["OfflineChecks"], offline["MockHandler"]
require, read_events, trace_path = offline["require"], offline["read_events"], offline["trace_path"]
events_of, tool, paired = offline["events_of"], offline["tool_reply"], offline["paired_tool_calls"]
DONE = {"content": "Fixture complete."}


def configure(path, **autonomy):
    store = path / ".lizi"
    store.mkdir(exist_ok=True)
    config_file = store / "config.json"
    config = offline["read_json"](config_file) if config_file.exists() else {}
    config.update({
        "active_profile_id": "mock",
        "profiles": [],
        "execution_mode": "ask",
        "max_steps": 20,
        "autonomy": {"mode": "adaptive", **autonomy},
    })
    offline["write_json"](config_file, config)


def extension_pairs(events):
    return [(e["previous_limit"], e["new_limit"]) for e in events_of(events, "autonomy_budget_extended")]


def exposed(request, name):
    return any(t["function"]["name"] == name for t in request.get("tools", []))


def check_budgets(checks):
    path = checks.workspace("novel-progress")
    configure(path, initial_steps=2, step_extension=2)
    for i in range(5):
        (path / f"file{i}.txt").write_text(f"synthetic record {i}", encoding="utf-8")
    replies = [tool(f"read{i}", "read_file", path=f"file{i}.txt") for i in range(5)]
    output = checks.with_mock(path, replies, "run", "Read the fixture files.", "--autonomy", "adaptive",
                              "--max-steps", 5, "--mode", "plan", expected_exit=4)
    events = checks.check_status(path, output, "budget_exhausted")
    require(extension_pairs(events) == [(2, 4), (4, 5)], "adaptive extensions did not respect the hard limit")
    require(len(events_of(events, "llm_response")) == 5, "explicit hard step limit not respected")

    path = checks.workspace("stale-progress")
    configure(path, initial_steps=2, step_extension=2)
    (path / "same.txt").write_text("same result", encoding="utf-8")
    replies = [tool(f"read{i}", "read_file", path="same.txt") for i in range(5)]
    output = checks.with_mock(path, replies, "run", "Inspect the same record.", "--autonomy", "adaptive",
                              "--max-steps", 20, "--mode", "plan", expected_exit=4)
    events = checks.check_status(path, output, "budget_exhausted")
    require(len(events_of(events, "llm_response")) == 5, "repeated identical reads kept spending")
    require(extension_pairs(events) == [(2, 4), (4, 5)], "stale work was not given one reconsideration")
    require("没有取得新结果" in events_of(events, "budget_guard_triggered")[-1]["reason"],
            "stalled run did not report concrete reason")

    path = checks.workspace("basic-comparison")
    configure(path, initial_steps=2, step_extension=2)
    (path / "same.txt").write_text("same result", encoding="utf-8")
    output = checks.with_mock(path, replies, "run", "Read fixture.", "--autonomy", "basic",
                              "--max-steps", 5, "--mode", "plan", expected_exit=4)
    events = checks.check_status(path, output, "budget_exhausted")
    require(not extension_pairs(events) and not exposed(checks.mock.requests[0], "update_task_plan"),
            "basic mode unexpectedly invoked adaptive features")


def check_planning(checks):
    path = checks.workspace("plan-continuation")
    configure(path, initial_steps=2, step_extension=2)
    first = {"goal": "Inspect fixture", "steps": [{"id": "review", "task": "Read primary", "status": "pending"}]}
    output = checks.with_mock(path, [tool("plan-1", "update_task_plan", **first)], "run", "Inspect fixture.",
                              "--autonomy", "adaptive", "--max-steps", 1, "--mode", "auto", expected_exit=4)
    events = checks.check_status(path, output, "budget_exhausted")
    require(exposed(checks.mock.requests[0], "update_task_plan"), "adaptive mode did not expose optional planning")
    require(any(r["result"]["ok"] for r in events_of(events, "tool_call_completed")),
            "plan update lacked a successful durable receipt")
    session = trace_path(path).parent.name
    revised = {
        "goal": "Inspect fixture",
        "steps": [{"id": "review", "task": "Read alternate", "status": "blocked", "evidence": "Missing fixture"}],
        "revision_reason": "Primary source missing",
    }

    def replan(request):
        paired(request["messages"])
        require(any("Current model working plan" in m["content"] and "Read primary" in m["content"]
                    for m in request["messages"] if isinstance(m.get("content"), str)),
                "recovered plan was not available after reopening the process")
        return tool("plan-2", "update_task_plan", **revised)

    checks.with_mock(path, [replan, DONE], "run", "--session", session,
                     "--continue-turn", "--autonomy", "adaptive", "--max-steps", 5, "--mode", "auto")
    events = read_events(trace_path(path))
    require(len(events_of(events, "user_message")) == 1 and len(events_of(events, "turn_resumed")) == 1,
            "continuation duplicated original request")
    starts = [e["call"] for e in events_of(events, "tool_call_started") if e["call"]["name"] == "update_task_plan"]
    require([c["arguments"] for c in starts] == [first, revised], "plan history or revision lost")
    require([e["status"] for e in events_of(events, "turn_completed")] == ["budget_exhausted", "unverified"],
            "wrong terminal state after explicit continuation")

    path = checks.workspace("optional-plan")
    checks.with_mock(path, [DONE], "run", "Answer this short question.", "--autonomy", "adaptive")
    events = read_events(trace_path(path))
    require(len(events_of(events, "llm_response")) == 1 and not events_of(events, "tool_call_started"),
            "simple conversation forced an extra planning stage")


def check_verifier(checks):
    command = (
        "if exist pass.txt (exit /b 0) else (echo BROKEN & exit /b 1)" if os.name == "nt"
        else "if [ -f pass.txt ]; then exit 0; else echo BROKEN; exit 1; fi"
    )
    path = checks.workspace("three-revisions", command)
    configure(path, max_verification_attempts=4)
    replies = [tool("edit1", "apply_patch", path="status.txt", full_content="broken-a"), DONE,
               tool("edit2", "apply_patch", path="status.txt", full_content="broken-b"), DONE,
               tool("edit3", "apply_patch", path="pass.txt", full_content="ready"), DONE]
    out = checks.with_mock(path, replies, "run", "Repair the fixture until its check passes.",
                           "--autonomy", "adaptive", "--mode", "auto")
    events = checks.check_status(path, out, "verified")
    actual = [(e["attempt"], e["passed"]) for e in events_of(events, "verifier_completed")]
    require(actual == [(1, False), (2, False), (3, True)], f"unexpected verifier sequence {actual}")
    require((path / "pass.txt").read_text(encoding="utf-8") == "ready", "passing revision was not persisted")


def check_workers(checks):
    path = checks.workspace("read-only-delegation")
    configure(path, max_subagent_depth=2, max_parallel_workers=2)
    calls = 0

    def model(request):
        nonlocal calls
        calls += 1
        paired(request["messages"])
        if calls == 1:
            require(request["model"] == "offline-fixture", "wrong parent model")
            return tool("worker-1", "spawn_subagent", task="level one", read_only=True)
        if calls == 2:
            require(request["model"] == "fixture-worker" and exposed(request, "spawn_subagent"),
                    "read-only worker was not routed or could not delegate")
            require(not exposed(request, "apply_patch"), "read-only worker exposed writes")
            return tool("worker-2", "spawn_subagent", task="level two", read_only=True)
        if calls == 3:
            require(request["model"] == "fixture-worker" and not exposed(request, "spawn_subagent"),
                    "nested worker exceeded depth or missed route")
            require(not exposed(request, "apply_patch"), "nested worker exposed writes")
            return tool("blocked", "apply_patch", path="must-not-write.txt", full_content="prohibited")
        if calls == 4:
            require(any(m["role"] == "tool" and "Plan mode (read-only) blocked" in m["content"]
                        for m in request["messages"]), "hallucinated write was not rejected")
            return {"content": "Nested receipt OK"}
        if calls == 5:
            require(any(m["role"] == "tool" and "Nested receipt OK" in m["content"]
                        for m in request["messages"]), "parent worker did not receive nested result")
            return {"content": "Worker receipt OK"}
        require(calls == 6 and request["model"] == "offline-fixture", "unexpected follow-up request or route")
        require(any(m["role"] == "tool" and "Worker receipt OK" in m["content"]
                    for m in request["messages"]), "root did not receive integrated worker result")
        return DONE

    checks.with_mock(path, model, "run", "Delegate read-only fixture inspection.",
                     "--autonomy", "adaptive", "--mode", "auto", "--worker-model", "fixture-worker")
    require(calls == 6 and not (path / "must-not-write.txt").exists(), "nested read-only policy failed")
    traces = list((path / ".lizi" / "sessions").glob("*/trace.jsonl"))
    all_events = [e for trace in traces for e in read_events(trace)]
    require(len(traces) == 3 and len(events_of(all_events, "subagent_started")) == 2,
            "unexpected nested worker trail")


def check_compaction(checks):
    path = checks.workspace("deterministic-compaction")
    configure(path, semantic_compaction=False, initial_steps=4, step_extension=4)
    for i in range(9):
        (path / f"large{i}.txt").write_text(f"fixture {i}\n" + ("evidence line " * 25 + "\n") * 201,
                                           encoding="utf-8")
    plan = tool("plan", "update_task_plan", goal="Review all fixtures",
                steps=[{"id":"read", "task":"Inspect the nine files", "status":"in_progress"}])
    replies = [plan] + [tool(f"read{i}", "read_file", path=f"large{i}.txt", end_line=201) for i in range(9)]

    def finish(request):
        paired(request["messages"])
        require(any(isinstance(m.get("content"), str) and "Current model working plan" in m["content"]
                    and "Inspect the nine files" in m["content"] for m in request["messages"]),
                "compaction removed the active plan")
        require(any(isinstance(m.get("content"), str) and "Original fixture instruction" in m["content"]
                    for m in request["messages"]), "compaction removed the current request")
        return DONE

    checks.with_mock(path, replies + [finish], "run", "Original fixture instruction: review all nine files.",
                     "--autonomy", "adaptive", "--mode", "plan", "--max-steps", 20,
                     "--context-window", 12000, "--max-output-tokens", 1000)
    events = read_events(trace_path(path))
    require(events_of(events, "compaction_performed"), "fixture did not create any compacted history")
    require(not any(e.get("source", "").startswith("compaction") for e in events_of(events, "auxiliary_usage_recorded")),
            "deterministic compaction made an unexpected auxiliary model request")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--timeout", type=float, default=90)
    args = parser.parse_args()
    binary = args.bin.resolve(strict=True)
    cases = (
        ("adaptive progress, stale guard and basic comparison", check_budgets),
        ("optional planning and durable continuation", check_planning),
        ("verification of successive changed revisions", check_verifier),
        ("nested read-only isolation and worker model route", check_workers),
        ("deterministic context compaction with plan and original request", check_compaction),
    )
    failures = 0
    with tempfile.TemporaryDirectory(prefix="lizi-autonomy-") as folder, \
            ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model:
        model.replies, model.requests, model.unexpected, model.callback = deque(), [], [], None
        worker = Thread(target=model.serve_forever, daemon=True)
        worker.start()
        checks = Checks(binary, Path(folder).resolve(), model, args.timeout)
        try:
            for name, check in cases:
                try:
                    check(checks)
                except (offline["CheckFailed"], OSError, ValueError, KeyError) as exc:
                    failures += 1
                    print(f"FAIL {name}: {exc}", file=sys.stderr, flush=True)
                else:
                    print(f"PASS {name}", flush=True)
        finally:
            model.shutdown()
            worker.join()
    print(f"{len(cases) - failures}/{len(cases)} autonomy checks passed.")
    return bool(failures)


if __name__ == "__main__":
    sys.exit(main())
