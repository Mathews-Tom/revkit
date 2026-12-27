from __future__ import annotations

import base64
import json
import os
import secrets
import shutil
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path
from typing import Any
from unittest.mock import MagicMock, patch

import controller
from github_app import GitHubApp, GitSource, Method
from intake import Comparison, enqueue
from test_intake import pull_event
from test_receiver import post, running_server, signature
from test_worker import current_pull
from worker import Advisory, CurrentPull, Outcome, status

LOCAL_TOKEN = "test-fetch-token-not-a-credential"
GIT_RUN = subprocess.run


class ControllerTest(unittest.TestCase):
    def setUp(self) -> None:
        self.directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.state = self.directory / "state"
        self.state.mkdir(mode=0o700)
        self.repo = self.directory / "fixture"
        self.repo.mkdir()
        git = os.environ.get("REVKIT_SELF_HOSTED_E2E_GIT") or shutil.which("git")
        self.assertIsNotNone(git)
        assert git is not None
        self.git = Path(git).absolute()
        self.enterContext(patch.dict(os.environ, {"GH_TOKEN": "fixture-parent-value"}))
        self.git_fixture("init", "--quiet", "--template=")
        source = self.repo / "example.txt"
        source.write_text("first version\n", encoding="utf-8")
        self.git_fixture("add", "example.txt")
        self.git_fixture("commit", "--quiet", "-m", "base")
        base = self.git_fixture("rev-parse", "HEAD")
        source.write_text("second version\n", encoding="utf-8")
        self.git_fixture("commit", "--quiet", "-am", "head")
        head = self.git_fixture("rev-parse", "HEAD")
        self.job = Comparison(111, 222, 7, "main", base, head)
        self.allowlist = self.directory / "allowlist.json"
        self.allowlist.write_text(
            json.dumps(
                {
                    "repositories": [
                        {
                            "installation_id": 111,
                            "repository_id": 222,
                            "base_ref": "main",
                        }
                    ]
                }
            ),
            encoding="utf-8",
        )
        self.app = MagicMock(spec=GitHubApp)
        self.app.source.return_value = GitSource("test/fixture", LOCAL_TOKEN)

    def git_fixture(self, *args: str) -> str:
        return GIT_RUN(
            [
                str(self.git),
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                f"core.hooksPath={os.devnull}",
                *args,
            ],
            cwd=self.repo,
            env={
                "PATH": os.defpath,
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_CONFIG_GLOBAL": os.devnull,
            },
            timeout=5,
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()

    def local_transport(
        self, args: list[str], **kwargs: Any
    ) -> subprocess.CompletedProcess[bytes]:
        env: dict[str, str] = kwargs["env"]
        self.assertNotIn(LOCAL_TOKEN, " ".join(args))
        self.assertNotIn("GH_TOKEN", env)
        if "fetch" not in args:
            self.assertNotIn("REVKIT_GIT_HEADER", env)
            return GIT_RUN(args, **kwargs)
        self.assertEqual(
            args[-3:],
            [
                "https://github.com/test/fixture.git",
                self.job.base_sha,
                self.job.head_sha,
            ],
        )
        self.assertIn("--no-recurse-submodules", args)
        self.assertIn("http.followRedirects=false", args)
        self.assertEqual(
            base64.b64decode(
                env["REVKIT_GIT_HEADER"].removeprefix("Authorization: Basic ")
            ).decode(),
            f"x-access-token:{LOCAL_TOKEN}",
        )
        # Substitute a real local Git source only at the test transport boundary.
        local = [a for a in args[:-3] if not a.startswith("--config-env=")]
        kwargs["env"] = {k: v for k, v in env.items() if k != "REVKIT_GIT_HEADER"} | {
            "GIT_ALLOW_PROTOCOL": "file"
        }
        return GIT_RUN([*local, str(self.repo), *args[-2:]], **kwargs)

    def test_signed_delivery_reaches_advisory_check_via_controller(self) -> None:
        prepared: list[Path] = []
        checks: list[dict[str, object]] = []
        reads = 0
        app_reachable = False

        def transport(
            method: Method, path: str, token: str, payload: dict[str, object] | None
        ) -> tuple[int, bytes]:
            nonlocal reads
            body: dict[str, object]
            code = 200
            if (method, path) == ("GET", "/app"):
                self.assertEqual(token, "synthetic-jwt")
                if not app_reachable:
                    return 503, b""
                body = {"id": 123}
            elif (method, path) == ("POST", "/app/installations/111/access_tokens"):
                self.assertEqual(token, "synthetic-jwt")
                assert payload is not None
                self.assertEqual(payload["repository_ids"], [222])
                body = {
                    "token": LOCAL_TOKEN,
                    "repositories": [{"id": 222}],
                    "permissions": payload["permissions"],
                }
                code = 201
            else:
                self.assertEqual(token, LOCAL_TOKEN)
                if (method, path) == ("GET", "/repositories/222"):
                    body = {"id": 222, "full_name": "test/fixture"}
                elif (method, path) == ("GET", "/repos/test/fixture/pulls/7"):
                    reads += 1
                    body = current_pull(self.job)
                elif (method, path) == ("POST", "/repos/test/fixture/check-runs"):
                    assert payload is not None
                    checks.append(payload)
                    body = payload
                    code = 201
                else:
                    self.fail(f"Unexpected fixture request: {method} {path}")
            return code, json.dumps(body).encode()

        helper = self.directory / "review"
        reviewer_uid = 901
        key_file = self.directory / "fixture.pem"

        def handoff(
            comparison: Comparison, repository: Path, **options: object
        ) -> Advisory:
            self.assertEqual(
                options,
                {"git": self.git, "helper": helper, "reviewer_uid": reviewer_uid},
            )
            self.assertEqual(comparison, self.job)
            self.assertEqual([path.name for path in repository.iterdir()], [".git"])
            config = (repository / ".git" / "config").read_text(encoding="utf-8")
            self.assertNotIn(LOCAL_TOKEN, config)
            self.assertNotIn("github.com", config)
            self.assertEqual(reads, 2)
            prepared.append(repository)
            return Advisory(
                Outcome.FINDINGS,
                {
                    "selected": 1,
                    "settled": 1,
                    "findings": [
                        {
                            "path": "example.txt",
                            "side": "head",
                            "severity": "P2",
                            "line": 1,
                            "note": "Example finding",
                        }
                    ],
                },
            )

        key = secrets.token_hex(32).encode("ascii")
        secret_file = self.directory / "webhook-secret"
        secret_file.touch(mode=0o600)
        secret_file.write_bytes(key)
        body = json.dumps(
            pull_event(base=self.job.base_sha, head=self.job.head_sha)
        ).encode()
        signed = signature(key, body)
        argv = [
            "controller.py",
            "--state-dir",
            str(self.state),
            "--config",
            str(self.allowlist),
            "--app-id",
            "123",
            "--app-key-file",
            str(key_file),
            "--git",
            str(self.git),
            "--reviewer-helper",
            str(helper),
            "--reviewer-uid",
            str(reviewer_uid),
        ]
        output = StringIO()
        with (
            patch.object(subprocess, "run", side_effect=self.local_transport),
            patch("github_app._app_jwt", return_value="synthetic-jwt"),
            patch.object(
                controller,
                "GitHubApp",
                return_value=GitHubApp(123, key_file, transport=transport),
            ),
            patch.object(controller, "probe_reviewer") as probe,
            patch.object(controller, "launch_review", side_effect=handoff),
            redirect_stdout(output),
        ):
            # The receiver can have just created the DB file without a schema yet.
            (self.state / "queue.sqlite3").touch(mode=0o600)
            with patch("sys.argv", [*argv, "--once"]):
                self.assertEqual(controller.main(), 0)
            self.assertEqual(list(status(self.state)), [])
            with running_server(self.state, self.allowlist, secret_file) as port:
                self.assertEqual(post(port, body, signed), 202)
            with patch("sys.argv", [*argv, "--watch"]), redirect_stderr(StringIO()):
                self.assertEqual(controller.main(), 1)
            self.assertEqual(next(status(self.state))["state"], "queued")
            app_reachable = True
            with (
                patch("sys.argv", [*argv, "--watch"]),
                patch("controller.time.sleep", side_effect=KeyboardInterrupt),
            ):
                self.assertEqual(controller.main(), 130)
            probe.assert_called_with(helper, reviewer_uid)
            self.assertEqual(next(status(self.state))["state"], "published")
            with running_server(self.state, self.allowlist, secret_file) as port:
                self.assertEqual(post(port, body, signed), 204)
            with patch("sys.argv", [*argv, "--once"]):
                self.assertEqual(controller.main(), 0)
        self.assertEqual(output.getvalue().splitlines(), ["idle", "published", "idle"])
        self.assertEqual(reads, 4)
        (check,) = checks
        self.assertEqual(check["head_sha"], self.job.head_sha)
        self.assertEqual(check["conclusion"], "neutral")
        self.assertIn("Example finding", json.dumps(check["output"]))
        self.assertFalse(prepared[0].exists())

    def test_revision_change_after_fetch_does_not_dispatch_or_publish(self) -> None:
        enqueue(self.state, self.job)
        changed = self.job._replace(head_sha="f" * 40)
        self.app.read_pull.side_effect = [
            CurrentPull(self.job.installation_id, current_pull(self.job)),
            CurrentPull(self.job.installation_id, current_pull(changed)),
        ]
        review = MagicMock()
        with patch.object(subprocess, "run", side_effect=self.local_transport):
            result = controller.run_advisory(
                self.state,
                self.allowlist,
                app=self.app,
                git=self.git,
                review_snapshot=review,
            )
        self.assertEqual(result, "stale")
        self.assertEqual(next(status(self.state))["state"], "stale")
        self.app.source.assert_called_once_with(self.job)
        review.assert_not_called()
        self.app.publish.assert_not_called()

    def test_scope_revoked_during_final_pull_read_prevents_handoff(self) -> None:
        enqueue(self.state, self.job)

        def read_pull(comparison: Comparison) -> CurrentPull:
            if self.app.read_pull.call_count == 2:
                self.allowlist.write_text(
                    '{"repositories":[{"installation_id":111,"repository_id":222,'
                    '"base_ref":"other"}]}',
                    encoding="utf-8",
                )
            return CurrentPull(comparison.installation_id, current_pull(comparison))

        self.app.read_pull.side_effect = read_pull
        review = MagicMock(return_value=Advisory(Outcome.CLEAN, {}))
        with patch.object(subprocess, "run", side_effect=self.local_transport):
            result = controller.run_advisory(
                self.state,
                self.allowlist,
                app=self.app,
                git=self.git,
                review_snapshot=review,
            )
        self.assertEqual(result, "stale")
        self.assertEqual(next(status(self.state))["state"], "stale")
        self.app.source.assert_called_once_with(self.job)
        review.assert_not_called()
        self.app.publish.assert_not_called()


if __name__ == "__main__":
    unittest.main()
