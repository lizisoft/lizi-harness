"""Verify v2 project document indices, model access, local embeddings and reviewed skills.

Usage: python -I -B -X utf8 scripts/verify-library.py --bin dist/lizi.exe
Uses disposable paths, a synthetic model and a synthetic loopback embedding service.
"""
import argparse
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
from urllib.parse import urlencode

knowledge = runpy.run_path(str(Path(__file__).with_name("verify-knowledge.py")))
MockHandler = knowledge["MockHandler"]
OfflineChecks = knowledge["OfflineChecks"]
request, chat, require = (knowledge[name] for name in ("request", "chat", "require"))
tool_reply, write_json = (knowledge[name] for name in ("tool_reply", "write_json"))


class LibraryHandler(MockHandler):
    def do_POST(self):
        if self.path != "/v1/embeddings":
            return super().do_POST()
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        require(body["model"] == "synthetic-embedding", "wrong embedding model")
        self.server.embedding_calls.append(body["input"])
        data = []
        for index, text in enumerate(body["input"]):
            if "APRICOT_REFERENCE" in text or "unrelated semantic inquiry" in text:
                vector = [1, 0, 0]
            else:
                vector = [0, 1, 0]
            data.append({"index": index, "embedding": vector})
        encoded = json.dumps({"data": data}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)


def check_library(base, model, first, second):
    lib = lambda: request(base, "/api/library?project_id=first")
    post = lambda route, **payload: request(base, "/api/library/" + route, "POST",
                                           {"project_id": "first", **payload})
    docs = first / "docs"
    docs.mkdir()
    (docs / "rules.md").write_text("订单退款审批条例\nAPRICOT_REFERENCE", encoding="utf-8")
    (docs / ".private.md").write_text("HIDDEN_REFERENCE", encoding="utf-8")
    (docs / "passwords.txt").write_text("password=synthetic-not-for-index", encoding="utf-8")
    (docs / "local.txt").write_text("LOCAL_REFERENCE 采购单核对", encoding="utf-8")

    imported = post("import", path="docs", model_access=False)
    require(len(imported["imported"]) == 2, "supported documents not imported")
    require(all("private" not in item["document"]["source"] for item in imported["imported"]), "hidden doc indexed")
    require(imported["failures"] and not any("synthetic-not-for-index" in str(item) for item in imported["failures"]),
            "credential candidate was not safely rejected")
    rule = next(item["document"] for item in imported["imported"] if item["document"]["source"].endswith("rules.md"))
    repeated = post("import", path="docs/rules.md", model_access=False)
    require(not repeated["imported"][0]["changed"], "unchanged file was reindexed")
    require(repeated["imported"][0]["document"]["id"] == rule["id"], "document identity changed")
    text_result = post("search", query="订单退款")
    hit = text_result["hits"][0]
    require("审批条例" in hit["text"] and hit["citation"].startswith("[KB:"), "bilingual hybrid search failed")
    citation = request(base, "/api/library/citation?" + urlencode({
        "project_id": "first", "document_id": hit["document_id"], "chunk_id": hit["chunk_id"]}))
    require(citation["source_sha256"] == hit["source_sha256"], "citation did not resolve")
    request(base, "/api/library/import", "POST", {"project_id":"first","path":"../outside.md"}, 400)
    request(base, "/api/library/import", "POST", {"project_id":"first","path":"docs/.private.md"}, 400)

    chat(base, model, "Find a document from the knowledge library", [
        tool_reply("ungranted", "search_knowledge", query="订单退款"),
        {"content":"Checked."},
    ])
    wire = json.dumps(model.requests[-1]["messages"], ensure_ascii=False)
    require("APRICOT_REFERENCE" not in wire, "ungranted content reached dialogue model")
    post(f"documents/{rule['id']}/access", expected_sha256=rule["source_sha256"], model_access=True)
    chat(base, model, "Find the document", [
        tool_reply("granted", "search_knowledge", query="订单退款"),
        {"content":"Checked."},
    ])
    wire = json.dumps(model.requests[-1]["messages"], ensure_ascii=False)
    require("APRICOT_REFERENCE" in wire and "[KB:" in wire, "authorized model search and citation did not work")
    require("LOCAL_REFERENCE" not in wire, "ungranted sibling document reached model")
    print("PASS project indexing, incrementality, citations, hidden/credential protection, model access", flush=True)

    request(base, "/api/library/embedding", "POST", {"project_id":"first","config":{
        "endpoint":"http://example.com/v1/embeddings","model":"synthetic-embedding"}}, 400)
    post("embedding", config={
        "endpoint":f"http://127.0.0.1:{model.server_port}/v1/embeddings",
        "model":"synthetic-embedding"})
    dense = post("import", path="docs/rules.md", model_access=True)
    require(dense["imported"][0]["document"]["dense_indexed"], "dense indexing did not succeed")
    semantic = post("search", query="unrelated semantic inquiry")
    require(semantic["dense_used"] and "APRICOT_REFERENCE" in semantic["hits"][0]["text"],
            "local embedding semantic search failed")
    require(model.embedding_calls, "synthetic embedding service never called")
    post("embedding", config=None)

    # Changed bytes receive new chunk references while the stable document ID remains.
    (docs / "rules.md").write_text("订单退款审批条例已更新。 NEW_REFERENCE", encoding="utf-8")
    changed = post("import", path="docs/rules.md", model_access=True)["imported"][0]
    require(changed["changed"] and changed["document"]["id"] == rule["id"] and
            changed["document"]["source_sha256"] != rule["source_sha256"], "incremental document replacement failed")
    request(base, "/api/library/citation?" + urlencode({
        "project_id": "first", "document_id": hit["document_id"], "chunk_id": hit["chunk_id"]}), expected=404)
    replacement = changed["document"]
    refreshed_hits = post("search", query="NEW_REFERENCE")["hits"]
    refreshed_hit = next((item for item in refreshed_hits if item["document_id"] == replacement["id"]), None)
    require(refreshed_hit and "NEW_REFERENCE" in refreshed_hit["text"], "updated document was not searchable before deletion")
    post(f"documents/{replacement['id']}/remove", expected_sha256=replacement["source_sha256"])
    require((docs / "rules.md").is_file(), "index removal changed source file")
    remaining = post("search", query="NEW_REFERENCE")["hits"]
    require(all(item["document_id"] != replacement["id"] and "NEW_REFERENCE" not in item["text"] for item in remaining),
            "removed document still searchable")
    require(not any(item["id"] == replacement["id"] for item in lib()["documents"]), "removed document remains in index catalog")
    request(base, "/api/library/citation?" + urlencode({
        "project_id": "first", "document_id": replacement["id"], "chunk_id": refreshed_hit["chunk_id"]}), expected=404)
    require(any(item["source"] == "docs/local.txt" for item in post("search", query="LOCAL_REFERENCE")["hits"]),
            "removing one document also removed an unrelated document")
    print("PASS local semantic vectors, refresh invalidates old citation, delete keeps original", flush=True)

    session, _ = chat(base, model, "Create shelf inventory check", [
        tool_reply("patch", "apply_patch", path="library-check.txt", full_content="READY\r\n"),
        {"content":"Completed."},
    ], expected="verified")
    skill = next(item for item in lib()["skills"] if item["revisions"][0]["source_session_id"] == session)
    rev = skill["revisions"][0]
    require(skill["active_revision"] is None and rev["decision"] == "pending", "skill unexpectedly activated")
    post(f"skills/{skill['id']}/review", revision_id=rev["id"], accept=True,
         content="Shelf inventory workflow: compare counts REVIEWED_WORKFLOW", expected_active_revision=None)
    _, context = chat(base, model, "Review shelf inventory workflow")
    require("REVIEWED_WORKFLOW" in context, "reviewed skill was not dynamically recalled")
    post(f"skills/{skill['id']}/rollback", expected_active_revision=rev["id"], restore_revision=None)
    _, context = chat(base, model, "Review shelf inventory workflow")
    require("REVIEWED_WORKFLOW" not in context, "disabled skill reached model")
    print("PASS verified task, review, scoped skill recall and rollback", flush=True)

    request(base, "/api/projects", "POST", {"name":"Second fixture","path":str(second)})
    request(base, "/api/library?project_id=first", expected=409)
    active = request(base, "/api/projects")["active_project_id"]
    other = request(base, "/api/library?project_id=" + active)
    require(not other["documents"] and not other["skills"], "project library leaked across projects")
    print("PASS project identity and stale-tab isolation", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", required=True, type=Path)
    binary = parser.parse_args().bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="lizi-library-") as directory, ThreadingHTTPServer(("127.0.0.1", 0), LibraryHandler) as model:
        model.requests, model.unexpected, model.replies, model.callback, model.embedding_calls = [], [], deque(), None, []
        thread = Thread(target=model.serve_forever, daemon=True)
        thread.start()
        root = Path(directory).resolve()
        fixture = OfflineChecks(binary, root, model, 30)
        first, second = fixture.workspace("project-one"), fixture.workspace("project-two")
        (root / ".lizi").mkdir()
        verify = ('findstr.exe /x READY library-check.txt'
                  if os.name == "nt" else 'test "$(tr -d "\\r" < library-check.txt)" = READY')
        write_json(root / ".lizi" / "config.json", {
            "active_profile_id":"fixture", "max_steps":8, "execution_mode":"auto",
            "sandbox_mode":"local_guarded", "repo_map_enabled":False, "auto_verify_command":verify,
            "profiles":[{"id":"fixture","model":"offline-fixture","api_key":"offline-placeholder","provider":"openai",
                         "api_base":f"http://127.0.0.1:{model.server_port}/v1","label":"Synthetic fixture"}],
            "projects":[{"id":"first","name":"First fixture","path":str(first)}], "active_project_id":"first"
        })
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        base = f"http://127.0.0.1:{port}"
        process = subprocess.Popen([str(binary),"--workspace",str(root),"ui","--port",str(port)],
                                   cwd=root, env=fixture.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                   creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0)
        try:
            deadline = time.monotonic() + 20
            while True:
                try:
                    request(base, "/api/health")
                    break
                except URLError:
                    require(process.poll() is None and time.monotonic() < deadline, "local service did not start")
                    time.sleep(0.1)
            check_library(base, model, first, second)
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
