from __future__ import annotations

import base64
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest.mock import MagicMock, patch

import controller
from github_app import GitHubApp, GitSource, Method
from intake import Comparison, enqueue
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
        git = shutil.which("git")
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
        enqueue(self.state, self.job)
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

    def test_handoff_has_pinned_objects_but_no_checkout_or_github_secret(self) -> None:
        prepared: list[Path] = []
        checks: list[dict[str, object]] = []
        reads = 0

        def transport(
            method: Method, path: str, token: str, payload: dict[str, object] | None
        ) -> tuple[int, bytes]:
            nonlocal reads
            code = 200
            if (method, path) == ("POST", "/app/installations/111/access_tokens"):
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

        def handoff(comparison: Comparison, repository: Path) -> Advisory:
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

        with (
            patch.object(subprocess, "run", side_effect=self.local_transport),
            patch("github_app._app_jwt", return_value="synthetic-jwt"),
        ):
            result = controller.run_advisory(
                self.state,
                self.allowlist,
                app=GitHubApp(123, self.state / "fixture.pem", transport=transport),
                git=self.git,
                review_snapshot=handoff,
            )
        self.assertEqual(result, "published")
        self.assertEqual(reads, 4)
        (check,) = checks
        self.assertEqual(check["head_sha"], self.job.head_sha)
        self.assertEqual(check["conclusion"], "neutral")
        self.assertIn("Example finding", json.dumps(check["output"]))
        self.assertFalse(prepared[0].exists())

    def test_revision_change_after_fetch_does_not_dispatch_or_publish(self) -> None:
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


if __name__ == "__main__":
    unittest.main()
