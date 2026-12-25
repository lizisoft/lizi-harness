"""End-to-end completion review fixtures. No external model or user project."""
import argparse
import json
import runpy
import tempfile
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread


support = runpy.run_path(str(Path(__file__).with_name("verify-offline.py")))
tool, require = support["tool_reply"], support["require"]
events_of, paired = support["events_of"], support["paired_tool_calls"]
DONE = {"content": "Everything shipped."}


def plan(*outputs, key="plan", last="done"):
    return tool(key, "update_task_plan", goal="Perform the approved work", steps=[
        {"id": "1", "task": "Review the spec", "status": "done"},
        {"id": "2", "task": "Publish the requested files", "status": last},
    ], outputs=list(outputs))


def patch(key, name, text):
    return tool(key, "apply_patch", path=name, full_content=text)


def run(checks, root, replies, expected="unverified", *, steps=15, mode="auto"):
    exit_code = {"unverified": 0, "partial": 6, "verified": 0}[expected]
    output = checks.with_mock(root, replies, "run", "Update the project to match the approved specification. Keep other content intact.",
                              "--mode", mode, "--autonomy", "adaptive", "--max-steps", steps,
                              expected_exit=exit_code)
    events = checks.check_status(root, output, expected)
    for request in checks.mock.requests:
        paired(request["messages"])
    reviews = events_of(events, "task_review")
    if expected == "partial":
        terminal = events_of(events, "turn_completed")[0]
        require(terminal["verification_failure"] and "Everything shipped." not in terminal["final_answer"],
                "unresolved delivery was reported as a success")
    return [r["state"] for r in reviews], events


def recover_omissions(checks):
    root = checks.workspace("multi-file-delivery")
    # A pre-existing output is deliberately not evidence of a successful edit.
    (root / "item.json").write_text('{"price":39}', encoding="utf-8")
    (root / "receipt.txt").write_text("previous export", encoding="utf-8")

    def fix(request):
        feedback = request["messages"][-1]["content"]
        require("[Lizi task review]" in feedback and "item.json" in feedback and "receipt.txt" in feedback,
                "missing output paths not presented to the model")
        return patch("price", "item.json", '{"price":49}')

    def finish(request):
        feedback = request["messages"][-1]["content"]
        require("receipt.txt" in feedback and "item.json" not in feedback,
                "second review failed to retain the actual first repair")
        return patch("receipt", "receipt.txt", "Item total: 49")

    states, events = run(checks, root, [
        plan("item.json", "receipt.txt"), DONE, fix, DONE, finish, DONE
    ])
    require(states == ["reviewing", "reviewing", "resolved"], "expected two progressively smaller omissions")
    require(json.loads((root / "item.json").read_text(encoding="utf-8")) == {"price": 49}, "JSON not updated")
    require((root / "receipt.txt").read_text(encoding="utf-8") == "Item total: 49", "second change missing")
    require(len(events_of(events, "checkpoint_created")) == 2, "real writes were not registered")


def stalled(checks):
    root = checks.workspace("unchanged-plan")
    states, events = run(checks, root, [plan("missing.txt"), DONE, DONE], "partial")
    require(states == ["reviewing", "incomplete"], "unchanged claims must not trigger endless retries")
    require(not (root / "missing.txt").exists(), "runtime created a fictitious delivery")
    require(len(events_of(events, "llm_request_started")) == 3, "unnecessary model requests")


def hard_cap(checks):
    root = checks.workspace("last-step")
    states, events = run(checks, root, [plan("pending.txt"), DONE], "partial", steps=2)
    require(states == ["incomplete"] and len(events_of(events, "llm_response")) == 2, "review bypassed a hard cap")


def blocked(checks):
    root = checks.workspace("waiting-on-access")
    states, _ = run(checks, root, [plan(last="blocked"), {"content": "Awaiting approval."}], "partial")
    require(states == ["incomplete"], "a blocked step must not solicit another attempt")


def stale(checks):
    root = checks.workspace("outside-change")
    path = root / "manual.txt"

    def edit(_request):
        path.write_text("manual version", encoding="utf-8")
        return DONE

    states, events = run(checks, root, [plan("manual.txt"), patch("write", "manual.txt", "first version"), edit], "partial")
    require(states == ["incomplete"], "the runtime prompted a retry over an external revision")
    require(events_of(events, "automatic_check_completed")[0]["report"]["status"] == "stale", "stale receipt not detected")
    require(path.read_text(encoding="utf-8") == "manual version", "manual version overwritten")


def invalid_path(checks):
    root = checks.workspace("plan-is-data")
    states, events = run(checks, root, [plan("../outside.txt"), DONE])
    require(not states and not events_of(events, "tool_call_completed")[0]["result"]["ok"],
            "a plan outside the project was accepted")
    require(not (root.parent / "outside.txt").exists(), "invalid plan caused a write")


def explicit_plan_mode(checks):
    root = checks.workspace("plan-only")
    states, events = run(checks, root, [plan("future.txt", last="pending"), DONE], mode="plan")
    require(not states and not events_of(events, "checkpoint_created"), "read-only planning started real work")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    args = parser.parse_args()
    binary = args.bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-review-") as folder, \
            ThreadingHTTPServer(("127.0.0.1", 0), support["MockHandler"]) as server:
        server.replies, server.requests, server.unexpected, server.callback = deque(), [], [], None
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        checks = support["OfflineChecks"](binary, Path(folder).resolve(), server, 90)
        try:
            for fn in (recover_omissions, stalled, hard_cap, blocked, stale, invalid_path, explicit_plan_mode):
                fn(checks)
                print("PASS", fn.__name__, flush=True)
        finally:
            server.shutdown()
            worker.join()


if __name__ == "__main__":
    main()
