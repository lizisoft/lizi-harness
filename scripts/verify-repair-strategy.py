"""Exercise adaptive repair feedback and its repeat guard in isolated CLI fixtures.

Usage: python -I -B -X utf8 scripts/verify-repair-strategy.py --bin dist/lizi.exe
"""

import argparse
import os
import runpy
import tempfile
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread


support = runpy.run_path(str(Path(__file__).with_name("verify-offline.py")))
tool, require = support["tool_reply"], support["require"]
events_of, paired = support["events_of"], support["paired_tool_calls"]
DONE = {"content": "The fixture is complete."}


def guidance(request):
    paired(request["messages"])
    return "\n".join(message["content"] for message in request["messages"]
                     if isinstance(message.get("content"), str)
                     and "## Runtime feedback" in message["content"])


def repair_ambiguous(checks, autonomy="adaptive"):
    root = checks.workspace(f"ambiguous-{autonomy}")
    fixture = root / "settings.txt"
    fixture.write_bytes(b"[A]\nflag=0\n[B]\nflag=0\n")

    def inspect(request):
        feedback = guidance(request)
        if autonomy == "adaptive":
            require("唯一定位" in feedback and "匹配位置" in feedback,
                    "ambiguous patch did not immediately provide its specific guidance")
        else:
            require(not feedback, "basic mode unexpectedly issued adaptive diagnosis")
        return tool("read-current", "read_file", path=fixture.name)

    def edit(request):
        paired(request["messages"])
        require(any(message["role"] == "tool" and "[B]" in message["content"]
                    for message in request["messages"]), "current source evidence is missing")
        return tool("fix-unique", "apply_patch", path=fixture.name,
                    target="[B]\nflag=0", replacement="[B]\nflag=1")

    replies = [tool("ambiguous", "apply_patch", path=fixture.name,
                    target="flag=0", replacement="flag=1"), inspect, edit, DONE]
    output = checks.with_mock(root, replies, "run", "Set only B's flag in the fixture.",
                              "--mode", "auto", "--autonomy", autonomy, "--max-steps", 12)
    events = checks.check_status(root, output, "unverified")
    mutations = [event["result"] for event in events_of(events, "tool_call_completed")
                 if event["result"]["tool_name"] == "apply_patch"]
    require([result["ok"] for result in mutations] == [False, True], "patch result sequence changed")
    require(fixture.read_bytes() == b"[A]\nflag=0\n[B]\nflag=1\n", "the wrong target was modified")


def shared_command_blocker(checks):
    root = checks.workspace("same-command-blocker", verifier="")
    # The host shell returns stable, synthetic diagnostics across different
    # command forms. No installer, external network or user files are involved.
    if os.name == "nt":
        # The CLI's default Windows sandbox runs CMD and can prohibit spawning
        # a second shell. Use only its built-in commands in this fixture.
        command = "echo fixture-missing: command not found&exit /b 127"
        variants = [f"{prefix}&{command}" for prefix in ("cd .", "ver>nul", "echo ready>nul", "dir .>nul")]
    else:
        command = "printf '%s\\n' 'fixture-missing: command not found'; exit 127"
        variants = [f": {i}; {command}" for i in range(4)]

    def reply_after(index):
        def reply(request):
            feedback = guidance(request)
            require("缺少的程序" in feedback, "missing command diagnosis was not exposed")
            if index > 1:
                require(f"修复已失败 {index} 次" in feedback, "related failure count was lost")
            return tool(f"command-{index}", "exec_cmd", command=variants[index])
        return reply

    replies = [tool("command-0", "exec_cmd", command=variants[0])]
    replies.extend(reply_after(index) for index in range(1, 4))
    output = checks.with_mock(root, replies, "run", "Diagnose the isolated command fixture.",
                              "--mode", "auto", "--autonomy", "adaptive", "--max-steps", 12,
                              expected_exit=None)
    events = checks.check_status(root, output, "error")
    results = [event["result"] for event in events_of(events, "tool_call_completed")]
    require(len(results) == 4 and all(not result["ok"] for result in results),
            "repeat guard did not preserve all four real failure receipts")
    require(all("exit_code: 127" in result["content"] and
                "fixture-missing: command not found" in result["content"] for result in results),
            "the four shell wrappers did not execute the intended failing command")
    terminal = events_of(events, "turn_completed")[0]["final_answer"]
    require("4 次同类修复失败" in terminal and "fixture-missing: command not found" in terminal,
            "different wrappers around the same blocker evaded the guard")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--timeout", type=float, default=90)
    args = parser.parse_args()
    binary = args.bin.resolve(strict=True)
    cases = (("adaptive ambiguous target repair", repair_ambiguous),
             ("basic repair behavior", lambda checks: repair_ambiguous(checks, "basic")),
             ("shared command blocker across distinct attempts", shared_command_blocker))
    failures = 0
    with tempfile.TemporaryDirectory(prefix="lizi-repair-") as folder, \
            ThreadingHTTPServer(("127.0.0.1", 0), support["MockHandler"]) as mock:
        mock.replies, mock.requests, mock.unexpected, mock.callback = deque(), [], [], None
        thread = Thread(target=mock.serve_forever, daemon=True)
        thread.start()
        checks = support["OfflineChecks"](binary, Path(folder).resolve(), mock, args.timeout)
        try:
            for name, check in cases:
                try:
                    check(checks)
                except (support["CheckFailed"], OSError, ValueError, KeyError) as error:
                    failures += 1
                    print(f"FAIL {name}: {error}", flush=True)
                else:
                    print(f"PASS {name}", flush=True)
        finally:
            mock.shutdown()
            thread.join()
    print(f"{len(cases) - failures}/{len(cases)} repair strategy checks passed.")
    return bool(failures)


if __name__ == "__main__":
    raise SystemExit(main())
