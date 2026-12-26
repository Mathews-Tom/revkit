from __future__ import annotations

import json
import os
import tempfile
import unittest
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from subprocess import CompletedProcess
from threading import Event, Thread
from typing import cast
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import openrouter_review as terra
import openrouter_smoke as transport
import review
from fixture_codex import finding_anchor

FAKE_KEY = "sk-or-v1-terra-loopback-only"
GENERATION = "gen-terra-loopback"
CANONICAL_TERRA = "openai/gpt-6.1-terra-20261026"
BODY_ONLY = "Digest-bound review prompt.\n"


class TerraReviewTest(unittest.TestCase):
    def setUp(self) -> None:
        self.calls: list[tuple[str, str]] = []
        self.sent: dict[str, object] = {}
        self.inference_status = 200
        self.clean = False
        self.dynamic_anchor = False
        self.directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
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
        worker = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01})
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(server.shutdown)
        self.enterContext(
            patch.object(transport, "API", f"http://127.0.0.1:{server.server_port}")
        )

    def respond(self, handler: BaseHTTPRequestHandler) -> None:
        self.calls.append((handler.command, handler.path))
        status = 200
        body: dict[str, object]
        if handler.headers.get("Authorization") != f"Bearer {FAKE_KEY}":
            status, body = 403, {}
        elif handler.path == "/key":
            body = {
                "data": {
                    "is_free_tier": False,
                    "is_management_key": False,
                    "limit": 1,
                    "limit_remaining": 0.9,
                    "limit_reset": None,
                }
            }
        elif handler.path == f"/generation?id={GENERATION}":
            body = {
                "data": {
                    "id": GENERATION,
                    "model": CANONICAL_TERRA,
                    "provider_name": "OpenAI",
                    "service_tier": "default",
                    "is_byok": False,
                    "cancelled": False,
                    "native_tokens_prompt": 500,
                    "native_tokens_completion": 120,
                    "total_cost": 0.0011,
                }
            }
        elif handler.path == "/responses":
            self.sent = json.loads(
                handler.rfile.read(int(handler.headers["Content-Length"]))
            )
            if self.inference_status != 200:
                handler.send_error(self.inference_status)
                return
            anchor = (
                finding_anchor(str(self.sent["input"])) if self.dynamic_anchor else "a3"
            )
            verdict = (
                {"path": "example.py", "verdict": "clean", "findings": []}
                if self.clean
                else {
                    "path": "example.py",
                    "verdict": "finding",
                    "findings": [
                        {
                            "severity": "P2",
                            "anchor_id": anchor,
                            "note": "Negative trial days violate the contract.",
                        }
                    ],
                }
            )
            body = {
                "id": GENERATION,
                "model": CANONICAL_TERRA,
                "status": "completed",
                "output": [
                    {
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [
                            {
                                "type": "output_text",
                                "text": json.dumps(
                                    {"complete": True, "verdicts": [verdict]}
                                ),
                            }
                        ],
                    }
                ],
            }
        else:
            status, body = 404, {}
        encoded = json.dumps(body).encode()
        handler.send_response(status)
        handler.send_header("Content-Type", "application/json")
        handler.send_header("Content-Length", str(len(encoded)))
        handler.end_headers()
        handler.wfile.write(encoded)

    def post(self, agent_dir: Path, request: dict[str, object]) -> bytes:
        config = json.loads((agent_dir / "models.yml").read_text())["providers"][
            "revkit-openrouter"
        ]
        target = str(config["baseUrl"]) + "/chat/completions"
        headers = {"Authorization": f"Bearer {config['apiKey']}"}
        self.assertNotIn(FAKE_KEY, str(config))
        with urlopen(
            Request(target, data=json.dumps(request).encode(), headers=headers),
            timeout=5,
        ) as response:
            return cast("bytes", response.read())

    def test_only_bound_prompt_is_sent_and_inference_is_single_shot(self) -> None:
        agent = self.directory / "agent"
        gateway = terra.OpenRouterReview(
            FAKE_KEY, sha256(BODY_ONLY.encode()).hexdigest()
        )
        request = {
            "model": "terra",
            "stream": True,
            "messages": [
                {"role": "system", "content": "private harness context"},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "private harness context"},
                        {"type": "text", "text": BODY_ONLY},
                    ],
                },
            ],
        }
        with gateway.serve(agent):
            for invalid in (
                {"tools": [{"type": "function"}]},
                {"messages": [{"role": "user", "content": "other source"}]},
            ):
                with self.assertRaises(HTTPError) as failure:
                    self.post(agent, request | invalid)
                failure.exception.close()
            self.assertEqual(self.calls, [])
            self.assertIn(b"Negative trial days", self.post(agent, request))
            with self.assertRaises(HTTPError) as repeated:
                self.post(agent, request)
            repeated.exception.close()
        self.assertEqual(
            self.calls,
            [("POST", "/responses"), ("GET", f"/generation?id={GENERATION}")],
        )
        self.assertEqual(self.sent["input"], BODY_ONLY)
        self.assertEqual(self.sent["model"], "openai/gpt-6.1-terra")
        self.assertEqual(self.sent["max_output_tokens"], 2048)
        self.assertEqual(self.sent["service_tier"], "default")
        self.assertEqual(
            self.sent["provider"],
            {
                "only": ["openai"],
                "allow_fallbacks": False,
                "require_parameters": True,
                "data_collection": "deny",
                "max_price": {"prompt": 1, "completion": 5, "request": 0},
            },
        )
        self.assertIs(self.sent["store"], False)
        self.assertNotIn("tools", self.sent)
        self.assertNotIn("private harness context", json.dumps(self.sent))

    def test_inference_error_does_not_allow_a_second_post(self) -> None:
        self.inference_status = 429
        gateway = terra.OpenRouterReview(
            FAKE_KEY, sha256(BODY_ONLY.encode()).hexdigest()
        )
        request = {
            "model": "terra",
            "stream": True,
            "messages": [{"role": "user", "content": BODY_ONLY}],
        }
        with self.assertRaisesRegex(transport.SmokeError, "HTTP 429"):
            gateway.turn(request)
        with self.assertRaisesRegex(transport.SmokeError, "already attempted"):
            gateway.turn(request)
        self.assertEqual(self.calls, [("POST", "/responses")])

    def test_relay_closes_without_waiting_for_a_stalled_provider(self) -> None:
        agent = self.directory / "agent"
        gateway = terra.OpenRouterReview(
            FAKE_KEY, sha256(BODY_ONLY.encode()).hexdigest()
        )
        request = {
            "model": "terra",
            "stream": True,
            "messages": [{"role": "user", "content": BODY_ONLY}],
        }
        started, release, finished = Event(), Event(), Event()

        def upstream(*args: object, **kwargs: object) -> dict[str, object]:
            started.set()
            release.wait(3)
            finished.set()
            raise transport.SmokeError("Simulated slow provider")

        errors: list[int] = []

        def submit() -> None:
            try:
                self.post(agent, request)
            except HTTPError as error:
                errors.append(error.code)
                error.close()

        client = Thread(target=submit)
        with patch.object(terra, "request_json", side_effect=upstream) as infer:
            try:
                with gateway.serve(agent):
                    client.start()
                    self.assertTrue(started.wait(2))
                    with self.assertRaises(HTTPError) as repeated:
                        self.post(agent, request)
                    repeated.exception.close()
                self.assertFalse(finished.is_set())
            finally:
                release.set()
                client.join(5)
            infer.assert_called_once()
        self.assertEqual(errors, [400])

    def test_verified_billing_survives_execution_and_verdict_failures(self) -> None:
        mode = "openrouter-pr-smoke"
        config = review.Config("test/control", "test/target", "main", "gpt-5.4", False)
        base, head = "a" * 40, "b" * 40
        paths = ["example.py"]
        request = {
            "model": "terra",
            "stream": True,
            "messages": [{"role": "user", "content": BODY_ONLY}],
        }
        plan = {
            "kind": "plan",
            "schema_version": 1,
            "comparison": {"requested_base": base, "base": base, "head": head},
            "trusted_base": base,
            "checks": [],
            "unit": paths,
            "admission": {"status": "admitted"},
            "capacity": {
                "unassigned_selected_paths": [],
                "units": [
                    {
                        "paths": paths,
                        "admission": {
                            "changed_lines": 2,
                            "prompt_bytes": len(BODY_ONLY),
                        },
                        "prompt_sha256": sha256(BODY_ONLY.encode()).hexdigest(),
                    }
                ],
            },
        }

        def run(
            args: list[str], cwd: Path, env: dict[str, str], **kwargs: object
        ) -> CompletedProcess[bytes]:
            if args[1] == "plan":
                return CompletedProcess(args, 0, json.dumps(plan).encode())
            self.post(Path(env["PI_CODING_AGENT_DIR"]), request)
            if failure == "unavailable":
                raise review.Unavailable("RevKit exceeded its execution window.")
            return CompletedProcess(args, 0, b'{"kind":"wrong-report"}')

        for failure in ("unavailable", "refused"):
            with self.subTest(failure=failure):
                self.calls.clear()
                temp = self.directory / failure
                root = temp / "revkit-pr-review"
                (root / "home").mkdir(parents=True)
                review.store(
                    root / "input.json", {"base": base, "head": head, "number": 0}
                )
                summary = temp / "summary.md"
                settings = {
                    "RUNNER_TEMP": str(temp),
                    "GITHUB_EVENT_NAME": "workflow_dispatch",
                    "GITHUB_REPOSITORY": config.control_repository,
                    "GITHUB_REF": "refs/heads/main",
                    "CONTROL_DEFAULT_BRANCH": "main",
                    "GITHUB_STEP_SUMMARY": str(summary),
                    "REVIEW_MODE": mode,
                    "OPENROUTER_REVIEW_APPROVED": "true",
                    "OPENROUTER_REVIEW_API_KEY": FAKE_KEY,
                    "REVKIT_BIN": "/revkit",
                    "OMP_BIN": "/omp",
                }
                with (
                    patch.dict(os.environ, settings, clear=True),
                    patch.object(review, "load_config", return_value=config),
                    patch.object(review, "verify_control"),
                    patch.object(review, "git", return_value=base),
                    patch.object(review, "run", side_effect=run),
                ):
                    with patch.object(review.sys, "argv", ["review.py", "review"]):
                        self.assertEqual(review.main(), 1)
                    with patch.object(review.sys, "argv", ["review.py", "publish"]):
                        self.assertEqual(review.main(), 1)
                content = summary.read_text()
                self.assertIn(f"RevKit advisory review: {failure}", content)
                self.assertIn(GENERATION, content)
                self.assertIn("$0.0011", content)
                self.assertEqual(self.calls.count(("POST", "/responses")), 1)

    def test_live_openrouter_needs_both_approvals_before_preparation(self) -> None:
        config = review.Config("test/control", "test/target", "main", "gpt-5.4", True)
        for settings, reason in (
            ({}, "Explicitly approve"),
            ({"OPENROUTER_REVIEW_APPROVED": "true"}, "Enable the approved"),
        ):
            with (
                patch.dict(os.environ, settings, clear=True),
                self.assertRaisesRegex(review.Refused, reason),
            ):
                review.prepare(self.directory, config, "openrouter-review", "1")
        self.assertFalse((self.directory / "repository").exists())
        self.assertEqual(self.calls, [])

    @unittest.skipUnless(
        os.environ.get("REVKIT_ACTIONS_E2E_BIN")
        and os.environ.get("OMP_ACTIONS_E2E_BIN"),
        "set the absolute paths to RevKit 0.7.0 and OMP 19.8.14",
    )
    def test_real_revkit_and_omp_validate_synthetic_pr_review_over_loopback(
        self,
    ) -> None:
        self.dynamic_anchor = True
        summary = self.directory / "summary.md"
        settings = {
            "PATH": os.environ["PATH"],
            "REVKIT_BIN": os.environ["REVKIT_ACTIONS_E2E_BIN"],
            "OMP_BIN": os.environ["OMP_ACTIONS_E2E_BIN"],
            "OPENROUTER_REVIEW_APPROVED": "true",
            "OPENROUTER_LIVE_ENABLED": "true",
            "OPENROUTER_REVIEW_API_KEY": FAKE_KEY,
            "REVKIT_TARGET_TOKEN": "fixture-target-token",
            "GITHUB_STEP_SUMMARY": str(summary),
        }
        config = review.Config("test/control", "test/target", "main", "gpt-5.4", True)
        with (
            patch.dict(os.environ, settings, clear=True),
            patch.object(review, "verify_control"),
        ):
            src = self.directory / "source"
            src.mkdir()
            (self.directory / "home").mkdir()
            pull = review.synthetic(src, require_nonnegative=True)
            pr = review.Pull(pull.base, pull.head, 1)

            def fetch(
                repo: Path, config: review.Config, pinned: review.Pull, token: str
            ) -> None:
                self.assertEqual(pinned, pr)
                review.git(repo, "init", "--quiet", "--template=")
                review.git(repo, "fetch", "--quiet", str(src), pinned.base, pinned.head)

            with (
                patch.object(review, "fetch_pull", side_effect=fetch),
                patch.object(review, "lookup", return_value=pr),
            ):
                root = self.directory / "live"
                root.mkdir()
                refused = self.directory / "unapproved-head"
                refused.mkdir()
                with (
                    patch.dict(os.environ, {"OPENROUTER_APPROVED_HEAD": pr.base}),
                    self.assertRaisesRegex(review.Stale, "explicitly approved commit"),
                ):
                    review.prepare(refused, config, "openrouter-review", "1")
                self.assertFalse((refused / "input.json").exists())
                with patch.dict(os.environ, {"OPENROUTER_APPROVED_HEAD": pr.head}):
                    review.prepare(root, config, "openrouter-review", "1")
                review.run_review(root, config, "openrouter-review")
                self.assertEqual(review.publish(root, config, "openrouter-review"), 0)
                self.assertIn("example.py&quot;:3", summary.read_text())
                self.assertIn("$0.0011", summary.read_text())
                self.assertEqual(
                    self.calls,
                    [
                        ("GET", "/key"),
                        ("POST", "/responses"),
                        ("GET", f"/generation?id={GENERATION}"),
                    ],
                )
                self.assertNotIn("fixture-target-token", json.dumps(self.sent))

            with (
                patch.dict(os.environ, {"OPENROUTER_LIVE_ENABLED": "false"}),
                patch.object(review, "lookup") as lookup,
            ):
                disabled = review.Config(
                    config.control_repository,
                    config.target_repository,
                    config.base_branch,
                    config.model,
                    False,
                )
                for self.clean, result in ((False, 0), (True, 1)):
                    self.calls.clear()
                    summary.unlink()
                    smoke = self.directory / f"smoke-{result}"
                    smoke.mkdir()
                    review.prepare(smoke, disabled, "openrouter-pr-smoke", "")
                    review.run_review(smoke, disabled, "openrouter-pr-smoke")
                    self.assertEqual(
                        review.publish(smoke, disabled, "openrouter-pr-smoke"), result
                    )
                    expected = (
                        "expected finding at example.py:3"
                        if self.clean
                        else "example.py&quot;:3"
                    )
                    self.assertIn(expected, summary.read_text())
                    self.assertEqual(self.calls.count(("POST", "/responses")), 1)
            lookup.assert_not_called()


if __name__ == "__main__":
    unittest.main()
