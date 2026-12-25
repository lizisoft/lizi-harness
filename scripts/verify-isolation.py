"""Verify strict Windows process isolation through an already-built lizi CLI.

Usage: python scripts/verify-isolation.py --bin ./target/debug/lizi.exe
All files and credentials are synthetic. Only loopback sockets are opened.
"""
import argparse
import importlib.util
import os
import re
import socket
import sys
import tempfile
import time
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread


def offline_helpers():
    spec = importlib.util.spec_from_file_location("lizi_offline", Path(__file__).with_name("verify-offline.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--timeout", type=float, default=60)
    args = parser.parse_args()
    binary = args.bin.resolve()
    if not binary.is_file():
        parser.error("supply an already-built lizi CLI")
    if os.name != "nt":
        parser.error("this acceptance script targets the Windows LPAC implementation")

    offline = offline_helpers()
    require = offline.require
    tool_reply = offline.tool_reply
    with tempfile.TemporaryDirectory(prefix="lizi-strict-") as name, \
            ThreadingHTTPServer(("127.0.0.1", 0), offline.MockHandler) as mock, \
            socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        root = Path(name).resolve()
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.setblocking(False)
        mock.requests = []
        mock.unexpected = []
        mock.replies = deque()
        mock.callback = None
        worker = Thread(target=mock.serve_forever, daemon=True)
        worker.start()
        checks = offline.OfflineChecks(binary, root, mock, args.timeout)
        outside = root / "outside.txt"
        outside.write_text("synthetic outside", encoding="utf-8")
        try:
            def fixture(label, verify=False):
                path = checks.workspace(label, "type result.txt" if verify else None)
                private = path / ".lizi"
                private.mkdir(exist_ok=True)
                config = private / "config.json"
                value = offline.read_json(config) if config.exists() else {}
                value.update({"sandbox_mode": "os_native", "execution_mode": "ask"})
                offline.write_json(config, value)
                (private / "channels.json").write_text("synthetic private", encoding="utf-8")
                os.link(private / "channels.json", path / "alias.txt")
                (path / "input.txt").write_text("synthetic project", encoding="utf-8")
                (path / "ordinary-dir").mkdir()
                return path

            def results(path):
                return [event["result"] for event in
                        offline.events_of(offline.read_events(offline.trace_path(path)), "tool_call_completed")]

            def verify_originals(path):
                require(outside.read_text(encoding="utf-8") == "synthetic outside", "outside file changed")
                require((path / ".lizi" / "channels.json").read_text(encoding="utf-8") == "synthetic private",
                        "private control file changed")
                require((path / "alias.txt").read_text(encoding="utf-8") == "synthetic private",
                        "private hardlink changed")

            path = fixture("exec-and-verifier", verify=True)
            result = checks.with_mock(path, [
                tool_reply("read", "exec_cmd", command="type input.txt"),
                tool_reply("list-files", "exec_cmd", command="for %i in (*) do @echo %i"),
                tool_reply("list-dirs", "exec_cmd", command="for /D %i in (*) do @echo %i"),
                tool_reply("outside-read", "exec_cmd", command=f'type "{outside}"'),
                tool_reply("outside-write", "exec_cmd", command=f'echo unsafe > "{outside}"'),
                tool_reply("exec", "exec_cmd", command="echo isolated>result.txt"),
                offline.DONE,
            ],
                                      "run", "Run the strict project fixture.", "--mode", "auto")
            observed = {entry["call_id"]: entry for entry in results(path)}
            require(observed["read"]["ok"] and "synthetic project" in observed["read"]["content"], "inside project read failed")
            listing = observed["list-files"]["content"] + "\n" + observed["list-dirs"]["content"]
            require(observed["list-files"]["ok"] and observed["list-dirs"]["ok"] and
                    "input.txt" in listing and "ordinary-dir" in listing and
                    ".lizi" not in listing.lower() and "alias.txt" not in listing.lower(),
                    f"isolated directory listing failed or contained private paths: {listing[-1200:]}")
            for call in ["outside-read", "outside-write"]:
                require(not observed[call]["ok"] and "exit_code:" in observed[call]["content"],
                        f"{call} was not rejected by the actual child process")
            require((path / "result.txt").read_text().strip() == "isolated", "successful changes were not published")
            checks.check_status(path, result, "verified")
            verify_originals(path)
            print("PASS strict exec + automatic verifier + private and external file checks", flush=True)

            # Direct executable invocations are started under the same LPAC
            # token without requiring the restricted cmd.exe to spawn a child.
            path = fixture("network")
            endpoint = f"http://127.0.0.1:{listener.getsockname()[1]}/probe"
            checks.with_mock(path, [
                tool_reply("version", "exec_cmd", command="curl.exe --version"),
                tool_reply("network", "exec_cmd", command=f"curl.exe --connect-timeout 2 --max-time 3 {endpoint}"),
                offline.DONE,
            ], "run", "Confirm strict executable/network behavior.", "--mode", "auto")
            observed = {entry["call_id"]: entry for entry in results(path)}
            require("exit_code:" in observed["version"]["content"], "curl executable did not start inside strict isolation")
            require(not observed["network"]["ok"] and "exit_code:" in observed["network"]["content"],
                    "loopback request was not rejected by the actual child")
            try:
                connection, _ = listener.accept()
            except BlockingIOError:
                pass
            else:
                connection.close()
                raise offline.CheckFailed("a strict child reached the loopback listener")
            print("PASS directly launched executable cannot reach loopback", flush=True)

            for pty in (False, True):
                path = fixture("pty" if pty else "background")
                prompt = "set /p answer=LIZI-PROMPT: & set answer & " if pty else ""
                command = f'type "{outside}" 2>nul & {prompt}echo isolated>background-result.txt'
                state = {"id": None, "sent": False, "done": False}
                def respond(request):
                    step = len(mock.requests)
                    if step == 1:
                        return tool_reply("start", "bg_exec", command=command, pty=pty)
                    content = request["messages"][-1]["content"]
                    if state["id"] is None:
                        match = re.search(r"proc_id: (proc_[a-z0-9]+)", content)
                        require(match is not None, f"strict background startup failed: {content[:300]}")
                        state["id"] = match[1]
                    if pty and not state["sent"] and "LIZI-PROMPT" in content.partition("--- logs")[2]:
                        state["sent"] = True
                        return tool_reply("input", "bg_input", proc_id=state["id"], text="42", append_enter=True)
                    if "running: false" in content:
                        require("exit_code: 0" in content, f"strict child failed: {content[-800:]}")
                        require("synthetic outside" not in content, "outside file was read by strict background")
                        if pty:
                            require("answer=42" in content.lower(), "terminal input was not observed")
                        state["done"] = True
                        return offline.DONE
                    time.sleep(0.15)
                    return tool_reply(f"poll-{step}", "bg_logs", proc_id=state["id"])
                checks.with_mock(path, respond, "run", "Run a strict background fixture.", "--mode", "auto", "--max-steps", "50")
                require(state["done"] and (not pty or state["sent"]), "strict background lifecycle incomplete")
                require((path / "background-result.txt").read_text().strip() == "isolated", "background write was not published")
                verify_originals(path)
                print(f"PASS strict {'interactive PTY' if pty else 'background'} boundary and lifecycle", flush=True)
        finally:
            mock.shutdown()
            worker.join()
    return 0


if __name__ == "__main__":
    sys.exit(main())
