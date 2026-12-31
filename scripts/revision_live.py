"""Opt-in live revision driver. Importing this module performs no I/O."""
from __future__ import annotations

import argparse
import base64
import copy
import hashlib
import hmac
import http.server
import json
import os
from pathlib import Path
import re
import secrets
import ssl
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request


ENDPOINTS = {
    "https://api.deepseek.com/v1": "https://api.deepseek.com/v1/chat/completions",
    "https://api.openai.com/v1": "https://api.openai.com/v1/chat/completions",
}
MODEL_ID = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9._:/@-]{0,255}\Z")
MAX_BODY = 24 * 1024 * 1024
UPSTREAM_TIMEOUT = 85
PREVIEW_TIMEOUT = 480
USAGE_FIELDS = {
    "prompt_tokens", "completion_tokens", "total_tokens",
    "prompt_cache_hit_tokens", "prompt_cache_miss_tokens",
    "input_tokens", "output_tokens", "cached_tokens", "reasoning_tokens",
    "audio_tokens", "accepted_prediction_tokens", "rejected_prediction_tokens",
    "cache_read_input_tokens", "cache_creation_input_tokens",
}
USAGE_GROUPS = {
    "prompt_tokens_details", "completion_tokens_details",
    "input_tokens_details", "output_tokens_details",
}


class LiveError(RuntimeError):
    """An intentionally content-free diagnostic."""


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def _opener(*, local=False):
    handlers = [_NoRedirect()]
    if local:
        handlers.append(urllib.request.ProxyHandler({}))
    else:
        # urllib inherits its normal system/environment proxy settings.
        handlers.append(urllib.request.HTTPSHandler(context=ssl.create_default_context()))
    return urllib.request.build_opener(*handlers)


def _json_bytes(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


EFFORTS = ("off", "low", "medium", "high", "xhigh", "max")
WIRE_EFFORTS = (*EFFORTS, "none")
PROVIDERS = {"chat_completions": "openai", "responses": "openai_responses"}


def _capability_hints(value):
    """Allow only the typed ModelCapabilities fields used by production policy."""
    if not isinstance(value, dict):
        raise LiveError("invalid_model_capabilities")
    result = {}
    for name in ("context_window", "max_output_tokens"):
        if name in value and value[name] is not None:
            number = value[name]
            if type(number) is not int or not 1 <= number <= 1_000_000_000:
                raise LiveError("invalid_model_capabilities")
            result[name] = number
    for name in ("tools", "parallel_tools", "vision", "reasoning_fixed_on", "adaptive_thinking"):
        if name in value and value[name] is not None:
            if type(value[name]) is not bool:
                raise LiveError("invalid_model_capabilities")
            result[name] = value[name]
    levels = value.get("reasoning_levels")
    if levels is not None:
        if not isinstance(levels, list) or len(levels) > 8 or any(level not in EFFORTS for level in levels):
            raise LiveError("invalid_model_capabilities")
        result["reasoning_levels"] = levels
    parameter = value.get("output_token_parameter")
    if parameter is not None:
        if parameter not in ("max_tokens", "max_completion_tokens"):
            raise LiveError("invalid_model_capabilities")
        result["output_token_parameter"] = parameter
    # Production ignores these fields when merging, but their presence in
    # discovery metadata is meaningful to provenance and unknown reasoning.
    for name, allowed in (
        ("api", ("chat_completions", "responses", "anthropic_messages", "mock")),
        ("provenance", ("unknown", "legacy_compatibility", "provider_metadata", "mock")),
    ):
        if name in value:
            if value[name] not in allowed:
                raise LiveError("invalid_model_capabilities")
            result[name] = value[name]
    return result


def _load_profile(config: Path, model: str):
    """Choose an explicitly configured model and only an exact allowed API base."""
    if not isinstance(model, str) or not MODEL_ID.fullmatch(model):
        raise LiveError("invalid_model_id")
    try:
        data = json.loads(config.read_text(encoding="utf-8-sig"))
        profiles = data["profiles"]
        candidates = []
        for profile in profiles:
            base = profile.get("api_base", "").strip().removesuffix("/")
            if base not in ENDPOINTS:
                continue
            key = profile.get("api_key", "").strip()
            if not key or not key.isascii() or not key.isprintable() or any(c.isspace() for c in key):
                continue
            exact = profile.get("model") == model
            listed = any(
                isinstance(profile.get(field), list) and model in profile[field]
                for field in ("available_models", "visible_models")
            )
            if exact or listed:
                priority = (exact, profile.get("id") == data.get("active_profile_id"))
                candidates.append((priority, base, key, profile))
        if not candidates:
            raise LiveError("no_matching_allowed_profile")
        best = max(item[0] for item in candidates)
        matches = {(base, key) for priority, base, key, profile in candidates if priority == best}
        if len(matches) != 1:
            raise LiveError("ambiguous_matching_profiles")
        base, key = matches.pop()
        effort = data.get("reasoning_effort", "off")
        if effort not in EFFORTS:
            raise LiveError("invalid_effort")
        selected_profiles = [profile for priority, _, _, profile in candidates if priority == best]
        # Reproduce the original profile's transport and capabilities without
        # carrying any unrelated identity, policy, external configuration, or key.
        safe_configs = []
        for selected in selected_profiles:
            provider = selected.get("provider", "openai")
            if not isinstance(provider, str) or provider.strip().lower() not in (
                    "openai", "openai_compat", "openai_responses", "responses"):
                raise LiveError("unsupported_profile_provider")
            profile = {
                "id": "revision-live", "label": "Isolated live revision",
                "provider": provider, "api_base": base, "api_key": "", "model": model,
                "available_models": [model], "visible_models": [model],
            }
            original_policy = data.get("model_policies", {}).get(selected.get("id"), {})
            hints = {}
            if "chat_fallback" in original_policy:
                fallback = original_policy["chat_fallback"]
                if type(fallback) is not bool:
                    raise LiveError("invalid_model_policy")
                hints["chat_fallback"] = fallback
            for group in ("discovered", "overrides"):
                group_values = original_policy.get(group, {})
                if model in group_values:
                    hints[group] = {model: _capability_hints(group_values[model])}
            safe_configs.append({"active_profile_id": profile["id"], "profiles": [profile],
                                 "model_policies": {profile["id"]: hints}})
        if any(candidate != safe_configs[0] for candidate in safe_configs[1:]):
            raise LiveError("ambiguous_matching_profiles")
        sanitized = safe_configs[0]
        sanitized["reasoning_effort"] = effort
        return ENDPOINTS[base], key, sanitized
    except LiveError:
        raise
    except (OSError, ValueError, TypeError, KeyError, AttributeError):
        raise LiveError("invalid_config") from None


def _usage(value):
    if not isinstance(value, dict):
        return {}
    result = {
        field: number for field, number in value.items()
        if field in USAGE_FIELDS and type(number) is int and number >= 0
    }
    for group in USAGE_GROUPS:
        if isinstance(value.get(group), dict):
            details = {
                field: number for field, number in value[group].items()
                if field in USAGE_FIELDS and type(number) is int and number >= 0
            }
            if details:
                result[group] = details
    return result


def _wire_reasoning(body):
    """Report the actual effort wire value and whether its field exists."""
    reasoning = body.get("reasoning")
    if isinstance(reasoning, dict) and "effort" in reasoning:
        present, effort = True, reasoning["effort"]
    else:
        present, effort = "reasoning_effort" in body, body.get("reasoning_effort")
    return {"has_effort": present, "wire_effort": effort if effort in WIRE_EFFORTS else None}


def _protocol_report(selection, original, calls):
    """Preserve the backend's runtime report and add observed transport facts."""
    protocol = dict(original) if isinstance(original, dict) else {}
    # These are real upstream HTTP responses, in the original request order.
    # A connection failure without an HTTP status still remains in _calls.
    upstream = [
        call for call in calls
        if type(call.get("status")) is int and 100 <= call["status"] <= 599
    ]
    api_sequence = [
        "responses" if call["endpoint"] == "/v1/responses" else "chat_completions"
        for call in upstream if call.get("endpoint") in ("/v1/responses", "/v1/chat/completions")
    ]
    actual_api = api_sequence[-1] if api_sequence else None
    protocol.setdefault("reason", selection["reason"])
    protocol.setdefault("selected_api", selection["api"])
    protocol.setdefault("negotiated_api", actual_api)
    if "effort" in protocol:
        protocol["runtime_effort"] = protocol["effort"]
    protocol.update({
        "api": selection["api"], "selection_reason": selection["reason"],
        "selection_effort": selection["effort"], "provider": selection["provider"],
        "actual_apis": list(dict.fromkeys(api_sequence)), "actual_api": actual_api,
        "actual_models": list(dict.fromkeys(call["model"] for call in upstream if call.get("model"))),
    })
    return protocol


class _Relay(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, target, key, model, token, limit, api=None):
        super().__init__(("127.0.0.1", 0), _RelayHandler)
        self.target = target
        self.api = api
        self.key = key
        self.secret_bytes = key.encode("ascii")
        self.model = model
        self.token = token
        self.limit = limit
        self.lock = threading.Lock()
        self.records = []
        self.stopped = False
        self.upstream = _opener()

    def handle_error(self, request, client_address):
        # The default handler prints a traceback, which may expose input data.
        pass

    def begin(self, streaming):
        with self.lock:
            if self.stopped or len(self.records) >= self.limit:
                return None
            item = {
                "request": len(self.records) + 1,
                "request_model": self.model,
                "model": None,
                "stream": streaming,
                "status": None,
                "usage": {},
                "error_type": None,
                "elapsed_ms": None,
            }
            self.records.append(item)
            return item

    def update(self, item, **fields):
        with self.lock:
            item.update(fields)

    def observe(self, item, payload):
        try:
            value = json.loads(payload)
        except (ValueError, UnicodeError, RecursionError):
            return
        if not isinstance(value, dict):
            return
        # Responses SSE places model/usage in the nested response. Accept
        # only the provider's counters, never infer costs from character count.
        if isinstance(value.get("response"), dict):
            value = value["response"]
        model = value.get("model")
        stats = _usage(value.get("usage"))
        problem = value.get("error")
        with self.lock:
            if isinstance(problem, dict):
                for field in ("type","code","param"):
                    token=problem.get(field)
                    if isinstance(token,str) and len(token)<=72 and self.key not in token and re.fullmatch(r"[a-zA-Z_][a-zA-Z_0-9.\[\]-]*",token):
                        item["provider_"+field]=token
                # No provider text is retained. Report only known protocol hints.
                message = str(problem.get("message","")).lower()
                item["diagnostics"]=[t for t in ("responses","chat/completions","not supported","does not support","max_tokens","reasoning_effort","tools","stream_options","temperature","function","invalid_request","quota","insufficient","model","required","missing","input","instructions","deprecated","not allowed") if t in message]
            if isinstance(model, str) and MODEL_ID.fullmatch(model) and self.key not in model:
                item["model"] = model
            if stats:
                item["usage"].update(stats)

    def snapshot(self, start=0):
        with self.lock:
            return copy.deepcopy(self.records[start:])


class _RelayHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, format, *args):
        pass

    def log_error(self, format, *args):
        pass

    def send_error(self, code, message=None, explain=None):
        # No reflected URLs, headers, request text or upstream messages.
        self._reject(code, "relay_rejected")

    def _reject(self, status, kind):
        body = _json_bytes({"error": {"type": kind}})
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def setup(self):
        super().setup()
        self.connection.settimeout(UPSTREAM_TIMEOUT)

    def do_POST(self):
        relay = self.server
        if self.path == "/v1/chat/completions" and relay.api in (None, "chat_completions"):
            destination = relay.target
        elif (self.path == "/v1/responses" and relay.api in (None, "responses")
              and relay.target == ENDPOINTS["https://api.openai.com/v1"]):
            # Preserve the product's native transport negotiation, pinned to
            # the same official origin and exact model. Never proxy arbitrary URLs.
            destination = "https://api.openai.com/v1/responses"
        else:
            self._reject(404, "unsupported_route")
            return
        if self.headers.get("Host") != f"127.0.0.1:{relay.server_port}":
            self._reject(403, "invalid_host")
            return
        auth = self.headers.get_all("Authorization", [])
        if len(auth) != 1 or not hmac.compare_digest(
            auth[0].encode("utf-8"), ("Bearer " + relay.token).encode("ascii")
        ):
            self._reject(401, "invalid_token")
            return
        try:
            lengths = self.headers.get_all("Content-Length", [])
            if len(lengths) != 1 or self.headers.get("Transfer-Encoding"):
                raise ValueError
            length = int(lengths[0])
            if not 0 < length <= MAX_BODY:
                raise ValueError
            raw = self.rfile.read(length)
            if len(raw) != length or relay.secret_bytes in raw:
                raise ValueError
            body = json.loads(raw)
            if not isinstance(body, dict):
                raise ValueError
        except (OSError, ValueError, RecursionError):
            self._reject(400, "invalid_request")
            return
        if body.get("model") != relay.model:
            self._reject(403, "model_mismatch")
            return

        item = relay.begin(body.get("stream") is True)
        if item is None:
            self._reject(429, "request_limit_reached")
            return
        relay.update(
            item, endpoint=self.path, request_bytes=len(raw),
            has_tools=bool(body.get("tools")), **_wire_reasoning(body),
        )
        started = time.monotonic()
        response_started = False
        try:
            # Forward exactly the submitted request body. Never forward local
            # headers, identity or token. Only this HTTPS address receives key.
            request = urllib.request.Request(
                destination, data=raw, method="POST", headers={
                    "Authorization": "Bearer " + relay.key,
                    "Content-Type": "application/json",
                    "Accept": "text/event-stream, application/json",
                    "Accept-Encoding": "identity",
                },
            )
            try:
                response = relay.upstream.open(request, timeout=UPSTREAM_TIMEOUT)
            except urllib.error.HTTPError as failure:
                # HTTP errors and refused redirects still carry the original
                # response, without following a Location or retrying it.
                response = failure
            with response:
                status = response.getcode()
                relay.update(item, status=status)
                if not 200 <= status < 300:
                    relay.update(item, error_type="provider_http_error")
                content_type = response.headers.get_content_type()
                event_stream = content_type == "text/event-stream"
                encoded = response.headers.get("Content-Encoding", "identity").lower()
                if encoded not in ("identity", ""):
                    raise LiveError("unsupported_content_encoding")

                # For ordinary JSON inspect one bounded response before
                # forwarding. For SSE retain event bytes only while observing
                # usage and relay individual lines unmodified.
                if not event_stream:
                    payload = response.read(MAX_BODY + 1)
                    if len(payload) > MAX_BODY:
                        raise LiveError("provider_response_too_large")
                    if relay.secret_bytes in payload:
                        raise LiveError("provider_secret_detected")
                    relay.observe(item, payload)
                    response_started = True
                    self._response_headers(status, content_type, encoded, len(payload))
                    self.wfile.write(payload)
                    return

                response_started = True
                self._response_headers(status, content_type, encoded)
                event = []
                size = 0
                while True:
                    line = response.readline(MAX_BODY + 1)
                    if not line:
                        break
                    size += len(line)
                    if size > MAX_BODY:
                        raise LiveError("provider_response_too_large")
                    if relay.secret_bytes in line:
                        raise LiveError("provider_secret_detected")
                    if line.startswith(b"data:"):
                        event.append(line[5:].lstrip(b" ").rstrip(b"\r\n"))
                    elif line in (b"\n", b"\r\n") and event:
                        relay.observe(item, b"\n".join(event))
                        event.clear()
                    self.wfile.write(line)
                    self.wfile.flush()
                if event:
                    relay.observe(item, b"\n".join(event))
        except Exception as exc:
            error_type = str(exc) if isinstance(exc, LiveError) else type(exc).__name__
            relay.update(item, error_type=error_type)
            if not response_started:
                try:
                    self._reject(502, "provider_transport_error")
                except OSError:
                    pass
            # If the response has begun, closing the connection signals the
            # truncated transport without inventing provider content.
        finally:
            relay.update(item, elapsed_ms=round((time.monotonic() - started) * 1000))

    def _response_headers(self, status, content_type, encoding, length=None):
        self.send_response(status)
        if content_type in ("application/json", "text/event-stream", "text/plain", "text/html"):
            self.send_header("Content-Type", content_type)
        else:
            self.send_header("Content-Type", "application/octet-stream")
        if encoding not in ("", "identity"):
            self.send_header("Content-Encoding", encoding)
        if length is not None:
            self.send_header("Content-Length", str(length))
        self.end_headers()


def _local_env(root: Path, key: str):
    allowed = {
        "path", "systemroot", "systemdrive", "comspec", "windir",
        "pathext", "programfiles", "programfiles(x86)",
    }
    env = {name: value for name, value in os.environ.items()
           if name.lower() in allowed and key not in value}
    for name in ("HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA",
                 "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME",
                 "TMP", "TEMP", "TMPDIR"):
        env[name] = str(root)
    # This applies only to the child Studio. The parent HTTPS client still
    # uses the user's existing proxy behavior.
    env["NO_PROXY"] = "127.0.0.1,localhost"
    return env


def _run_json(binary, payload, root, key, *, timeout, token=None):
    """Exchange one JSON value over pipes with an isolated, owned child."""
    raw = _json_bytes(payload)
    if key.encode("ascii") in raw or key in str(binary) or key in str(root):
        raise LiveError("unsafe_child_input")
    env = _local_env(root, key)
    if token is not None:
        env["LIZI_EVAL_LOOPBACK_TOKEN"] = token
    try:
        child = subprocess.run(
            [str(binary)], input=raw, cwd=root, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            timeout=timeout, creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
        )
    except subprocess.TimeoutExpired:
        raise LiveError("child_timeout") from None
    if child.returncode:
        raise LiveError("child_exit_" + str(child.returncode))
    if len(child.stdout) > MAX_BODY or key.encode("ascii") in child.stdout:
        raise LiveError("unsafe_child_output")
    try:
        result = json.loads(child.stdout)
    except (ValueError, UnicodeError, RecursionError):
        raise LiveError("invalid_child_json") from None
    if not isinstance(result, dict):
        raise LiveError("invalid_child_json")
    return result


def _discover_selector(binary, explicit=None):
    """Look only in the matching Cargo binary directory, or at an explicit path."""
    if explicit is None:
        executable = "revision_transport.exe" if os.name == "nt" else "revision_transport"
        selector = binary.parent / "examples" / executable
    else:
        selector = Path(explicit).resolve()
    if not selector.is_file():
        raise LiveError("selector_not_found")
    return selector


def _select_transport(selector, sanitized, key):
    """Use production policy on the original, credential-free official profile."""
    if selector is None:
        raise LiveError("selector_not_found")
    try:
        with tempfile.TemporaryDirectory(prefix="lizi-revision-selector-") as directory:
            root = Path(directory).resolve()
            result = _run_json(selector, sanitized, root, key, timeout=30)
    except LiveError as exc:
        raise LiveError("selector_" + str(exc)) from None
    except (OSError, ValueError, TypeError, RecursionError):
        raise LiveError("selector_unavailable") from None
    if (not isinstance(result.get("api"), str) or result["api"] not in PROVIDERS
            or result.get("reason") not in ("configured_api", "official_tool_reasoning")
            or result.get("effort") not in EFFORTS):
        raise LiveError("invalid_transport_selection")
    return {"api": result["api"], "reason": result["reason"], "effort": result["effort"],
            "provider": PROVIDERS[result["api"]]}


class LiveStudio:
    """Disposable, real Studio backed by a single allowlisted live model.

    Each preview returns the backend JSON plus HTTP, duration and the relay
    receipts for that preview. The request cap is shared by the whole context.
    Access studio.calls for cumulative receipts, including after failed startup
    or a timeout. A failed local transport ends the context's preview session.
    Standalone calls require the production revision_transport selector. Supply
    selector= explicitly if it is outside the binary's adjacent examples directory.
    """

    def __init__(self, binary: Path, config: Path, model: str,
                 max_steps: int = 14, max_requests: int = 120, *,
                 shared_relay=None, provider=None, effort=None, selector=None):
        if not (type(max_steps) is int and 0 < max_steps <= 1_000_000):
            raise LiveError("invalid_step_limit")
        if not (type(max_requests) is int and max_requests > 0):
            raise LiveError("invalid_request_limit")
        self.binary = Path(binary).resolve()
        self.config = Path(config).resolve()
        self.model = model
        self.max_steps = max_steps
        self.max_requests = max_requests
        self._temp = None
        self._relay = None
        self._shared_relay = shared_relay
        self._provider = provider
        self._effort = effort
        self._selector = selector
        self.transport = None
        if shared_relay is not None and (
            provider not in PROVIDERS.values() or effort not in EFFORTS
        ):
            raise LiveError("invalid_shared_transport")
        self._thread = None
        self._process = None
        self._origin = None
        self._binding = None
        self._client = None
        self._failed = False
        self._closed_calls = []
        self._preview_lock = threading.Lock()

    @property
    def calls(self):
        if self._relay is not None:
            return self._relay.snapshot()
        return copy.deepcopy(self._closed_calls)

    def __enter__(self):
        if self._temp is not None or self._failed:
            raise LiveError("session_already_used")
        if not self.binary.is_file():
            raise LiveError("binary_not_found")
        try:
            policies = {}
            forced_api = None
            if self._shared_relay is None:
                selector = _discover_selector(self.binary, self._selector)
                target, key, sanitized = _load_profile(self.config, self.model)
                self.transport = _select_transport(selector, sanitized, key)
                if self.transport["api"] == "responses" and target != ENDPOINTS["https://api.openai.com/v1"]:
                    raise LiveError("unsupported_official_api")
                self._provider = self.transport["provider"]
                self._effort = self.transport["effort"]
                policies = sanitized["model_policies"]
                policy = policies[sanitized["active_profile_id"]]
                if self.transport["reason"] == "official_tool_reasoning":
                    policy["chat_fallback"] = False
                if not policy.get("chat_fallback"):
                    forced_api = self.transport["api"]
                token = secrets.token_urlsafe(32)
            else:
                target, key, token = (self._shared_relay.target, self._shared_relay.key,
                                      self._shared_relay.token)
            effort = self._effort
            if self._shared_relay is None:
                self._relay = _Relay(target, key, self.model, token, self.max_requests, forced_api)
                self._thread = threading.Thread(target=self._relay.serve_forever, daemon=True)
                self._thread.start()
            else:
                self._relay = self._shared_relay
            self._temp = tempfile.TemporaryDirectory(prefix="lizi-revision-live-")
            root = Path(self._temp.name)
            if key in str(root) or key in str(self.binary):
                raise LiveError("unsafe_child_input")
            data_dir = root / ".lizi"
            data_dir.mkdir()
            profile = {
                "id": "revision-live", "provider": self._provider,
                "label": "Isolated live revision", "model": self.model,
                "api_base": f"http://127.0.0.1:{self._relay.server_port}/v1",
                "api_key": token,
                "available_models": [self.model], "visible_models": [self.model],
            }
            disposable = {
                "active_profile_id": profile["id"], "profiles": [profile],
                "model_preference": "manual", "execution_mode": "ask", "reasoning_effort": effort,
                "max_steps": self.max_steps, "max_cost_usd": 2.0, "repo_map_enabled": False,
                "projects": [], "active_project_id": None,
                "mcp_servers": [], "reopen_recent": False,
            }
            if policies:
                disposable["model_policies"] = policies
            encoded = _json_bytes(disposable)
            if key.encode("ascii") in encoded:
                raise LiveError("unsafe_child_input")
            (data_dir / "config.json").write_bytes(encoded)
            self._process = subprocess.Popen(
                [str(self.binary), "--workspace", str(root), "ui", "--port", "0"],
                cwd=root, env=_local_env(root, key),
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
            )
            del key
            self._client = _opener(local=True)
            self._wait_ready(data_dir / "studio-endpoint.json", profile)
            return self
        except BaseException as exc:
            self._close()
            if isinstance(exc, (KeyboardInterrupt, SystemExit, LiveError)):
                raise
            raise LiveError("startup_" + type(exc).__name__) from None

    def _local_json(self, route, payload=None, timeout=3):
        headers = {"Origin": self._origin}
        body = None
        if payload is not None:
            body = _json_bytes(payload)
            headers["Content-Type"] = "application/json"
        request = urllib.request.Request(self._origin + route, data=body, headers=headers)
        try:
            response = self._client.open(request, timeout=timeout)
        except urllib.error.HTTPError as failure:
            response = failure
        with response:
            status = response.getcode()
            raw = response.read(MAX_BODY + 1)
            if len(raw) > MAX_BODY:
                raise LiveError("local_response_too_large")
            try:
                result = json.loads(raw)
            except (ValueError, UnicodeError, RecursionError):
                return status, {"_error_type": "invalid_local_json"}
            if not isinstance(result, dict):
                return status, {"_error_type": "invalid_local_json"}
            return status, result

    def _wait_ready(self, endpoint_path, profile):
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if self._process.poll() is not None:
                raise LiveError("studio_exited")
            try:
                endpoint = json.loads(endpoint_path.read_text(encoding="utf-8"))
                port, instance = endpoint["port"], endpoint["instance_id"]
                if type(port) is not int or not 1 <= port <= 65535 or not instance:
                    raise LiveError("invalid_studio_endpoint")
                self._origin = f"http://127.0.0.1:{port}"
                status, health = self._local_json("/api/health")
                if (status == 200 and health.get("ok") is True
                        and health.get("service") == "lizi-studio"
                        and health.get("instance_id") == instance):
                    if health.get("version") != "3.1.0":
                        raise LiveError("unexpected_studio_version")
                    status, loaded = self._local_json("/api/config")
                    if status == 200:
                        cfg = loaded.get("config", {})
                        active = next(
                            (p for p in cfg.get("profiles", [])
                             if p.get("id") == cfg.get("active_profile_id")), {},
                        )
                        if (active.get("id") != profile["id"]
                                or active.get("model") != self.model
                                or active.get("provider") != profile["provider"]
                                or active.get("api_base") != profile["api_base"]
                                or loaded.get("has_project") is not False):
                            raise LiveError("unexpected_studio_config")
                        if (
                            cfg.get("reasoning_effort") != self._effort
                            or cfg.get("max_steps") != self.max_steps
                            or cfg.get("max_cost_usd") != 2.0
                        ):
                            raise LiveError("unexpected_studio_budget")
                        binding = loaded.get("model_binding")
                        if not isinstance(binding, str) or not binding:
                            raise LiveError("missing_model_binding")
                        self._binding = binding
                        return
            except (OSError, ValueError, TypeError, KeyError, urllib.error.URLError):
                pass
            time.sleep(0.1)
        raise LiveError("studio_startup_timeout")

    def preview(self, source: bytes, instruction: str, name: str = "input.docx") -> dict:
        """Run the real revision endpoint without a retry or an automatic edit."""
        with self._preview_lock:
            if self._process is None or self._failed or not self._binding:
                raise LiveError("session_not_ready")
            before = len(self.calls)
            began = time.monotonic()
            try:
                status, result = self._local_json(
                    "/api/revision/preview", {
                        "project_id": "", "name": name,
                        "content_base64": base64.b64encode(source).decode("ascii"),
                        "instruction": instruction, "assist": True,
                        "binding": self._binding, "sample": False,
                    }, timeout=PREVIEW_TIMEOUT,
                )
            except Exception as exc:
                self._failed = True
                status = 0
                result = {"_error_type": str(exc) if isinstance(exc, LiveError) else type(exc).__name__}
            calls = self._relay.snapshot(before)
            result.update({
                "_http": status,
                "_elapsed_ms": round((time.monotonic() - began) * 1000),
                "_calls": calls,
            })
            if self.transport is not None:
                result["protocol"] = _protocol_report(self.transport, result.get("protocol"), calls)
            return result

    def _close(self):
        self._failed = True
        if self._relay is not None and self._shared_relay is None:
            with self._relay.lock:
                self._relay.stopped = True
        try:
            if self._process is not None:
                if self._process.poll() is None:
                    self._process.terminate()
                    try:
                        self._process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        self._process.kill()
                        self._process.wait(timeout=5)
                self._process = None
        finally:
            try:
                if self._relay is not None:
                    if self._shared_relay is None:
                        if self._thread is not None and self._thread.is_alive():
                            self._relay.shutdown()
                            self._thread.join(timeout=2)
                        self._relay.server_close()
                    self._closed_calls = self._relay.snapshot()
                    self._relay = None
            finally:
                if self._temp is not None:
                    self._temp.cleanup()
                    self._temp = None

    def __exit__(self, exc_type, exc, tb):
        self._close()


def _metadata(result):
    safe = {field: result[field] for field in (
        "_http", "_elapsed_ms", "_calls", "_error_type", "ready", "assisted",
    ) if field in result}
    for field in ("source_sha256", "output_sha256"):
        if isinstance(result.get(field), str) and re.fullmatch(r"[0-9a-f]{64}", result[field]):
            safe[field] = result[field]
    counts = {}
    for item in result.get("items", []):
        if not isinstance(item, dict):
            continue
        kind, status = item.get("kind"), item.get("status")
        if kind in ("change", "protect", "notice", "question") and status in ("ready", "unchanged", "blocked"):
            label = kind + "/" + status
            counts[label] = counts.get(label, 0) + 1
    safe["item_counts"] = counts
    if isinstance(result.get("protocol"), dict):
        protocol = result["protocol"]
        safe["protocol"] = {field: protocol[field] for field in (
            "api", "selection_reason", "selection_effort", "runtime_effort", "provider",
            "actual_apis", "actual_api", "actual_models", "selected_api", "negotiated_api",
        ) if field in protocol}
    return safe


def main():
    parser = argparse.ArgumentParser(description="Run one explicitly authorized live revision.")
    parser.add_argument("--live", action="store_true", required=True)
    for argument in ("config", "bin", "docx", "instruction-file", "out"):
        parser.add_argument("--" + argument, type=Path, required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--selector", type=Path, help="Production revision_transport executable")
    parser.add_argument("--max-steps", type=int, default=14)
    parser.add_argument("--max-requests", type=int, default=120)
    args = parser.parse_args()
    try:
        # Refuse an existing output folder to avoid overwriting source work.
        source = args.docx.read_bytes()
        instruction = args.instruction_file.read_text(encoding="utf-8-sig")
        args.out.mkdir(parents=True, exist_ok=False)
        studio = LiveStudio(
            args.bin, args.config, args.model, args.max_steps, args.max_requests,
            selector=args.selector,
        )
        try:
            with studio:
                result = studio.preview(source, instruction, name=args.docx.name)
        except Exception as exc:
            result = {
                "_http": 0, "_calls": studio.calls,
                "_error_type": str(exc) if isinstance(exc, LiveError) else type(exc).__name__,
            }
        meta = _metadata(result)
        (args.out / "metadata.json").write_bytes(_json_bytes(meta))
        candidate = result.get("output_base64")
        if result.get("ready") is True and isinstance(candidate, str):
            output = base64.b64decode(candidate, validate=True)
            if (hashlib.sha256(output).hexdigest() != result.get("output_sha256")
                    or hashlib.sha256(source).hexdigest() != result.get("source_sha256")):
                raise LiveError("candidate_digest_mismatch")
            (args.out / "candidate.docx").write_bytes(output)
        return 0 if result["_http"] == 200 else 1
    except Exception:
        # CLI diagnostics never print paths, exception text, original document,
        # instruction, credentials or provider bodies.
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
