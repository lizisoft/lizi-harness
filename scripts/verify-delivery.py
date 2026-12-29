"""Black-box 3.0 delivery and review fixtures with a disposable workspace.

Usage: python -I -B -X utf8 scripts/verify-delivery.py --bin dist/lizi.exe
All model responses are synthetic; commands use only the loopback fixture data.
"""
import argparse
import json
import os
import runpy
import tempfile
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread


support = runpy.run_path(str(Path(__file__).with_name("verify-offline.py")))
require, tool = support["require"], support["tool_reply"]
events_of, paired = support["events_of"], support["paired_tool_calls"]
trace_path, read_events = support["trace_path"], support["read_events"]
SUCCESS_CLAIM = "Everything shipped and fully tested."
DONE = {"content": SUCCESS_CLAIM}


def patch(call_id, path, content):
    return tool(call_id, "apply_patch", path=path, full_content=content)


def plan(*outputs):
    return tool("plan", "update_task_plan", goal="Deliver the requested fixture files", steps=[
        {"id": "one", "task": "Update fixture data", "status": "done"},
        {"id": "two", "task": "Produce requested output", "status": "done"},
    ], outputs=list(outputs))


def exists_command(path):
    # Shell built-ins only: a genuine condition with a portable exit status.
    return (f"if exist {path} (exit /b 0) else (exit /b 1)" if os.name == "nt"
            else f"test -f {path}")


def exec_reply(call_id, command):
    return tool(call_id, "exec_cmd", command=command, timeout_secs=10)


def run(checks, root, replies, status, *, prompt="Deliver the requested fixture updates and validate them.",
        mode="auto", steps=15, session=None, exit_code=None, autonomy="adaptive"):
    codes = {"verified": 0, "unverified": 0, "partial": 6, "verification_failed": 3,
             "budget_exhausted": 4, "aborted": 130, "error": 1}
    options = ["run", prompt, "--mode", mode, "--autonomy", autonomy, "--max-steps", steps]
    before = 0
    if session is not None:
        before = len(read_events(trace_path(root)))
        options.extend(["--session", session])
    output = checks.with_mock(root, replies, *options,
                              expected_exit=codes[status] if exit_code is None else exit_code)
    events = read_events(trace_path(root))[before:]
    terminals = events_of(events, "turn_completed")
    require(len(terminals) == 1 and terminals[0]["status"] == status,
            f"{root.name}: expected terminal {status}, got {terminals}")
    label = "".join(word.title() for word in status.split("_"))
    require(f"status={label}" in output.stdout, f"{root.name}: CLI terminal status differs from trace")
    for request in checks.mock.requests:
        paired(request["messages"])
    return events


def report_of(events, status=None):
    reports = events_of(events, "delivery_report")
    if status is None:
        require(not reports, "ordinary conversation/planning got an unnecessary delivery artifact")
        return None
    require(len(reports) == 1, f"expected one delivery report, got {len(reports)}")
    terminal = events_of(events, "turn_completed")[0]
    require(events.index(reports[0]) < events.index(terminal), "delivery report emitted after terminal completion")
    report = reports[0]["report"]
    require(report["version"] == 1 and report["status"] == status,
            f"expected delivery status {status}, got {report.get('status')}")
    require(report["steps"] == terminal["steps"], "delivery step count differs from actual terminal")
    for field in ("omitted_files", "omitted_checks", "steps", "review_count"):
        require(isinstance(report[field], int) and report[field] >= 0, f"bad delivery counter {field}")
    for field in ("files", "checks", "remaining"):
        require(isinstance(report[field], list), f"bad delivery list {field}")
    require(all(isinstance(item, str) and item.strip() for item in report["remaining"]),
            "remaining items must have meaningful labels")
    for row in report["files"]:
        require(row["operation"] in {"write", "delete", "change"} and
                row["state"] in {"current", "stale", "unknown"}, "bad file delivery row")
        require(isinstance(row["checkpoint_id"], str) and row["checkpoint_id"], "file receipt lacks a checkpoint")
    for row in report["checks"]:
        require(row["status"] in {"passed", "failed", "incomplete", "stale"} and
                isinstance(row["label"], str) and row["label"].strip() and isinstance(row["detail"], str),
                "invalid verification evidence row")
    return report


def files_of(report, events):
    files = {row["path"].replace("\\", "/"): row for row in report["files"]}
    require(len(files) == len(report["files"]), "report duplicated a delivered path")
    checkpoints = {row["path"].replace("\\", "/"): row["checkpoint_id"]
                   for row in events_of(events, "checkpoint_created")}
    require(set(files) == set(checkpoints), f"report paths {set(files)} differ from real receipts {set(checkpoints)}")
    require(all(row["checkpoint_id"] == checkpoints[name] for name, row in files.items()),
            "report used an outdated checkpoint for a delivered file")
    require(report["omitted_files"] == 0, "tiny fixture omitted a delivered file")
    return files


def require_checks(report, status):
    require(any(row["status"] == status for row in report["checks"]),
            f"delivery report lost {status} check evidence: {report['checks']}")


def require_incomplete(report, events):
    require(report["remaining"], "a non-complete delivery has no remaining items")
    require(SUCCESS_CLAIM not in events_of(events, "turn_completed")[0]["final_answer"],
            "unsuccessful acceptance echoed the model's invented final success")


def check_multi_file(checks):
    root = checks.workspace("multi-file-delivery")
    (root / "invoice.json").write_text('{"total":39}', encoding="utf-8")
    (root / "receipt.txt").write_text("old receipt", encoding="utf-8")
    (root / "untouched.txt").write_bytes(b"manual document")

    def repair(request):
        feedback = request["messages"][-1]["content"]
        require("[Lizi task review]" in feedback and "receipt.txt" in feedback,
                "missing delivery was not submitted for review")
        return patch("receipt", "receipt.txt", "TOTAL=49")

    events = run(checks, root, [plan("invoice.json", "receipt.txt"),
              patch("draft", "invoice.json", '{"total":48}'),
              patch("final", "invoice.json", '{"total":49}'), DONE, repair, DONE], "unverified")
    report = report_of(events, "unverified")
    files = files_of(report, events)
    require(set(files) == {"invoice.json", "receipt.txt"} and
            all(row["state"] == "current" and row["operation"] != "delete" for row in files.values()),
            "report did not identify both changed, currently present deliveries")
    require(report["review_count"] >= 1 and not report["remaining"], "successful autonomous completion still has gaps")
    require_checks(report, "passed")
    require(json.loads((root / "invoice.json").read_text(encoding="utf-8")) == {"total": 49}, "wrong invoice")
    require((root / "receipt.txt").read_text(encoding="utf-8") == "TOTAL=49", "wrong receipt")
    require((root / "untouched.txt").read_bytes() == b"manual document", "unrelated manual file changed")


def check_manual_edit(checks):
    root = checks.workspace("manual-edit")
    path = root / "report.txt"
    manual = b"manual version"
    intended = b"agent  version"
    require(len(manual) == len(intended), "invalid same-length fixture")

    def change(_request):
        require(path.read_bytes() == intended, "write was not actually applied")
        stamp = path.stat()
        path.write_bytes(manual)
        os.utime(path, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
        return DONE

    events = run(checks, root, [plan(path.name), patch("first", path.name, intended.decode()), change], "partial")
    report = report_of(events, "partial")
    require(files_of(report, events)[path.name]["state"] == "stale", "same-name, same-size manual edit trusted")
    require_checks(report, "stale")
    require_incomplete(report, events)
    require(path.read_bytes() == manual, "external user edit was overwritten")
    require(manual.decode() not in json.dumps(report), "report unnecessarily copied private manual contents")


def check_failing_verifier(checks):
    root = checks.workspace("configured-verifier-failure", verifier=exists_command("approved.flag"))

    def response(_request):
        if len(checks.mock.requests) == 1:
            return patch("primary", "primary.txt", "actual changed deliverable")
        return DONE

    events = run(checks, root, response, "verification_failed")
    report = report_of(events, "verification_failed")
    require(files_of(report, events)["primary.txt"]["state"] == "current", "failed acceptance lost actual delivery")
    require_checks(report, "failed")
    require_incomplete(report, events)
    verifier = events_of(events, "verifier_completed")
    require(verifier and all(not row["passed"] for row in verifier), "failing verifier was not actually run")
    require((root / "primary.txt").read_text(encoding="utf-8") == "actual changed deliverable", "fixture write missing")
    require(not (root / "approved.flag").exists(), "runtime fabricated acceptance marker")


def check_configured_repair(checks):
    root = checks.workspace("configured-verifier-repair", verifier=exists_command("approved.flag"))

    def repair(request):
        feedback = "\n".join(msg["content"] for msg in request["messages"] if isinstance(msg.get("content"), str))
        require("Verifier Failed" in feedback, "model was not told about failing configured verification")
        return patch("repair", "approved.flag", "reviewed locally")

    events = run(checks, root, [patch("primary", "primary.txt", "actual deliverable"), DONE, repair, DONE], "verified")
    report = report_of(events, "verified")
    require(set(files_of(report, events)) == {"primary.txt", "approved.flag"}, "repaired file missing from report")
    require_checks(report, "passed")
    require(not report["remaining"], "verified repair still lists gaps")
    require([row["passed"] for row in events_of(events, "verifier_completed")] == [False, True],
            "configured verification did not really fail and pass after repair")
    require((root / "approved.flag").read_text(encoding="utf-8") == "reviewed locally", "repair was not committed")


def command_results(events, expected):
    actual = [(row["result"]["call_id"], row["result"]["ok"], row["result"]["content"])
              for row in events_of(events, "tool_call_completed") if row["result"]["tool_name"] == "exec_cmd"]
    require([(call, ok) for call, ok, _ in actual] == expected, "fixture commands did not execute as scripted")
    for call, ok, content in actual:
        require(f"exit_code: {0 if ok else 1}" in content, f"{call} was not a genuine shell result: {content}")


def check_unrelated_success(checks):
    root = checks.workspace("unrelated-success", verifier="")
    cmd = exists_command("repaired.txt")
    events = run(checks, root, [patch("primary", "primary.txt", "updated"), exec_reply("failed", cmd),
              exec_reply("unrelated", "echo unrelated"), DONE, DONE], "partial")
    report = report_of(events, "partial")
    command_results(events, [("failed", False), ("unrelated", True)])
    require_checks(report, "failed")
    require_incomplete(report, events)
    require(report["review_count"] == 1, "unchanged failure should yield precisely one reconsideration")
    require(not (root / "repaired.txt").exists(), "unrelated success created an unexpected fixture")


def check_actual_retest(checks):
    root = checks.workspace("exact-retest", verifier="")
    cmd = exists_command("repaired.txt")

    def repair(request):
        feedback = request["messages"][-1]["content"]
        require("[Lizi task review]" in feedback and "尚未通过复测" in feedback,
                "failed command did not request genuine retest")
        return patch("repair", "repaired.txt", "condition satisfied")

    events = run(checks, root, [patch("primary", "primary.txt", "updated"), exec_reply("failed", cmd),
              DONE, repair, exec_reply("retest", cmd), DONE], "unverified")
    report = report_of(events, "unverified")
    command_results(events, [("failed", False), ("retest", True)])
    require(not report["remaining"], "genuine successful retest failed to resolve outstanding work")
    require_checks(report, "passed")
    require((root / "repaired.txt").read_text(encoding="utf-8") == "condition satisfied", "actual repair missing")


def check_retest_stale(checks):
    root = checks.workspace("stale-retest", verifier="")
    cmd = exists_command("repaired.txt")
    events = run(checks, root, [patch("primary", "primary.txt", "updated"), exec_reply("failed", cmd),
              patch("repair", "repaired.txt", "condition satisfied"), exec_reply("retest", cmd),
              patch("edit-after-test", "primary.txt", "changed again after test"), DONE, DONE], "partial")
    report = report_of(events, "partial")
    command_results(events, [("failed", False), ("retest", True)])
    require_checks(report, "stale")
    require_incomplete(report, events)
    require((root / "primary.txt").read_text(encoding="utf-8") == "changed again after test", "post-test write missing")


def check_approval_denied(checks):
    root = checks.workspace("denied")
    events = run(checks, root, [patch("denied", "forbidden.txt", "do not create"), DONE],
                 "unverified", mode="ask", exit_code=5)
    report = report_of(events, "partial")
    require(not report["files"] and not (root / "forbidden.txt").exists(), "denied write shown as delivered")
    require(report["remaining"], "denied operation missing from remaining work")
    decisions = events_of(events, "tool_approval_resolved")
    require(len(decisions) == 1 and decisions[0]["decision"] == "deny", "fixture lacked real approval denial")


def check_low_budget(checks):
    root = checks.workspace("budget")
    events = run(checks, root, [patch("primary", "partial.txt", "committed before budget stop")],
                 "budget_exhausted", steps=1)
    report = report_of(events, "budget_exhausted")
    require(files_of(report, events)["partial.txt"]["state"] == "current", "budget loss discarded committed work")
    require_incomplete(report, events)
    require(len(events_of(events, "budget_guard_triggered")) == 1 and
            len(events_of(events, "llm_response")) == 1, "delivery review bypassed the hard budget")


def check_conversation(checks):
    root = checks.workspace("ordinary-question")
    events = run(checks, root, [{"content": "4"}], "unverified", prompt="What is 2 + 2?")
    report_of(events)
    require(not events_of(events, "task_review") and len(checks.mock.requests) == 1,
            "simple question caused extra review")
    require(events_of(events, "turn_completed")[0]["final_answer"] == "4", "ordinary answer interrupted")
    root = checks.workspace("plan-only")
    events = run(checks, root, [plan("future.txt"), DONE], "unverified", mode="plan")
    report_of(events)
    require(not (root / "future.txt").exists() and not events_of(events, "task_review"),
            "pure planning was treated as a delivery")


def make_legacy_trace(trace):
    # Emulate a genuine pre-3.0 trace in the temporary fixture. Preserve other
    # original events and reconnect the removed optional report's predecessor.
    rows = [json.loads(line) for line in trace.read_text(encoding="utf-8").splitlines()]
    predecessor = {}
    for row in rows:
        if row["kind"]["type"] == "delivery_report":
            predecessor[row["event_id"]] = row["parent_id"]
    require(predecessor, "cannot create a pre-3.0 fixture from a missing first report")
    kept = []
    for row in rows:
        if row["event_id"] in predecessor:
            continue
        while row["parent_id"] in predecessor:
            row["parent_id"] = predecessor[row["parent_id"]]
        kept.append(row)
    trace.write_text("".join(json.dumps(row, ensure_ascii=False) + "\n" for row in kept), encoding="utf-8")


def check_legacy_session(checks):
    root = checks.workspace("legacy-session")
    events = run(checks, root, [patch("old-write", "old.txt", "legacy delivery"), DONE], "unverified")
    report_of(events, "unverified")
    trace = trace_path(root)
    session = trace.parent.name
    make_legacy_trace(trace)
    events = run(checks, root, [{"content": "The answer is 4."}], "unverified", session=session,
                 prompt="What is 2 + 2?")
    report_of(events)
    require(not events_of(events, "task_review"), "old receipts forced another review during ordinary conversation")
    events = run(checks, root, [patch("new-write", "new.txt", "current delivery"), DONE], "unverified",
                 session=session, prompt="Create new.txt only.")
    report = report_of(events, "unverified")
    require(set(files_of(report, events)) == {"new.txt"}, "legacy receipts leaked into current delivery")
    require((root / "old.txt").read_text(encoding="utf-8") == "legacy delivery", "legacy file was lost or changed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--timeout", type=float, default=90)
    args = parser.parse_args()
    binary = args.bin.resolve(strict=True)
    cases = (check_multi_file, check_manual_edit, check_failing_verifier, check_configured_repair,
             check_unrelated_success, check_actual_retest, check_retest_stale, check_approval_denied,
             check_low_budget, check_conversation, check_legacy_session)
    failures = 0
    with tempfile.TemporaryDirectory(prefix="lizi-delivery-") as folder, \
            ThreadingHTTPServer(("127.0.0.1", 0), support["MockHandler"]) as model:
        model.replies, model.requests, model.unexpected, model.callback = deque(), [], [], None
        worker = Thread(target=model.serve_forever, daemon=True)
        worker.start()
        checks = support["OfflineChecks"](binary, Path(folder).resolve(), model, args.timeout)
        try:
            for case in cases:
                try:
                    case(checks)
                except (support["CheckFailed"], OSError, ValueError, KeyError, TypeError) as error:
                    failures += 1
                    print(f"FAIL {case.__name__}: {error}", flush=True)
                else:
                    print(f"PASS {case.__name__}", flush=True)
        finally:
            model.shutdown()
            worker.join()
    print(f"{len(cases) - failures}/{len(cases)} delivery checks passed.")
    return bool(failures)


if __name__ == "__main__":
    raise SystemExit(main())
