from __future__ import annotations

import base64
import json
import os
import subprocess
import tempfile
import traceback
import unittest
from collections import deque
from pathlib import Path
from unittest.mock import patch

from github_app import MAX_RESPONSE, GitHubApp, GitHubUnavailable, Method, _app_jwt
from intake import Comparison, Refused, object_value
from worker import Advisory, CurrentPull, Outcome, StaleComparison

JOB = Comparison(111, 222, 7, "main", "a" * 40, "b" * 40)
REPO = "SampleOrg/Target-Repo"
INSTALL = "/app/installations/111/access_tokens"
NUMERIC_REPO = "/repositories/222"
PULL = f"/repos/{REPO}/pulls/7"
CHECKS = f"/repos/{REPO}/check-runs"
APP_JWT = "synthetic-app-jwt"
APP_TOKEN = "ghs_987_synthetic.token-with-dots"
PR_READ = {"metadata": "read", "pull_requests": "read"}
CONTENTS_READ = {"metadata": "read", "contents": "read"}
CHECKS_WRITE = {"metadata": "read", "pull_requests": "read", "checks": "write"}
CLEAN = Advisory(Outcome.CLEAN, {"selected": 1, "settled": 1, "findings": []})


def pull_document() -> dict[str, object]:
    return {
        "number": JOB.pr_number,
        "state": "open",
        "draft": False,
        "base": {
            "ref": JOB.base_ref,
            "sha": JOB.base_sha,
            "repo": {"id": JOB.repository_id},
        },
        "head": {"sha": JOB.head_sha, "repo": {"id": JOB.repository_id}},
    }


def created_check() -> dict[str, object]:
    return {
        "head_sha": JOB.head_sha,
        "name": "RevKit advisory review",
        "status": "completed",
        "conclusion": "neutral",
    }


def minted(permissions: dict[str, str]) -> dict[str, object]:
    return {
        "token": APP_TOKEN,
        "permissions": permissions,
        "repository_selection": "selected",
        "repositories": [{"id": JOB.repository_id}],
    }


class GitHubAppTest(unittest.TestCase):
    def setUp(self) -> None:
        self.calls: list[tuple[Method, str, str, dict[str, object] | None]] = []
        self.responses: deque[tuple[int, object] | Exception] = deque()
        self.enterContext(patch("github_app._app_jwt", return_value=APP_JWT))
        self.app = GitHubApp(987, Path("fixture.pem"), transport=self.transport)
        self.allowlist = (
            Path(self.enterContext(tempfile.TemporaryDirectory())) / "allow.json"
        )
        self.write_allowlist(JOB.base_ref)

    def write_allowlist(self, base_ref: str) -> None:
        self.allowlist.write_text(
            json.dumps(
                {
                    "repositories": [
                        {
                            "installation_id": JOB.installation_id,
                            "repository_id": JOB.repository_id,
                            "base_ref": base_ref,
                        }
                    ]
                }
            ),
            encoding="utf-8",
        )

    def transport(
        self, method: Method, path: str, token: str, payload: dict[str, object] | None
    ) -> tuple[int, bytes]:
        self.calls.append((method, path, token, payload))
        reply = self.responses.popleft()
        if isinstance(reply, Exception):
            raise reply
        status, body = reply
        return status, body if isinstance(body, bytes) else json.dumps(body).encode()

    def grant(self, permissions: dict[str, str]) -> None:
        self.responses.extend(
            [
                (201, minted(permissions)),
                (200, {"id": JOB.repository_id, "full_name": REPO}),
            ]
        )

    def assert_mint(self, permissions: dict[str, str]) -> None:
        self.assertEqual(
            self.calls[0],
            (
                "POST",
                INSTALL,
                APP_JWT,
                {"repository_ids": [JOB.repository_id], "permissions": permissions},
            ),
        )

    def test_pull_is_resolved_from_numeric_repository_using_pr_read_only(self) -> None:
        pull = pull_document()
        self.grant(PR_READ)
        self.responses.append((200, pull))
        self.assertEqual(
            self.app.read_pull(JOB), CurrentPull(JOB.installation_id, pull)
        )
        self.assert_mint(PR_READ)
        self.assertEqual(
            self.calls[1:],
            [("GET", NUMERIC_REPO, APP_TOKEN, None), ("GET", PULL, APP_TOKEN, None)],
        )

    def test_source_returns_canonical_name_and_hides_its_contents_only_token(
        self,
    ) -> None:
        self.grant(CONTENTS_READ)
        source = self.app.source(JOB)
        self.assertEqual(source.repository, REPO)
        self.assertEqual(source.token, APP_TOKEN)
        self.assertNotIn(APP_TOKEN, repr(source))
        self.assert_mint(CONTENTS_READ)
        self.assertEqual(self.calls[1:], [("GET", NUMERIC_REPO, APP_TOKEN, None)])

    def test_mint_rejects_installation_repository_and_permission_drift(self) -> None:
        cases: tuple[dict[str, object], ...] = (
            {"installation_id": JOB.installation_id + 1},
            {"repositories": [{"id": JOB.repository_id + 1}]},
            {
                "repositories": [
                    {"id": JOB.repository_id},
                    {"id": JOB.repository_id + 1},
                ]
            },
            {"repositories": []},
            {"repository_selection": "all"},
            {"permissions": PR_READ | {"pull_requests": "write"}},
            {"permissions": PR_READ | {"issues": "write"}},
            {"permissions": {"metadata": "read"}},
            {"token": f"{APP_TOKEN}\r\nX-Injected: deliberate"},
        )
        for change in cases:
            with self.subTest(change=change):
                self.calls.clear()
                self.responses.append((201, minted(PR_READ) | change))
                with self.assertRaises(Refused) as caught:
                    self.app.read_pull(JOB)
                self.assertNotIn(APP_TOKEN, str(caught.exception))
                self.assertEqual(len(self.calls), 1)

    def test_missing_mint_repositories_requires_independent_scope_confirmation(
        self,
    ) -> None:
        grant = minted(CONTENTS_READ)
        del grant["repositories"]
        self.responses.extend(
            [
                (201, grant),
                (200, {"total_count": 1, "repositories": [{"id": JOB.repository_id}]}),
                (200, {"id": JOB.repository_id, "full_name": REPO}),
            ]
        )
        self.assertEqual(self.app.source(JOB).repository, REPO)
        self.assertEqual(
            self.calls[1:],
            [
                ("GET", "/installation/repositories?per_page=2", APP_TOKEN, None),
                ("GET", NUMERIC_REPO, APP_TOKEN, None),
            ],
        )
        self.calls.clear()
        self.responses.extend(
            [
                (201, grant),
                (200, {"total_count": 2, "repositories": [{"id": JOB.repository_id}]}),
            ]
        )
        with self.assertRaises(Refused):
            self.app.source(JOB)
        self.assertEqual(len(self.calls), 2)

    def test_numeric_lookup_rejects_mismatched_invalid_and_escaping_names(self) -> None:
        for repository in (
            {"id": 223, "full_name": REPO},
            {"id": 222, "full_name": "SampleOrg/.."},
            {"id": 222, "full_name": "SampleOrg/repo?query=token"},
            {"id": 222, "full_name": "https://other.example/path"},
        ):
            with self.subTest(repository=repository):
                self.calls.clear()
                self.responses.extend([(201, minted(PR_READ)), (200, repository)])
                with self.assertRaises(Refused):
                    self.app.read_pull(JOB)
                self.assertEqual(
                    [call[1] for call in self.calls], [INSTALL, NUMERIC_REPO]
                )

    def test_missing_get_is_unavailable_without_retry(self) -> None:
        self.responses.extend([(201, minted(PR_READ)), (404, APP_TOKEN)])
        self.assertIsNone(self.app.read_pull(JOB))
        self.grant(PR_READ)
        self.responses.append((404, APP_TOKEN))
        self.assertIsNone(self.app.read_pull(JOB))
        self.responses.extend([(201, minted(CONTENTS_READ)), (404, APP_TOKEN)])
        with self.assertRaises(GitHubUnavailable):
            self.app.source(JOB)
        self.assertEqual(
            [call[1] for call in self.calls],
            [INSTALL, NUMERIC_REPO, INSTALL, NUMERIC_REPO, PULL, INSTALL, NUMERIC_REPO],
        )

    def test_publication_rechecks_with_same_token_and_creates_one_neutral_check(
        self,
    ) -> None:
        self.grant(CHECKS_WRITE)
        self.responses.extend([(200, pull_document()), (201, created_check())])
        self.app.publish(JOB, CLEAN, allowlist=self.allowlist)
        self.assert_mint(CHECKS_WRITE)
        self.assertEqual(
            [call[1] for call in self.calls], [INSTALL, NUMERIC_REPO, PULL, CHECKS]
        )
        self.assertEqual(self.calls[-2], ("GET", PULL, APP_TOKEN, None))
        method, _, token, payload = self.calls[-1]
        self.assertEqual((method, token), ("POST", APP_TOKEN))
        self.assertEqual(
            payload,
            {
                "name": "RevKit advisory review",
                "head_sha": JOB.head_sha,
                "status": "completed",
                "conclusion": "neutral",
                "output": {
                    "title": "RevKit advisory review: clean",
                    "summary": (
                        "Advisory only; not a merge decision. This result applies only to the comparison below."
                        f'\n\n    PR #7\n    Base: "main" at {JOB.base_sha}'
                        f"\n    Head: {JOB.head_sha}\n\nCoverage: 1 / 1 selected paths settled."
                    ),
                },
            },
        )

    def test_publication_refuses_stale_pr_before_writing(self) -> None:
        changes = (
            {"head": {"sha": "c" * 40, "repo": {"id": JOB.repository_id}}},
            {"head": {"sha": JOB.head_sha, "repo": {"id": JOB.repository_id + 1}}},
            {
                "base": {
                    "ref": JOB.base_ref,
                    "sha": "c" * 40,
                    "repo": {"id": JOB.repository_id},
                }
            },
            {
                "base": {
                    "ref": "other",
                    "sha": JOB.base_sha,
                    "repo": {"id": JOB.repository_id},
                }
            },
            {"draft": True},
            {"state": "closed"},
        )
        for response in [
            (404, {}),
            *((200, pull_document() | change) for change in changes),
        ]:
            with self.subTest(response=response):
                self.calls.clear()
                self.grant(CHECKS_WRITE)
                self.responses.append(response)
                with self.assertRaises(StaleComparison):
                    self.app.publish(JOB, CLEAN, allowlist=self.allowlist)
                self.assertEqual(
                    [call[1] for call in self.calls], [INSTALL, NUMERIC_REPO, PULL]
                )

    def test_revocation_during_final_pr_read_prevents_the_check_post(self) -> None:
        def transport(
            method: Method, path: str, token: str, payload: dict[str, object] | None
        ) -> tuple[int, bytes]:
            reply = self.transport(method, path, token, payload)
            if (method, path) == ("GET", PULL):
                self.write_allowlist("other")
            return reply

        self.grant(CHECKS_WRITE)
        self.responses.append((200, pull_document()))
        app = GitHubApp(987, Path("fixture.pem"), transport=transport)
        with self.assertRaises(StaleComparison):
            app.publish(JOB, CLEAN, allowlist=self.allowlist)
        self.assertEqual(
            [call[1] for call in self.calls], [INSTALL, NUMERIC_REPO, PULL]
        )

    def test_possibly_dispatched_check_is_never_retried_or_reported_stale(self) -> None:
        for response in (
            (201, created_check() | {"head_sha": "c" * 40, "details": APP_TOKEN}),
            (201, created_check() | {"conclusion": "success"}),
            (201, b"invalid JSON " + APP_TOKEN.encode()),
            (201, b"x" * (MAX_RESPONSE + 1)),
            (302, {"location": "https://elsewhere.example/", "details": APP_TOKEN}),
            (500, {"message": APP_TOKEN}),
            OSError("secret transport error: " + APP_TOKEN + APP_JWT),
        ):
            with self.subTest(response_type=type(response)):
                self.calls.clear()
                self.grant(CHECKS_WRITE)
                self.responses.extend([(200, pull_document()), response])
                with self.assertRaises(GitHubUnavailable) as caught:
                    self.app.publish(JOB, CLEAN, allowlist=self.allowlist)
                diagnostic = "".join(traceback.format_exception(caught.exception))
                self.assertNotIn(APP_TOKEN, diagnostic)
                self.assertNotIn(APP_JWT, diagnostic)
                self.assertEqual(
                    [call[1] for call in self.calls],
                    [INSTALL, NUMERIC_REPO, PULL, CHECKS],
                )

    def test_check_includes_only_bounded_literal_findings_and_coverage(self) -> None:
        finding = {
            "path": "file\n@org/reviewer.md",
            "side": "base",
            "severity": "P1",
            "line": 17,
            "note": "line 1\n\n```\n<img src=tracking> @org/reviewer\u202e"
            + "🎯" * 20_000,
            "details": "untrusted-transcript-or-credential",
        }
        advisory = Advisory(
            Outcome.INCOMPLETE,
            {
                "selected": 2,
                "settled": 1,
                "findings": [finding] * 18,
                "transcript": APP_JWT,
            },
        )
        self.grant(CHECKS_WRITE)
        self.responses.extend([(200, pull_document()), (201, created_check())])
        self.app.publish(JOB, advisory, allowlist=self.allowlist)
        output = object_value(object_value(self.calls[-1][3]).get("output"))
        self.assertEqual(output["title"], "RevKit advisory review: incomplete")
        summary = output["summary"]
        assert isinstance(summary, str)
        self.assertNotIn(APP_JWT, summary)
        self.assertNotIn("untrusted-transcript-or-credential", summary)
        self.assertNotIn("\u202e", summary)
        self.assertLess(len(summary.encode()), 30_000)
        self.assertIn("Coverage: 1 / 2 selected paths settled.", summary)
        self.assertIn("Showing 15 of 18 findings.", summary)
        lines = summary.splitlines()
        findings = [line for line in lines if line.startswith("    P1 base ")]
        self.assertEqual(len(findings), 15)
        self.assertTrue(
            all('"file\\n@org/reviewer.md":17' in line for line in findings)
        )
        self.assertTrue(all("```" not in line or line in findings for line in lines))

    def test_partial_coverage_cannot_publish_as_clean(self) -> None:
        with self.assertRaises(Refused):
            self.app.publish(
                JOB,
                Advisory(Outcome.CLEAN, {"selected": 1, "settled": 0, "findings": []}),
                allowlist=self.allowlist,
            )
        self.assertEqual(self.calls, [])

    def test_default_https_does_not_follow_redirects_or_read_error_bodies(self) -> None:
        with (
            patch.dict(os.environ, {"HTTPS_PROXY": "http://elsewhere.example:8080"}),
            patch("github_app.http.client.HTTPSConnection") as connection,
        ):
            app = GitHubApp(987, Path("fixture.pem"))
            conn = connection.return_value
            response = conn.getresponse.return_value.__enter__.return_value
            response.status = 302
            with self.assertRaisesRegex(GitHubUnavailable, r"HTTP 302"):
                app.read_pull(JOB)
            connection.assert_called_once()
            self.assertEqual(connection.call_args.args, ("api.github.com",))
            self.assertGreater(connection.call_args.kwargs["timeout"], 0)
            conn.request.assert_called_once()
            self.assertEqual(conn.request.call_args.args, ("POST", INSTALL))
            self.assertEqual(
                conn.request.call_args.kwargs["headers"]["Authorization"],
                f"Bearer {APP_JWT}",
            )
            response.read.assert_not_called()


class SigningTest(unittest.TestCase):
    def test_rs256_jwt_signed_from_private_regular_file(self) -> None:
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        key = root / "app.pem"
        public = root / "public.pem"
        signature_file = root / "signature"
        openssl = {"PATH": os.defpath}
        with os.fdopen(
            os.open(key, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb"
        ) as stream:
            subprocess.run(
                [
                    "openssl",
                    "genpkey",
                    "-algorithm",
                    "RSA",
                    "-pkeyopt",
                    "rsa_keygen_bits:2048",
                ],
                env=openssl,
                stdout=stream,
                stderr=subprocess.DEVNULL,
                check=True,
                timeout=10,
            )
        subprocess.run(
            ["openssl", "pkey", "-in", str(key), "-pubout", "-out", str(public)],
            env=openssl,
            check=True,
            capture_output=True,
            timeout=10,
        )
        with patch("github_app.time.time", return_value=1000):
            header, payload, signature = _app_jwt(987, key).split(".")
        self.assertEqual(
            json.loads(base64.urlsafe_b64decode(header + "==")),
            {"alg": "RS256", "typ": "JWT"},
        )
        self.assertEqual(
            json.loads(base64.urlsafe_b64decode(payload + "==")),
            {"iss": "987", "iat": 940, "exp": 1300},
        )
        signature_file.write_bytes(base64.urlsafe_b64decode(signature + "=="))
        subprocess.run(
            [
                "openssl",
                "dgst",
                "-sha256",
                "-verify",
                str(public),
                "-signature",
                str(signature_file),
            ],
            env=openssl,
            input=f"{header}.{payload}".encode(),
            check=True,
            capture_output=True,
            timeout=10,
        )

    def test_refuses_readable_symlink_or_nonregular_key_with_safe_diagnostic(
        self,
    ) -> None:
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        key = root / "synthetic-sensitive-filename"
        key.write_text("synthetic key contents")
        key.chmod(0o640)
        link = root / "link.pem"
        link.symlink_to(key)
        fifo = root / "pipe.pem"
        os.mkfifo(fifo, 0o600)
        for path, error, message in (
            (key, Refused, "owner-only regular GitHub App key file"),
            (link, GitHubUnavailable, "Could not read the App key"),
            (fifo, Refused, "owner-only regular GitHub App key file"),
        ):
            with (
                self.subTest(path=path.name),
                self.assertRaisesRegex(error, message) as caught,
            ):
                GitHubApp(987, path).check_key()
            diagnostic = "".join(traceback.format_exception(caught.exception))
            self.assertNotIn(key.name, diagnostic)
            self.assertNotIn("synthetic key contents", diagnostic)
