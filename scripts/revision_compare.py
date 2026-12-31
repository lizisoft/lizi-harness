"""Paired bare-agent and Studio revision driver. Importing performs no I/O.

Only the parent HTTPS relay reads a real credential. Both clients use the same
selected model and one isolated loopback capability, with no live retries here.
"""
from __future__ import annotations

import base64
import copy
import hashlib
import os
from pathlib import Path
import stat
import secrets
import tempfile
import threading
import time

from revision_live import (
    ENDPOINTS, LiveError, LiveStudio, PREVIEW_TIMEOUT, PROVIDERS,
    _Relay, _load_profile, _protocol_report, _run_json, _select_transport,
)


MAX_FILE = 16 * 1024 * 1024
MAX_COST_USD = 2.0


def _error_code(exc):
    return str(exc) if isinstance(exc, LiveError) else type(exc).__name__


def _baseline_transport(sanitized):
    # The explicitly requested old binary retains its saved provider.
    provider = sanitized["profiles"][0]["provider"].strip().lower()
    api = "responses" if provider in ("openai_responses", "responses") else "chat_completions"
    return {"api": api, "reason": "baseline_configured_api",
            "effort": sanitized["reasoning_effort"], "provider": PROVIDERS[api]}


def _require_comparable(sanitized):
    policy = sanitized["model_policies"][sanitized["active_profile_id"]]
    # The bare example cannot receive configured model capability overrides
    # or a Responses-to-Chat compatibility fallback. Do not compare a pair
    # whose effective capabilities or transport could differ.
    if policy.get("discovered") or policy.get("overrides"):
        raise LiveError("unsupported_comparison_model_capabilities")
    if policy.get("chat_fallback") is True:
        raise LiveError("unsupported_comparison_chat_fallback")


def _identity(info):
    return info.st_dev, info.st_ino


def _has_reparse(info):
    # A Windows junction or mount point must not be mistaken for a plain file.
    return bool(getattr(info, "st_file_attributes", 0)
                & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0))


def _check_private_directory(root, identity):
    info = root.lstat()
    if (not stat.S_ISDIR(info.st_mode) or _has_reparse(info)
            or _identity(info) != identity or root.resolve(strict=True) != root):
        raise LiveError("private_directory_changed")


def _read_private_file(root, identity, name):
    _check_private_directory(root, identity)
    path = root / name
    info = path.lstat()
    if (not stat.S_ISREG(info.st_mode) or _has_reparse(info) or info.st_nlink != 1
            or path.resolve(strict=True) != path or info.st_size > MAX_FILE):
        raise LiveError("unsafe_candidate_file")
    # Check the opened handle before reading and verify the directory entry
    # again afterwards. Never follow or trust a substituted file/link.
    with path.open("rb") as handle:
        opened = os.fstat(handle.fileno())
        if _identity(opened) != _identity(info) or opened.st_nlink != 1 or _has_reparse(opened):
            raise LiveError("private_file_changed")
        content = handle.read(MAX_FILE + 1)
    _check_private_directory(root, identity)
    final = path.lstat()
    if (_identity(final) != _identity(info) or final.st_nlink != 1 or _has_reparse(final)
            or len(content) > MAX_FILE or not content):
        raise LiveError("private_file_changed")
    return content


def _report_items(report):
    if report["ready"] is not True:
        reason = report.get("question") or (report.get("checks") or {}).get("detail")
        return [{"kind": "question", "label": "需要确认", "status": "blocked",
                 "reason": reason or "本轮尚未通过核对，原稿不变。",
                 "paragraphs": [], "before": "", "after": ""}]
    items = []
    for row in report.get("diff", []):
        items.append({
            "kind": "change", "status": "ready", "label": "修改 " + str(row["id"]),
            "before": row["before"], "after": row["after"], "paragraphs": [row["paragraph"]],
            "id": row["id"], "reason": "已回读生成的 Word 副本。",
        })
    for guard in report.get("guards", []):
        items.append({
            "kind": "protect", "status": "unchanged", "label": "保留 " + str(guard["id"]),
            "before": guard["quote"], "after": guard["quote"], "paragraphs": [guard["paragraph"]],
            "id": guard["id"], "reason": "已核对原稿保护内容。",
        })
    if report.get("notice") is not None:
        items.append({"kind": "notice", "status": "ready", "label": "通知草稿",
                      "before": "", "after": report["notice"], "paragraphs": [],
                      "reason": "模型生成的草稿，未发送。"})
    return items


def _empty_report(source_hash):
    return {
        "ready": False, "assisted": True, "source_sha256": source_hash,
        "output_sha256": None, "output_base64": None,
        "items": [], "notice": None, "question": None, "summary": "",
        "usage": {}, "status": "error", "events": [], "checks": {},
        "steps": 0,
    }


class Comparison:
    """Opt-in paired comparisons on one model, relay, and global request cap.

    Use selector=None for the previous binary's configured API. Otherwise the
    production selector chooses the protocol using a minimal credential-free
    copy of the original saved profile. Each arm gets a fresh private root.
    Cumulative provider receipts remain available as calls after context exit.
    """

    def __init__(self, binary: Path, bare: Path, selector: Path | None, config: Path,
                 model: str, max_steps: int = 16, max_requests: int = 350):
        if type(max_steps) is not int or not 0 < max_steps <= 1_000_000:
            raise LiveError("invalid_step_limit")
        if type(max_requests) is not int or max_requests <= 0:
            raise LiveError("invalid_request_limit")
        self.binary = Path(binary).resolve()
        self.bare = Path(bare).resolve()
        self.selector = Path(selector).resolve() if selector is not None else None
        self.config = Path(config).resolve()
        self.model = model
        self.max_steps = max_steps
        self.max_requests = max_requests
        self.transport = None
        self._relay = None
        self._thread = None
        self._closed_calls = []
        self._used = False
        self._lock = threading.Lock()

    @property
    def calls(self):
        if self._relay is not None:
            return self._relay.snapshot()
        return copy.deepcopy(self._closed_calls)

    def __enter__(self):
        if self._used:
            raise LiveError("session_already_used")
        self._used = True
        if not self.binary.is_file() or not self.bare.is_file():
            raise LiveError("binary_not_found")
        if self.selector is not None and not self.selector.is_file():
            raise LiveError("selector_not_found")
        target, key, sanitized = _load_profile(self.config, self.model)
        try:
            _require_comparable(sanitized)
            self.transport = (
                _baseline_transport(sanitized) if self.selector is None
                else _select_transport(self.selector, sanitized, key)
            )
            if self.transport["api"] == "responses" and target != ENDPOINTS["https://api.openai.com/v1"]:
                raise LiveError("unsupported_official_api")
            # Baseline may negotiate a compatible transport as before. The
            # new pair uses the same production decision on both arms.
            forced_api = self.transport["api"] if self.selector is not None else None
            token = secrets.token_urlsafe(32)
            self._relay = _Relay(target, key, self.model, token, self.max_requests, forced_api)
            self._thread = threading.Thread(target=self._relay.serve_forever, daemon=True)
            self._thread.start()
        except BaseException as exc:
            self._close()
            if isinstance(exc, (KeyboardInterrupt, SystemExit, LiveError)):
                raise
            raise LiveError("startup_" + type(exc).__name__) from None
        return self

    def _bare_preview(self, source, instruction, source_hash):
        with tempfile.TemporaryDirectory(prefix="lizi-revision-bare-") as directory:
            root = Path(directory).resolve()
            identity = _identity(root.lstat())
            input_file = root / "input.docx"
            with input_file.open("xb") as handle:
                handle.write(source)
            if hashlib.sha256(_read_private_file(root, identity, "input.docx")).hexdigest() != source_hash:
                raise LiveError("source_digest_mismatch")
            report = _run_json(self.bare, {
                "authorized": True, "source": str(input_file), "instruction": instruction,
                "base": f"http://127.0.0.1:{self._relay.server_port}/v1",
                "provider": self.transport["provider"], "model": self.model,
                "effort": self.transport["effort"], "max_steps": self.max_steps,
                "max_cost_usd": MAX_COST_USD,
            }, root, self._relay.key, timeout=PREVIEW_TIMEOUT, token=self._relay.token)
            report["assisted"] = True
            report["output_base64"] = None
            report["output_sha256"] = None
            report["_http"] = 200
            try:
                if hashlib.sha256(_read_private_file(root, identity, "input.docx")).hexdigest() != source_hash:
                    raise LiveError("source_digest_mismatch")
                reported_hash = report.get("source_sha256")
                if reported_hash not in (None, source_hash):
                    raise LiveError("source_digest_mismatch")
                if report.get("ready") is True:
                    if reported_hash != source_hash or not report.get("diff"):
                        raise LiveError("invalid_bare_candidate")
                    output = _read_private_file(root, identity, "candidate.docx")
                    digest = hashlib.sha256(output).hexdigest()
                    if digest == source_hash:
                        raise LiveError("candidate_digest_mismatch")
                    report["output_base64"] = base64.b64encode(output).decode("ascii")
                    report["output_sha256"] = digest
                elif os.path.lexists(root / "candidate.docx"):
                    raise LiveError("unexpected_bare_candidate")
                report["items"] = _report_items(report)
            except Exception as exc:
                # Keep actual model receipts and the bare tool report even
                # if accepting the candidate failed for a local safety reason.
                report.update({"ready": False, "status": "error",
                               "_error_type": _error_code(exc), "items": [],
                               "output_base64": None, "output_sha256": None})
            report["source_sha256"] = source_hash
            return report

    def _lizi_preview(self, source, instruction):
        with LiveStudio(
            self.binary, self.config, self.model, self.max_steps, self.max_requests,
            shared_relay=self._relay, provider=self.transport["provider"],
            effort=self.transport["effort"],
        ) as studio:
            return studio.preview(source, instruction)

    def preview(self, source: bytes, instruction: str, arm: str = "lizi") -> dict:
        if arm not in ("bare", "lizi"):
            raise LiveError("invalid_arm")
        if not isinstance(source, bytes) or not isinstance(instruction, str):
            raise LiveError("invalid_inputs")
        with self._lock:
            if self._relay is None:
                raise LiveError("session_not_ready")
            before = len(self.calls)
            began = time.monotonic()
            source_hash = hashlib.sha256(source).hexdigest()
            result = _empty_report(source_hash)
            try:
                if len(source) > MAX_FILE or not source or not instruction:
                    raise LiveError("invalid_inputs")
                if (self._relay.secret_bytes in source
                        or self._relay.key in instruction):
                    raise LiveError("unsafe_child_input")
                if arm == "bare":
                    report = self._bare_preview(source, instruction, source_hash)
                else:
                    report = self._lizi_preview(source, instruction)
                result.update(report)
                if result.get("source_sha256") != source_hash:
                    raise LiveError("source_digest_mismatch")
                if result.get("ready") is True:
                    output = base64.b64decode(result["output_base64"], validate=True)
                    if (not output or len(output) > MAX_FILE
                            or hashlib.sha256(output).hexdigest() != result["output_sha256"]
                            or result["output_sha256"] == source_hash):
                        raise LiveError("candidate_digest_mismatch")
            except Exception as exc:
                result.update({"ready": False, "status": "error", "_error_type": _error_code(exc),
                               "source_sha256": source_hash, "items": [],
                               "output_base64": None, "output_sha256": None})
            calls = self._relay.snapshot(before)
            protocol = _protocol_report(self.transport, result.get("protocol"), calls)
            result.update({
                "_http": result.get("_http", 0), "_elapsed_ms": round((time.monotonic() - began) * 1000),
                "_calls": calls, "protocol": protocol,
            })
            return result

    def _close(self):
        if self._relay is not None:
            with self._relay.lock:
                self._relay.stopped = True
            if self._thread is not None and self._thread.is_alive():
                self._relay.shutdown()
                self._thread.join(timeout=2)
            self._relay.server_close()
            self._closed_calls = self._relay.snapshot()
            self._relay = None

    def __exit__(self, exc_type, exc, tb):
        self._close()
