"""Exercise unconfigured, local lightweight checks with synthetic loopback fixtures."""

import argparse
import json
import runpy
import sys
import tempfile
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread


offline = runpy.run_path(str(Path(__file__).with_name("verify-offline.py")))
Checks, MockHandler = offline["OfflineChecks"], offline["MockHandler"]
require, events_of, tool = offline["require"], offline["events_of"], offline["tool_reply"]
DONE = {"content": "Fixture complete."}


def reports(events):
    completed = events_of(events, "automatic_check_completed")
    started = events_of(events, "automatic_check_started")
    require([event["attempt"] for event in started] == [event["attempt"] for event in completed],
            "automatic check receipts were not paired")
    return [event["report"] for event in completed]


def local_run(checks, workspace, replies, *, mode="auto", autonomy="adaptive", expected="unverified", expected_exit=0):
    output = checks.with_mock(workspace, replies, "run", "Complete the synthetic local fixture.",
                              "--mode", mode, "--autonomy", autonomy, expected_exit=expected_exit)
    return checks.check_status(workspace, output, expected)


def check_formats(checks):
    workspace = checks.workspace("builtin-formats")
    fixture_contents = {
        "package.json": json.dumps({"scripts": {"test": "echo WRONG > should-not-exist.txt"}}),
        "settings.toml": '[fixture]\nenabled = true\n',
        "fixture.py": 'def fixture():\n    return "ok"\n',
        "fixture.xml": '<fixture><item>ok</item></fixture>',
        "ordinary.txt": 'plain fixture',
    }
    replies = [tool(f"write-{i}", "apply_patch", path=name, full_content=content)
               for i, (name, content) in enumerate(fixture_contents.items())] + [DONE]
    events = local_run(checks, workspace, replies)
    result, = reports(events)
    require(result["status"] == "passed" and result["scope"] == "changed_files", "unexpected lightweight result")
    for name, content in fixture_contents.items():
        require((workspace / name).read_text(encoding="utf-8") == content, "actual fixture mismatch")
        require(any(check["kind"] == "write_receipt" and check["path"] == name and check["status"] == "passed"
                    for check in result["checks"]), f"missing actual byte check for {name}")
    require({check["kind"] for check in result["checks"]} == {"write_receipt", "json", "toml", "syntax", "xml"},
            "wrong built-in check coverage")
    require(not (workspace / "should-not-exist.txt").exists() and not events_of(events, "verifier_started"),
            "automatic checking executed a project script or claimed full verification")


def check_repair(checks):
    workspace = checks.workspace("repair")

    def repair(request):
        require(any("Automatic lightweight file check failed" in message.get("content", "")
                    for message in request["messages"] if isinstance(message.get("content"), str)),
                "model was not given concrete failure evidence")
        return tool("repair", "apply_patch", path="fixture.json", full_content='{"fixed":true}')

    events = local_run(checks, workspace, [tool("broken", "apply_patch", path="fixture.json", full_content='{"fixed":'),
                                            DONE, repair, DONE])
    result = reports(events)
    require([report["status"] for report in result] == ["failed", "passed"], "format failure did not trigger repair")
    require(json.loads((workspace / "fixture.json").read_text(encoding="utf-8")) == {"fixed": True}, "repair did not persist")


def check_stall(checks):
    workspace = checks.workspace("stale-repair")
    events = local_run(checks, workspace, [tool("broken", "apply_patch", path="fixture.json", full_content='[broken'), DONE, DONE],
                       expected="verification_failed", expected_exit=3)
    require([report["status"] for report in reports(events)] == ["failed", "failed"], "unchanged failure should stop promptly")
    require(len(events_of(events, "llm_response")) == 3, "unchanged failure consumed extra model requests")


def check_external_revision(checks):
    workspace = checks.workspace("external-revision")

    def change_on_disk(_request):
        (workspace / "fixture.json").write_text('{"manual":true}', encoding="utf-8")
        return DONE

    events = local_run(checks, workspace, [tool("edit", "apply_patch", path="fixture.json", full_content='{"agent":false}'), change_on_disk],
                       expected="partial", expected_exit=6)
    delivery, = events_of(events, "delivery_report")
    require(delivery["report"]["status"] == "partial" and
            any(entry["path"] == "fixture.json" and entry["state"] == "stale"
                for entry in delivery["report"]["files"]),
            "delivery did not flag stale write evidence")
    result, = reports(events)
    require(result["status"] == "stale" and any(check["status"] == "stale" for check in result["checks"]),
            "external revision did not invalidate write evidence")
    require((workspace / "fixture.json").read_text(encoding="utf-8") == '{"manual":true}',
            "lightweight checking changed a newer file")


def check_precedence(checks):
    basic = checks.workspace("basic")
    bad = tool("bad", "apply_patch", path="invalid.json", full_content="invalid")
    require(not reports(local_run(checks, basic, [bad, DONE], autonomy="basic")), "Basic mode ran automatic lightweight checks")

    read_only = checks.workspace("read-only")
    (read_only / "invalid.json").write_text("invalid", encoding="utf-8")
    require(not reports(local_run(checks, read_only, [tool("read", "read_file", path="invalid.json"), DONE], mode="plan")),
            "read-only task checked an existing unrelated file")

    explicit = checks.workspace("explicit", "exit 0")
    events = local_run(checks, explicit, [bad, DONE], expected="verified")
    require(not reports(events) and any(check["passed"] for check in events_of(events, "verifier_completed")),
            "configured full verifier was displaced")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--timeout", type=float, default=90)
    args = parser.parse_args()
    binary = args.bin.resolve(strict=True)
    cases = (check_formats, check_repair, check_stall, check_external_revision, check_precedence)
    failures = 0
    with tempfile.TemporaryDirectory(prefix="lizi-sensible-") as folder, \
            ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model:
        model.replies, model.requests, model.unexpected, model.callback = deque(), [], [], None
        worker = Thread(target=model.serve_forever, daemon=True)
        worker.start()
        checks = Checks(binary, Path(folder).resolve(), model, args.timeout)
        try:
            for case in cases:
                try:
                    case(checks)
                except (offline["CheckFailed"], OSError, ValueError, KeyError) as error:
                    failures += 1
                    print(f"FAIL {case.__name__}: {error}", file=sys.stderr, flush=True)
                else:
                    print(f"PASS {case.__name__}", flush=True)
        finally:
            model.shutdown()
            worker.join()
    print(f"{len(cases) - failures}/{len(cases)} sensible checks passed.")
    return bool(failures)


if __name__ == "__main__":
    sys.exit(main())
