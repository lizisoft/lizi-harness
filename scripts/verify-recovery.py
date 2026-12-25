"""Exercise session history and guarded multi-file recovery on a local fixture.

Usage: python scripts/verify-recovery.py --bin path/to/lizi.exe
Creates a disposable project and runs only a loopback UI service.
"""

import argparse
import hashlib
import json
import os
import runpy
import subprocess
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path
from urllib.error import HTTPError, URLError


preview_checks = runpy.run_path(str(Path(__file__).with_name("verify-preview.py")))
send = preview_checks["send"]
free_port = preview_checks["free_port"]
require = preview_checks["require"]
write_json = preview_checks["write_json"]


def digest(value):
    return hashlib.sha256(value).hexdigest() if value is not None else None


def canonical(path):
    path = str(path.resolve())
    if os.name == "nt" and not path.startswith("\\\\?\\"):
        return "\\\\?\\" + path
    return path


def disposable_env(root):
    home, temp = root / "home", root / "temp"
    home.mkdir()
    temp.mkdir()
    system = {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "SYSTEMDRIVE", "LANG", "LC_ALL"}
    env = {key: value for key, value in os.environ.items() if key.upper() in system}
    env.update({key: str(home) for key in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME", "XDG_DATA_HOME")})
    env.update({key: str(temp) for key in ("TMP", "TEMP", "TMPDIR")})
    env["NO_PROXY"] = "127.0.0.1,localhost"
    return env


def create_fixture(project):
    session_id = "ses_recovery_fixture"
    session = project / ".lizi" / "sessions" / session_id
    checkpoints = session / "checkpoints"
    checkpoints.mkdir(parents=True)
    events = []

    def event(kind):
        event_id = f"evt_{len(events):012d}"
        timestamp = datetime.now(timezone.utc).isoformat()
        events.append({"event_id": event_id, "parent_id": events[-1]["event_id"] if events else None,
                       "session_id": session_id, "timestamp": timestamp, "kind": kind})
        return event_id

    def checkpoint(checkpoint_id, name, before, after, expired=False):
        event({"type": "checkpoint_created", "checkpoint_id": checkpoint_id,
               "path": name, "reason": "fixture edit"})
        if expired:
            return
        directory = checkpoints / checkpoint_id
        directory.mkdir()
        backup = "file_0.bak" if before is not None else None
        if backup:
            (directory / backup).write_bytes(before)
        write_json(directory / "manifest.json", {
            "checkpoint_id": checkpoint_id, "reason": "fixture edit",
            "entries": [{"target_path": canonical(project / name), "existed": before is not None,
                         "backup_filename": backup, "backup_sha256": digest(before), "written_sha256": digest(after)}],
        })

    event({"type": "session_started", "provider": "mock", "model": "mock", "workspace": str(project), "forked_from": None})
    first = event({"type": "user_message", "content": "first turn"})
    checkpoint("cp_first", "a.txt", b"18\r\n", b"24\r\n")
    checkpoint("cp_new", "created.txt", None, b"created")
    second = event({"type": "user_message", "content": "second turn"})
    checkpoint("cp_second", "a.txt", b"24\r\n", b"28\r\n")
    checkpoint("cp_later", "later.txt", b"before", b"after")
    checkpoint("cp_expired", "expired.txt", b"old", b"unknown", expired=True)
    checkpoint("cp_outside", "../outside.txt", b"outside-old", b"outside-new")
    (project / "a.txt").write_bytes(b"28\r\n")
    (project / "created.txt").write_bytes(b"created")
    (project / "later.txt").write_bytes(b"after")
    (project / "expired.txt").write_bytes(b"unknown")
    (project.parent / "outside.txt").write_bytes(b"outside-new")
    (session / "trace.jsonl").write_text("\n".join(json.dumps(item) for item in events) + "\n", encoding="utf-8")
    return session_id, first, second


def get(base, path, payload=None):
    with send(base, path, payload) as response:
        return json.load(response)


def by_path(plan):
    return {file["path"]: file for file in plan["files"]}


def apply(base, endpoint, plan, files, *, turn=None, mode="files"):
    return get(base, endpoint, {"head_event_id": plan["head_event_id"], "turn_event_id": turn, "mode": mode,
                                "selections": [{"checkpoint_id": file["checkpoint_id"], "token": file["token"]} for file in files]})


def verify(base, project, sid, first, second):
    endpoint = f"/api/sessions/{sid}/recovery"
    catalog = get(base, endpoint)
    require(len(catalog["turns"]) == 2, "history is not grouped by two turns")
    require(len(catalog["turns"][0]["actions"]) == 2, "first turn is missing actions")
    plan = get(base, endpoint + "/preview", {"turn_event_id": first})
    files = by_path(plan)
    require(files["a.txt"]["versions"] == 2 and files["a.txt"]["target_sha256"] == digest(b"18\r\n"), "cross-version chain is wrong")
    require(files["created.txt"]["status"] == "delete", "new file should be removed")
    require(files["later.txt"]["status"] == "restore", "later turn file missing")
    require(files["expired.txt"]["status"] == "expired", "expired snapshot was accepted")
    require(files["../outside.txt"]["status"] == "conflict", "outside path was accepted")
    result = apply(base, endpoint, plan, [files["a.txt"]])
    require(result["restored_files"] == 1 and (project / "a.txt").read_bytes() == b"18\r\n", "direct 28→18 restore failed")
    require((project / "created.txt").read_bytes() == b"created", "unselected file was changed")
    print("PASS history, cross-version and selective recovery", flush=True)

    plan = get(base, endpoint + "/preview", {"checkpoint_ids": ["cp_second", "cp_new"]})
    files = by_path(plan)
    require(files["a.txt"]["target_sha256"] == digest(b"24\r\n"), "later version unavailable after recovery")
    (project / "created.txt").write_bytes(b"manual edit")
    try:
        apply(base, endpoint, plan, list(files.values()))
        raise AssertionError("stale preview was accepted")
    except HTTPError as error:
        require(error.code == 409, f"expected conflict, got {error.code}")
    require((project / "a.txt").read_bytes() == b"18\r\n", "a batch file changed despite conflict")
    require((project / "created.txt").read_bytes() == b"manual edit", "manual modification was overwritten")
    (project / "created.txt").write_bytes(b"created")
    plan = get(base, endpoint + "/preview", {"checkpoint_ids": ["cp_second", "cp_new"]})
    result = apply(base, endpoint, plan, plan["files"])
    require(result["restored_files"] == 2 and (project / "a.txt").read_bytes() == b"24\r\n", "multiple-file transaction failed")
    require(not (project / "created.txt").exists(), "file created during turn was not removed")
    print("PASS stale preview blocks entire batch and multiple-file restore succeeds", flush=True)

    plan = get(base, endpoint + "/preview", {"turn_event_id": first})
    files = by_path(plan)
    safe = [file for file in files.values() if file["status"] in {"restore", "delete", "unchanged"}]
    result = apply(base, endpoint, plan, safe, turn=first, mode="both")
    fork = result["session_id"]
    require(fork != sid, "conversation was not branched")
    require((project / "a.txt").read_bytes() == b"18\r\n" and (project / "later.txt").read_bytes() == b"before", "whole selected turn did not restore files changed later")
    original = get(base, f"/api/sessions/{sid}/events")["events"]
    branch = get(base, f"/api/sessions/{fork}/events")["events"]
    require(any(event["event_id"] == second for event in original), "original later turn was lost")
    require(not any(event["kind"]["type"] == "user_message" for event in branch), "branch includes messages after selected boundary")
    require((project.parent / "outside.txt").read_bytes() == b"outside-new", "outside file was touched")
    require(any(event["kind"]["type"] == "checkpoint_rewound" for event in original), "recovery audit absent")
    print("PASS complete turn, history branch and recovery audit", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    binary = parser.parse_args().bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-recovery-") as temporary:
        root = Path(temporary).resolve()
        project = root / "project"
        project.mkdir()
        sid, first, second = create_fixture(project)
        (root / ".lizi").mkdir()
        write_json(root / ".lizi" / "config.json", {
            "active_profile_id": "mock", "max_steps": 8,
            "execution_mode": "ask", "sandbox_mode": "local_guarded", "repo_map_enabled": False,
            "profiles": [{"id": "mock", "model": "mock", "api_key": "", "provider": "mock", "api_base": "", "label": "Mock"}],
            "projects": [{"id": "project", "name": "Recovery fixture", "path": str(project)}],
            "active_project_id": "project",
        })
        port = free_port()
        base = f"http://127.0.0.1:{port}"
        process = subprocess.Popen([str(binary), "--workspace", str(root), "ui", "--port", str(port)], cwd=root,
                                   env=disposable_env(root), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                   creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
        try:
            deadline = time.monotonic() + 20
            while True:
                try:
                    get(base, "/api/health")
                    break
                except URLError:
                    require(process.poll() is None and time.monotonic() < deadline, "local service did not start")
                    time.sleep(0.15)
            verify(base, project, sid, first, second)
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


if __name__ == "__main__":
    main()
