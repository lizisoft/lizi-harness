"""Exercise the engineering HTTP API against only synthetic temporary workspaces.

Usage: python -I -B -X utf8 scripts/verify-engineering.py --bin dist/lizi.exe
"""

import argparse
import json
import os
import socket
import subprocess
import tempfile
import time
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import Request, ProxyHandler, build_opener


def request(base, path, body=None, expected=200):
    req = Request(base + path, headers={"Content-Type": "application/json"},
                  data=None if body is None else json.dumps(body).encode("utf-8"))
    try:
        with build_opener(ProxyHandler({})).open(req, timeout=30) as response:
            assert response.status == expected, path
            return json.load(response)
    except HTTPError as error:
        assert error.code == expected, (path, error.code, error.read())
        return json.load(error)


def check(base, first, second):
    def api(endpoint, body=None, expected=200):
        return request(base, "/api/engineering/" + endpoint, body, expected)

    api("project", expected=409)
    project = request(base, "/api/projects", {"name": "Fixture A", "path": str(first)})
    pid = project["active_project_id"]
    assert api("project")["project_id"] == pid

    def query(operation, name="", expected=200, **extra):
        result = api("query", {"project_id": pid, "request": {"operation": operation, "query": name, **extra}}, expected)
        return result.get("result", {})

    initial = query("index")
    assert initial["coverage"]["files"] == 6, initial
    assert initial["coverage"]["refresh"]["parsed"] == 6, initial
    assert query("definition", "target")["data"]["total"] == 1
    assert query("references", "target")["data"]["total"] == 1
    calls = query("calls", "target")["data"]
    assert calls["incoming"][0]["caller"] == "middle", calls
    assert query("impact", "target")["data"]["affected_files"] == ["caller.rs", "core.rs"]
    for symbol, language in [("py_func", "python"), ("js_func", "javascript"), ("ts_func", "typescript"), ("GoFunc", "go")]:
        assert query("definition", symbol)["data"]["definitions"][0]["language"] == language
    assert query("search", "forbidden")["data"]["total"] == 0
    query("definition", "target", path="../outside.rs", expected=400)
    query("definition", "target", path=".lizi/private.rs", expected=400)
    approved = api("check-paths", {"project_id": pid, "paths": ["core.rs", ".lizi/private.rs", "../outside.rs", "alias.rs"]})
    assert approved["paths"] == ["core.rs"], approved
    assert query("index")["coverage"]["refresh"]["reused"] == 6
    (first / "core.rs").write_text("fn renamed() {}\nfn middle() { renamed(); }\n", encoding="utf-8")
    modified = query("index")["coverage"]["refresh"]
    assert modified["parsed"] == 1 and modified["reused"] == 5, modified
    (first / "caller.rs").unlink()
    assert query("index")["coverage"]["refresh"]["removed"] == 1
    assert query("definition", "target")["data"]["total"] == 0
    print("PASS multi-language AST index, incrementality, candidate relationships, and private-path isolation", flush=True)

    draft = {"project_id": pid, "path": "core.rs", "start_line": 1, "end_line": 1,
             "selection": "fn renamed() {}", "task": "Review this selection"}
    api("drafts", {**draft, "path": "alias.rs"}, 400)
    receipt = api("drafts", draft)
    take = {"project_id": pid, "draft_id": receipt["draft_id"]}
    assert "fn renamed()" in api("drafts/take", take)["prompt"]
    api("drafts/take", take, 404)
    pending = api("drafts", draft)
    other = request(base, "/api/projects", {"name": "Fixture B", "path": str(second)})["active_project_id"]
    api("drafts/take", {"project_id": other, "draft_id": pending["draft_id"]}, 404)
    query("search", "renamed", expected=409)
    assert api("query", {"project_id": other, "request": {"operation": "search", "query": "renamed"}})["result"]["data"]["total"] == 0
    print("PASS one-time editor draft and active-project binding", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    binary = parser.parse_args().bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-engineering-") as directory:
        root = Path(directory).resolve()
        first, second, home, temp = (root / name for name in ("project-a", "project-b", "home", "temp"))
        for folder in (first, second, home, temp):
            folder.mkdir()
        (first / ".lizi").mkdir()
        fixtures = {"core.rs": "fn target() {}\nfn middle() { target(); }\n// target()\n",
                    "caller.rs": "fn entry() { middle(); }\n",
                    "other.py": "def py_func():\n    return 'target'\n",
                    "script.js": "function js_func() {}\n",
                    "typed.ts": "export const ts_func = (): void => {};\n",
                    "module.go": "package main\nfunc GoFunc() {}\n",
                    ".lizi/private.rs": "fn forbidden() {}\n", ".gitignore": "ignored.rs\n",
                    "ignored.rs": "fn forbidden() {}\n"}
        for name, text in fixtures.items():
            (first / name).write_text(text, encoding="utf-8")
        os.link(first / ".lizi/private.rs", first / "alias.rs")
        (second / "other.rs").write_text("fn second_only() {}\n", encoding="utf-8")
        system = {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "SYSTEMDRIVE", "LANG", "LC_ALL"}
        env = {key: val for key, val in os.environ.items() if key.upper() in system}
        env.update({key: str(home) for key in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME", "XDG_DATA_HOME")})
        env.update({key: str(temp) for key in ("TMP", "TEMP", "TMPDIR")})
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        base = f"http://127.0.0.1:{port}"
        process = subprocess.Popen([str(binary), "--workspace", str(root), "ui", "--port", str(port)], cwd=root, env=env,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                   creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
        try:
            deadline = time.monotonic() + 20
            while True:
                try:
                    request(base, "/api/health")
                    break
                except URLError:
                    assert process.poll() is None and time.monotonic() < deadline, "could not start isolated Studio"
                    time.sleep(0.1)
            check(base, first, second)
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


if __name__ == "__main__":
    main()
