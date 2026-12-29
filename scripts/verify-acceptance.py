"""Exercise v3 autonomous acceptance against disposable local projects and a mock model."""
import argparse
import os
import runpy
import sys
import tempfile
from collections import deque
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread


support = runpy.run_path(str(Path(__file__).with_name("verify-sensible-checks.py")))
Checks, MockHandler = support["Checks"], support["MockHandler"]
tool, require = support["tool"], support["require"]
reports, local_run, events_of = support["reports"], support["local_run"], support["events_of"]
DONE = {"content": "Synthetic updates complete."}


def patch(key, path, text):
    return tool(key, "apply_patch", path=path, full_content=text)


def cross_file_repair(checks):
    workspace = checks.workspace("cross-file-acceptance")

    def repair(request):
        feedback = "\n".join(m["content"] for m in request["messages"] if isinstance(m.get("content"), str))
        for path in ("Cargo.toml", "tsconfig.json", "index.html", "README.md"):
            require(path in feedback, f"repair did not receive evidence for {path}")
        return patch("fix-rust", "src/main.rs", "fn main() {}\n")

    events = local_run(checks, workspace, [
        patch("package", "package.json", '{"scripts":{"test":"echo UNSAFE > script-ran.txt"}}'),
        patch("cargo", "Cargo.toml", '[package]\nname="fixture"\nversion="0.1.0"\n[[bin]]\nname="fixture"\npath="src/main.rs"\n'),
        patch("tsconfig", "tsconfig.json", '{// TypeScript permits JSONC\n"files":["src/app.ts",],\n}'),
        patch("html", "index.html", '<link rel="stylesheet" href="./style.css"><body>Fixture</body>'),
        patch("readme", "README.md", '[Guide](./guide.md)\n\n`[example](./intentional-missing.md)`\n'),
        DONE, repair,
        patch("fix-ts", "src/app.ts", "export const count = 1;\n"),
        patch("fix-css", "style.css", "body { color: black; }\n"),
        patch("fix-guide", "guide.md", "# Guide\n"),
        DONE,
    ])
    first, final = reports(events)
    require(first["status"] == "failed" and final["status"] == "passed", "cross-file defects were not repaired and rechecked")
    failed = {(c["path"], c["kind"]) for c in first["checks"] if c["status"] == "failed"}
    require(failed == {("Cargo.toml", "project_config"), ("tsconfig.json", "project_config"), ("index.html", "local_reference"), ("README.md", "local_reference")}, "wrong checks selected from the changed files")
    require(not (workspace / "script-ran.txt").exists() and not events_of(events, "verifier_started"), "an unconfigured project script ran automatically")
    require((workspace / "src/app.ts").read_text(encoding="utf-8").strip() == "export const count = 1;", "repair bytes differ")


def malformed_configuration(checks):
    workspace = checks.workspace("manifest-shape")
    events = local_run(checks, workspace, [
        patch("bad", "package.json", '{"scripts":{"test":true}}'), DONE,
        patch("repair", "package.json", '{"scripts":{"test":"echo test"}}'), DONE,
    ])
    require([r["status"] for r in reports(events)] == ["failed", "passed"], "valid JSON with invalid known configuration fields was accepted")


def deletion_breaks_existing_manifest(checks):
    workspace = checks.workspace("deletion-reference")
    old = '[package]\nname="fixture"\nversion="0.1.0"\n[[bin]]\nname="fixture"\npath="old.rs"\n'
    (workspace / "Cargo.toml").write_text(old, encoding="utf-8")
    (workspace / "old.rs").write_bytes(b"fn main() {}\n")
    # Rename in the isolated project copy. cmd's del can reject deletion with
    # an AppContainer token, whereas ren publishes a real old-path deletion
    # and a new-path creation through the reviewed command mechanism.
    command = "ren old.rs new.rs" if os.name == "nt" else "mv old.rs new.rs"
    if sys.platform == "darwin":
        # macOS commands run in disposable copies. Prove the rename did not
        # escape, then require the same missing-target diagnostic and repair
        # through tracked project edits.
        changed = old.replace("old.rs", "new.rs")
        events = local_run(checks, workspace, [tool("rename-copy", "exec_cmd", command=command),
                           patch("manifest", "Cargo.toml", changed), DONE,
                           patch("repair", "new.rs", "fn main() {}\n"), DONE])
        require(any(row["result"]["call_id"] == "rename-copy" and row["result"]["ok"]
                    for row in events_of(events, "tool_call_completed")), "macOS command failed")
        require((workspace / "old.rs").read_bytes() == b"fn main() {}\n", "copy-only command published a deletion")
        require((workspace / "new.rs").read_bytes() == b"fn main() {}\n", "tracked correction missing")
        first, final = reports(events)
        require(first["status"] == "failed" and final["status"] == "passed", "broken target escaped verification")
        require(any(c["kind"] == "project_config" and c["status"] == "failed" for c in first["checks"]),
                "missing target was not reported")
        require(any(c["path"] == "Cargo.toml" and c["status"] == "passed" for c in final["checks"]),
                "repaired manifest was not rechecked")
        return
    events = local_run(checks, workspace, [tool("delete", "exec_cmd", command=command), DONE,
                                            patch("repair", "Cargo.toml", old.replace("old.rs", "new.rs")), DONE])
    first, final = reports(events)
    require(first["status"] == "failed" and final["status"] == "passed", "deletion did not recheck an affected pre-existing manifest")
    require(any(r["result"]["call_id"] == "delete" and r["result"]["ok"] for r in events_of(events, "tool_call_completed")), "isolated rename did not execute successfully")
    require(any(Path(r["path"]).name == "old.rs" for r in events_of(events, "checkpoint_created")), "old-path deletion had no checkpoint receipt")
    require(any(c["path"] == "Cargo.toml" and c["kind"] == "project_config" and c["status"] == "failed" for c in first["checks"]), "missing related-manifest evidence")
    require(not (workspace / "old.rs").exists() and (workspace / "new.rs").read_bytes() == b"fn main() {}\n" and 'path="new.rs"' in (workspace / "Cargo.toml").read_text(encoding="utf-8"), "deletion repair did not persist")


def stale_failure_is_not_pass(checks):
    workspace = checks.workspace("mixed-stale-and-failed")

    def manual_edit(_request):
        (workspace / "other.txt").write_text("manual edit", encoding="utf-8")
        return DONE

    events = local_run(checks, workspace, [patch("broken", "broken.json", "not json"),
                                        patch("other", "other.txt", "model version"), manual_edit],
                       expected="verification_failed", expected_exit=3)
    report, = reports(events)
    require(report["status"] == "stale" and any(c["status"] == "failed" for c in report["checks"]), "stale evidence masked a known failure")
    require((workspace / "other.txt").read_text(encoding="utf-8") == "manual edit", "automatic checking overwrote a manual edit")


def failure_then_stale(checks):
    workspace = checks.workspace("failed-then-stale")

    def external_update(_request):
        (workspace / "data.json").write_text('{"manual":true}', encoding="utf-8")
        return DONE

    events = local_run(checks, workspace, [patch("broken", "data.json", "bad json"), DONE, external_update],
                       expected="verification_failed", expected_exit=3)
    require([r["status"] for r in reports(events)] == ["failed", "stale"], "unverified external changes cleared an unresolved failure")


def configured_same_metadata_change(checks):
    workspace = checks.workspace("configured-content-signature", "exit 0")
    source = workspace / "data.txt"
    source.write_bytes(b"old")
    original = source.stat()

    def manual_update(_request):
        source.write_bytes(b"new")
        os.utime(source, ns=(original.st_atime_ns, original.st_mtime_ns))
        return DONE

    events = local_run(checks, workspace, [manual_update], expected="verified")
    require(source.read_bytes() == b"new" and source.stat().st_mtime_ns == original.st_mtime_ns, "fixture failed to preserve size/time")
    require(len(events_of(events, "verifier_completed")) == 1 and events_of(events, "verifier_completed")[0]["passed"], "same-length metadata-preserving write was missed")
    require(not reports(events), "unconfigured checks displaced a configured verifier")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--timeout", type=float, default=90)
    args = parser.parse_args()
    binary = args.bin.resolve(strict=True)
    cases = (cross_file_repair, malformed_configuration, deletion_breaks_existing_manifest,
             stale_failure_is_not_pass, failure_then_stale, configured_same_metadata_change)
    failures = 0
    with tempfile.TemporaryDirectory(prefix="lizi-acceptance-") as folder, \
            ThreadingHTTPServer(("127.0.0.1", 0), MockHandler) as model:
        model.replies, model.requests, model.unexpected, model.callback = deque(), [], [], None
        worker = Thread(target=model.serve_forever, daemon=True)
        worker.start()
        checks = Checks(binary, Path(folder).resolve(), model, args.timeout)
        try:
            for case in cases:
                try:
                    case(checks)
                except (support["offline"]["CheckFailed"], OSError, ValueError, KeyError) as failure:
                    failures += 1
                    print(f"FAIL {case.__name__}: {failure}", file=sys.stderr, flush=True)
                else:
                    print(f"PASS {case.__name__}", flush=True)
        finally:
            model.shutdown()
            worker.join()
    print(f"{len(cases) - failures}/{len(cases)} acceptance checks passed.")
    return bool(failures)


if __name__ == "__main__":
    sys.exit(main())
