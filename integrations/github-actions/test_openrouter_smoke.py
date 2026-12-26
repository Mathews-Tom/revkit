from __future__ import annotations

import json
import os
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch

import openrouter_smoke as smoke
import review

FAKE_KEY = "sk-or-v1-only-for-loopback-tests"
GENERATION = "gen-1794947580-loopback"
GENERATION_PATH = f"/api/v1/generation?id={GENERATION}"
KEY_PATH = "/api/v1/key"
INFERENCE_PATH = "/api/v1/responses"
KEY_GET = ("GET", KEY_PATH)
INFERENCE_POST = ("POST", INFERENCE_PATH)
GENERATION_GET = ("GET", GENERATION_PATH)


class OpenRouterSmokeTest(unittest.TestCase):
    def setUp(self) -> None:
        self.key_metadata: dict[str, object] = {
            "label": FAKE_KEY,
            "is_free_tier": False,
            "is_management_key": False,
            "limit_reset": None,
            "limit": 1,
            "limit_remaining": 0.5,
        }
        self.verdict: dict[str, object] = {
            "path": "trial.py",
            "line": 2,
            "issue": "nonnegative_contract",
        }
        self.model_response: dict[str, object] = {
            "id": GENERATION,
            "model": "openai/gpt-5.4-mini",
            "status": "completed",
        }
        self.accounting: dict[str, object] = {
            "id": GENERATION,
            "model": "openai/gpt-5.4-mini-20260317",
            "provider_name": "OpenAI",
            "service_tier": "default",
            "cancelled": False,
            "is_byok": False,
            "tokens_prompt": 77,
            "tokens_completion": 15,
            "native_tokens_prompt": 136,
            "native_tokens_completion": 51,
            "total_cost": 0.0003315,
        }
        self.generation_not_ready = 0
        self.received: list[tuple[str, str, str | None, bytes]] = []
        self.overrides: dict[str, tuple[int, bytes, dict[str, str]]] = {}
        self.env = {
            "GITHUB_EVENT_NAME": "workflow_dispatch",
            "GITHUB_REPOSITORY": "test/private-control",
            "GITHUB_REF": "refs/heads/main",
            "GITHUB_RUN_ATTEMPT": "1",
            "GITHUB_WORKFLOW_SHA": "a" * 40,
            "REVKIT_CONTROL_TOKEN": "fixture-control-token",
            "OPENROUTER_APPROVED": "true",
            "PR_NUMBER": "",
            "OPENROUTER_API_KEY": FAKE_KEY,
            "OPENAI_API_KEY": "unrelated-openai-secret",
            "REVKIT_TARGET_TOKEN": "unrelated-github-secret",
        }
        self.control_visibility = "private"
        self.control_head = self.env["GITHUB_WORKFLOW_SHA"]
        self.enterContext(patch.object(review, "github_json", self.github_response))
        test = self

        class Handler(BaseHTTPRequestHandler):
            def serve(self) -> None:
                test.respond(self)

            do_GET = serve
            do_POST = serve

            def log_message(self, format: str, *args: object) -> None:
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        worker = threading.Thread(
            target=server.serve_forever, kwargs={"poll_interval": 0.01}
        )
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(server.shutdown)
        directory = self.enterContext(tempfile.TemporaryDirectory())
        self.summary = Path(directory) / "summary"
        self.env["GITHUB_STEP_SUMMARY"] = str(self.summary)
        self.enterContext(
            patch.object(smoke, "API", f"http://127.0.0.1:{server.server_port}/api/v1")
        )

    def github_response(self, endpoint: str, token: str) -> dict[str, object]:
        self.assertEqual(token, "fixture-control-token")
        repo = self.env["GITHUB_REPOSITORY"]
        if endpoint == f"repos/{repo}":
            return {
                "full_name": repo,
                "visibility": self.control_visibility,
                "private": self.control_visibility == "private",
                "archived": False,
                "disabled": False,
                "default_branch": "main",
            }
        self.assertEqual(endpoint, f"repos/{repo}/git/ref/heads/main")
        return {"object": {"sha": self.control_head}}

    def respond(self, handler: BaseHTTPRequestHandler) -> None:
        body = handler.rfile.read(int(handler.headers.get("Content-Length", "0")))
        self.received.append(
            (handler.command, handler.path, handler.headers.get("Authorization"), body)
        )
        headers: dict[str, str]
        if handler.path == GENERATION_PATH and self.generation_not_ready:
            self.generation_not_ready -= 1
            status, raw, headers = 404, b"generation not ready", {}
        elif handler.path in self.overrides:
            status, raw, headers = self.overrides[handler.path]
        else:
            data: object
            if handler.path == KEY_PATH:
                data = {"data": self.key_metadata}
            elif handler.path == INFERENCE_PATH:
                data = {
                    "output": [
                        {"type": "reasoning", "summary": []},
                        {
                            "type": "message",
                            "role": "assistant",
                            "status": "completed",
                            "content": [
                                {
                                    "type": "output_text",
                                    "text": json.dumps(self.verdict),
                                }
                            ],
                        },
                    ],
                    **self.model_response,
                }
            elif handler.path == GENERATION_PATH:
                data = {"data": self.accounting}
            else:
                data = {"unexpected": handler.path}
            status, raw, headers = 200, json.dumps(data).encode(), {}
        handler.send_response(status)
        handler.send_header("Content-Type", "application/json")
        handler.send_header("Content-Length", str(len(raw)))
        for name, value in headers.items():
            handler.send_header(name, value)
        handler.end_headers()
        handler.wfile.write(raw)

    def invoke(self, code: int, calls: list[tuple[str, str]], *messages: str) -> str:
        self.received.clear()
        self.summary.unlink(missing_ok=True)
        with patch.dict(os.environ, self.env, clear=True):
            actual = smoke.main()
        summary = self.summary.read_text()
        self.assertEqual(actual, code, summary)
        self.assertEqual(
            [(method, path) for method, path, _, _ in self.received], calls
        )
        for message in messages:
            self.assertIn(message, summary)
        self.assertNotIn(FAKE_KEY, summary)
        self.assertNotIn("provider-private-response", summary)
        return summary

    def test_confirmed_finding_and_paid_route_with_one_synthetic_post(self) -> None:
        self.env.update(
            {"HTTP_PROXY": "http://127.0.0.1:1", "HTTPS_PROXY": "http://127.0.0.1:1"}
        )
        self.invoke(
            0,
            [KEY_GET, INFERENCE_POST, GENERATION_GET],
            "smoke: passed",
            "`trial.py:2`",
            GENERATION,
            "OpenAI / openai/gpt-5.4-mini-20260317 / default",
            "$0.0003315",
            "136 input / 51 output tokens",
        )
        self.assertTrue(
            all(auth == f"Bearer {FAKE_KEY}" for _, _, auth, _ in self.received)
        )
        self.assertEqual(self.received[0][3], b"")
        self.assertEqual(self.received[2][3], b"")
        body = self.received[1][3]
        self.assertNotIn(b"unrelated-", body)
        self.assertLessEqual(len(body), 4096)
        payload = json.loads(body)
        self.assertIn("+2      return -1", payload["input"])
        self.assertEqual(payload["model"], "openai/gpt-5.4-mini")
        self.assertEqual(payload["service_tier"], "default")
        self.assertEqual(payload["max_output_tokens"], 512)
        self.assertIs(payload["stream"], False)
        self.assertIs(payload["store"], False)
        self.assertNotIn("tools", payload)
        self.assertNotIn("previous_response_id", payload)
        self.assertEqual(payload["text"]["format"]["type"], "json_schema")
        self.assertIs(payload["text"]["format"]["strict"], True)
        self.assertEqual(
            payload["provider"],
            {
                "only": ["openai"],
                "allow_fallbacks": False,
                "require_parameters": True,
                "data_collection": "deny",
                "max_price": {"prompt": 0.75, "completion": 4.5, "request": 0},
            },
        )

    def test_refused_dispatch_or_missing_key_never_uses_network(self) -> None:
        for field, value in (
            ("GITHUB_EVENT_NAME", "pull_request"),
            ("GITHUB_RUN_ATTEMPT", "2"),
            ("OPENROUTER_APPROVED", "false"),
            ("PR_NUMBER", "17"),
            ("OPENROUTER_API_KEY", ""),
        ):
            with self.subTest(field=field), patch.dict(self.env, {field: value}):
                self.invoke(1, [], "not qualified")

    def test_stale_or_public_control_refuses_inference(self) -> None:
        self.control_head = "b" * 40
        self.invoke(1, [KEY_GET], "Control repo changed")
        self.control_visibility = "public"
        self.invoke(1, [KEY_GET], "must still be active and private")

    def test_unapproved_budget_or_key_type_stops_before_inference(self) -> None:
        for field, value in (
            ("limit", None),
            ("limit", 1.01),
            ("limit_remaining", 0.009),
            ("limit_remaining", True),
            ("limit_reset", "monthly"),
            ("is_free_tier", True),
            ("is_management_key", True),
        ):
            with (
                self.subTest(field=field, value=value),
                patch.dict(self.key_metadata, {field: value}),
            ):
                self.invoke(1, [KEY_GET], "not qualified")

    def test_failed_inference_never_retries_or_forwards_credentials(self) -> None:
        for status, body in (
            (401, FAKE_KEY.encode()),
            (404, b"not found"),
            (429, b'{"message":"provider-private-response"}'),
            (503, b"unavailable"),
            (307, b"redirect"),
            (200, b"provider-private-response"),
            (200, b" " * (64 * 1024 + 1)),
        ):
            with self.subTest(status=status, length=len(body)):
                self.overrides[INFERENCE_PATH] = (
                    status,
                    body,
                    {"Location": "/unapproved"},
                )
                self.invoke(
                    1,
                    [KEY_GET, INFERENCE_POST],
                    "not qualified",
                    "Check OpenRouter Activity",
                )

    def test_invalid_id_never_becomes_lookup_or_summary_markup(self) -> None:
        self.model_response["id"] = "gen-unsafe\nprovider-private-response"
        self.invoke(1, [KEY_GET, INFERENCE_POST], "No valid generation ID")

    def test_inference_without_verifiable_accounting_is_unqualified(self) -> None:
        for field, value in (
            ("id", "gen-other"),
            ("model", "openai/other"),
            ("model", "openai/gpt-5.4-mini-20270101"),
            ("provider_name", "Azure"),
            ("service_tier", "priority"),
            ("service_tier", None),
            ("is_byok", True),
            ("cancelled", True),
            ("native_tokens_prompt", 4097),
            ("native_tokens_completion", 513),
            ("native_tokens_completion", None),
            ("total_cost", 0.0101),
            ("total_cost", 0),
            ("total_cost", None),
        ):
            with (
                self.subTest(field=field, value=value),
                patch.dict(self.accounting, {field: value}),
            ):
                self.invoke(
                    1,
                    [KEY_GET, INFERENCE_POST, GENERATION_GET],
                    "not qualified",
                    GENERATION,
                )
        self.overrides[GENERATION_PATH] = (403, b"metadata access denied", {})
        self.invoke(
            1, [KEY_GET, INFERENCE_POST, GENERATION_GET], "HTTP 403", GENERATION
        )

    def test_delayed_accounting_retries_only_the_same_generation_get(self) -> None:
        self.generation_not_ready = 2
        self.model_response["model"] = "openai/gpt-5.4-mini-20260317"
        with patch.object(smoke, "sleep") as sleep:
            self.invoke(
                0,
                [KEY_GET, INFERENCE_POST, *([GENERATION_GET] * 3)],
                "smoke: passed",
                GENERATION,
                "$0.0003315",
            )
        self.assertEqual([call.args for call in sleep.call_args_list], [(1,), (2,)])

    def test_permanent_accounting_404_is_bounded_and_reports_generation(self) -> None:
        self.overrides[GENERATION_PATH] = (404, b"generation not visible", {})
        with patch.object(smoke, "sleep") as sleep:
            self.invoke(
                1,
                [KEY_GET, INFERENCE_POST, *([GENERATION_GET] * 5)],
                "not qualified",
                "HTTP 404",
                GENERATION,
            )
        self.assertEqual(
            [call.args for call in sleep.call_args_list], [(1,), (2,), (4,), (8,)]
        )

    def test_wrong_refused_or_incomplete_verdict_does_not_qualify(self) -> None:
        for verdict in (
            {"line": 1},
            {"line": 2.0},
            {"issue": "none"},
            {"extra": "provider-private-response"},
        ):
            with self.subTest(verdict=verdict), patch.dict(self.verdict, verdict):
                self.invoke(
                    1,
                    [KEY_GET, INFERENCE_POST, GENERATION_GET],
                    "not qualified",
                    GENERATION,
                )
        for response in (
            {"status": "incomplete"},
            {"model": "openai/gpt-5.4-mini-20270101"},
            {"output": [{"type": "function_call", "name": "unexpected"}]},
            {
                "output": [
                    {
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [
                            {"type": "refusal", "refusal": "provider-private-response"}
                        ],
                    }
                ]
            },
        ):
            with (
                self.subTest(response=response),
                patch.dict(self.model_response, response),
            ):
                self.invoke(
                    1,
                    [KEY_GET, INFERENCE_POST, GENERATION_GET],
                    "not qualified",
                    GENERATION,
                )


if __name__ == "__main__":
    unittest.main()
