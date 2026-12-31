"""Deterministic transport and isolation checks. Never opens an HTTP listener."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

# Support python -I -B -X utf8 scripts/test_revision_transport.py.
sys.path.insert(0, str(Path(__file__).resolve().parent))

import revision_compare as compare
import revision_live as live


FIXTURE_KEY = "synthetic-only-fixture-secret"
MODEL = "fixture-model"
SELECTION = {"api": "responses", "reason": "official_tool_reasoning", "effort": "medium"}


def fixture_config(policy=None):
    data = {
        "active_profile_id": "fixture-account",
        "reasoning_effort": "high",
        "profiles": [{
            "id": "fixture-account",
            "provider": "openai",
            "api_base": "https://api.openai.com/v1",
            "api_key": FIXTURE_KEY,
            "model": MODEL,
            "label": "Private fixture " + FIXTURE_KEY,
        }],
        "projects": [{"name": "unrelated fixture project"}],
        "model_policies": {"fixture-account": policy or {}},
    }
    return data


def child_result(value=SELECTION, returncode=0):
    return subprocess.CompletedProcess(
        args=[], returncode=returncode, stdout=json.dumps(value).encode("utf-8")
    )


class DriverTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="lizi-revision-driver-test-")
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name).resolve()
        self.binary = self.root / "lizi.exe"
        self.bare = self.root / "bare_revision.exe"
        self.config = self.root / "fixture-config.json"
        self.binary.touch()
        self.bare.touch()
        self.write_config()
        examples = self.root / "examples"
        examples.mkdir()
        self.selector = examples / (
            "revision_transport.exe" if os.name == "nt" else "revision_transport"
        )

    def write_config(self, policy=None):
        self.config.write_text(json.dumps(fixture_config(policy)), encoding="utf-8")

    def test_missing_selector_stops_standalone_and_cli(self):
        with patch.object(live, "_Relay") as relay, patch.object(live.subprocess, "run") as run, \
                patch.object(live.subprocess, "Popen") as studio:
            with self.assertRaisesRegex(live.LiveError, "^selector_not_found$"):
                with live.LiveStudio(self.binary, self.config, MODEL):
                    self.fail("must not start")
            source = self.root / "synthetic.docx"
            instruction = self.root / "synthetic.txt"
            report = self.root / "cli-report"
            source.write_bytes(b"synthetic document fixture")
            instruction.write_text("synthetic instruction", encoding="utf-8")
            args = ["revision_live.py", "--live", "--config", str(self.config),
                    "--bin", str(self.binary), "--docx", str(source),
                    "--instruction-file", str(instruction), "--out", str(report),
                    "--model", MODEL, "--selector", str(self.selector)]
            with patch.object(sys, "argv", args):
                self.assertEqual(live.main(), 1)
            result = json.loads((report / "metadata.json").read_text(encoding="utf-8"))
            self.assertEqual(result["_error_type"], "selector_not_found")
            self.assertEqual(result["_calls"], [])
            self.assertFalse((report / "candidate.docx").exists())
            relay.assert_not_called()
            run.assert_not_called()
            studio.assert_not_called()

    def test_selector_failures_never_start_clients_or_relay(self):
        self.selector.touch()
        malformed = subprocess.CompletedProcess(args=[], returncode=0, stdout=b"invalid json")
        cases = [
            (child_result(returncode=9), "selector_child_exit_9"),
            (malformed, "selector_invalid_child_json"),
            (child_result({"api": [], "reason": "configured_api", "effort": "off"}),
             "invalid_transport_selection"),
            (child_result({"api": "mock", "reason": "configured_api", "effort": "off"}),
             "invalid_transport_selection"),
        ]
        for returned, code in cases:
            with self.subTest(code=code), patch.object(live.subprocess, "run", return_value=returned), \
                    patch.object(live, "_Relay") as live_relay, \
                    patch.object(compare, "_Relay") as compare_relay, \
                    patch.object(live.subprocess, "Popen") as studio:
                driver = live.LiveStudio(self.binary, self.config, MODEL, selector=self.selector)
                with self.assertRaisesRegex(live.LiveError, "^" + code + "$"):
                    with driver:
                        self.fail("must not start")
                self.assertEqual(driver.calls, [])
                pair = compare.Comparison(self.binary, self.bare, self.selector, self.config, MODEL)
                with self.assertRaisesRegex(live.LiveError, "^" + code + "$"):
                    with pair:
                        self.fail("must not start")
                self.assertEqual(pair.calls, [])
                live_relay.assert_not_called()
                compare_relay.assert_not_called()
                studio.assert_not_called()

    def test_standalone_uses_authoritative_selection_before_relay(self):
        self.selector.touch()
        self.assertEqual(live._discover_selector(self.binary), self.selector)
        self.assertEqual(live._discover_selector(self.binary, self.selector), self.selector)
        # Stop at the mocked relay constructor, before any socket, private
        # Studio configuration, or application process can be created.
        with patch.object(live.subprocess, "run", return_value=child_result()) as selector, \
                patch.object(live, "_Relay", side_effect=live.LiveError("relay_stub")) as relay, \
                patch.object(live.subprocess, "Popen") as studio:
            driver = live.LiveStudio(self.binary, self.config, MODEL)
            with self.assertRaisesRegex(live.LiveError, "^relay_stub$"):
                with driver:
                    self.fail("must not start")
            payload = json.loads(selector.call_args.kwargs["input"])
            self.assertEqual(payload["profiles"][0]["api_base"], "https://api.openai.com/v1")
            self.assertEqual(payload["profiles"][0]["api_key"], "")
            self.assertEqual(driver.transport["provider"], "openai_responses")
            self.assertEqual(driver.transport["effort"], "medium")
            self.assertEqual(relay.call_args.args[-1], "responses")
            studio.assert_not_called()

    def test_comparison_rejects_selected_model_policy_before_selector(self):
        self.selector.touch()
        policies = [
            ({"discovered": {MODEL: {"tools": True}}}, "unsupported_comparison_model_capabilities"),
            ({"overrides": {MODEL: {"reasoning_levels": ["off", "high"]}}},
             "unsupported_comparison_model_capabilities"),
            ({"chat_fallback": True}, "unsupported_comparison_chat_fallback"),
        ]
        for policy, code in policies:
            self.write_config(policy)
            for selector in (None, self.selector):
                with self.subTest(code=code, baseline=selector is None), \
                        patch.object(compare, "_Relay") as relay, \
                        patch.object(live.subprocess, "run") as run, \
                        patch.object(live.subprocess, "Popen") as studio:
                    pair = compare.Comparison(
                        self.binary, self.bare, selector, self.config, MODEL
                    )
                    with self.assertRaisesRegex(live.LiveError, "^" + code + "$"):
                        with pair:
                            self.fail("must not start")
                    self.assertEqual(pair.calls, [])
                    relay.assert_not_called()
                    run.assert_not_called()
                    studio.assert_not_called()

    def test_unrelated_capabilities_and_disabled_fallback_do_not_block(self):
        self.write_config({
            "discovered": {"other-fixture-model": {"tools": False}},
            "overrides": {"another-fixture-model": {"reasoning_levels": ["off"]}},
            "chat_fallback": False,
        })
        _, _, sanitized = live._load_profile(self.config, MODEL)
        compare._require_comparable(sanitized)
        self.assertEqual(sanitized["model_policies"]["revision-live"], {"chat_fallback": False})

    def test_selector_input_and_child_environment_are_isolated(self):
        self.selector.touch()
        self.write_config({"discovered": {
            MODEL: {"tools": True, "context_window": 64000, "ignored_field": FIXTURE_KEY}
        }})
        _, key, sanitized = live._load_profile(self.config, MODEL)
        environment = {
            "PATH": "safe-fixture-search-path",
            "OPENAI_API_KEY": FIXTURE_KEY,
            "HTTP_PROXY": "http://example.invalid",
            "HTTPS_PROXY": "http://example.invalid",
            "ALL_PROXY": "socks5://example.invalid",
            "USERPROFILE": "synthetic-external-home",
            "LIZI_EVAL_LOOPBACK_TOKEN": "unrelated-existing-token",
        }
        with patch.dict(os.environ, environment, clear=True), \
                patch.object(live.subprocess, "run", return_value=child_result()) as run:
            chosen = live._select_transport(self.selector, sanitized, key)
            call = run.call_args.kwargs
            payload = json.loads(call["input"])
            selector_root = call["cwd"]
            self.assertFalse(selector_root.exists())
            self.assertFalse(FIXTURE_KEY.encode("ascii") in call["input"])
            self.assertEqual(payload["profiles"][0]["api_base"], "https://api.openai.com/v1")
            self.assertEqual(payload["profiles"][0]["provider"], "openai")
            self.assertEqual(payload["profiles"][0]["api_key"], "")
            self.assertEqual(payload["model_policies"]["revision-live"]["discovered"][MODEL],
                             {"tools": True, "context_window": 64000})
            self.assertNotIn("projects", payload)
            for name in ("OPENAI_API_KEY", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY",
                         "LIZI_EVAL_LOOPBACK_TOKEN"):
                self.assertNotIn(name, call["env"])
            self.assertEqual(call["env"]["USERPROFILE"], str(selector_root))
            self.assertEqual(call["env"]["TMP"], str(selector_root))
            self.assertEqual(chosen["api"], "responses")
            live._run_json(self.bare, {"fixture": "non-sensitive"}, self.root, key,
                           timeout=1, token="synthetic-loopback")
            bare_env = run.call_args.kwargs["env"]
            self.assertEqual(bare_env["LIZI_EVAL_LOOPBACK_TOKEN"], "synthetic-loopback")
            self.assertNotIn("OPENAI_API_KEY", bare_env)
            self.assertNotIn("ALL_PROXY", bare_env)
            self.assertEqual(bare_env["USERPROFILE"], str(self.root))
            self.assertIn("127.0.0.1", bare_env["NO_PROXY"])

    def test_candidate_hardlink_is_rejected(self):
        source = self.root / "source-fixture.docx"
        source.write_bytes(b"private synthetic source")
        linked = self.root / "candidate.docx"
        try:
            os.link(source, linked)
        except OSError:
            self.skipTest("filesystem does not support hardlinks")
        identity = compare._identity(self.root.lstat())
        with self.assertRaisesRegex(live.LiveError, "^unsafe_candidate_file$"):
            compare._read_private_file(self.root, identity, linked.name)
        self.assertEqual(source.read_bytes(), b"private synthetic source")


class ReceiptTests(unittest.TestCase):
    def test_wire_effort_none_is_not_missing(self):
        for body, expected in [
            ({}, (False, None)),
            ({"reasoning": {}}, (False, None)),
            ({"reasoning_effort": "none"}, (True, "none")),
            ({"reasoning": {"effort": "none"}}, (True, "none")),
            ({"reasoning": {"effort": "high"}}, (True, "high")),
            ({"reasoning_effort": "medium"}, (True, "medium")),
            ({"reasoning_effort": None}, (True, None)),
            ({"reasoning_effort": "unknown-content"}, (True, None)),
        ]:
            with self.subTest(body=body):
                self.assertEqual(live._wire_reasoning(body), {
                    "has_effort": expected[0], "wire_effort": expected[1],
                })

    def test_actual_http_order_and_original_runtime_effort(self):
        selection = {
            "api": "responses", "reason": "official_tool_reasoning",
            "effort": "high", "provider": "openai_responses",
        }
        calls = [
            {"endpoint": "/v1/chat/completions", "status": 200, "model": MODEL},
            {"endpoint": "/v1/responses", "status": 400},
            {"endpoint": "/v1/chat/completions", "status": 200, "model": MODEL},
            {"endpoint": "/v1/responses", "status": None},
            {"endpoint": "/v1/responses", "status": 0},
        ]
        original = {"effort": "medium", "reason": "configured_api"}
        receipt = live._protocol_report(selection, original, calls)
        self.assertEqual(receipt["effort"], "medium")
        self.assertEqual(receipt["runtime_effort"], "medium")
        self.assertEqual(receipt["selection_effort"], "high")
        self.assertEqual(receipt["selection_reason"], "official_tool_reasoning")
        self.assertEqual(receipt["reason"], "configured_api")
        self.assertEqual(receipt["actual_apis"], ["chat_completions", "responses"])
        self.assertEqual(receipt["actual_api"], "chat_completions")
        self.assertEqual(receipt["actual_models"], [MODEL])
        self.assertEqual(original, {"effort": "medium", "reason": "configured_api"})


if __name__ == "__main__":
    unittest.main(verbosity=2)
