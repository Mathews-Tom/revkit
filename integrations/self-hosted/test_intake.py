from __future__ import annotations

import hmac
import json
import os
import secrets
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

SCRIPT = Path(__file__).with_name("intake.py")
BASE = "a" * 40
HEAD = "b" * 40


def pull_event(
    action: str = "opened", *, base: str = BASE, head: str = HEAD
) -> dict[str, Any]:
    return {
        "action": action,
        "installation": {"id": 111},
        "repository": {"id": 222},
        "number": 7,
        "pull_request": {
            "number": 7,
            "state": "open",
            "draft": False,
            "base": {"repo": {"id": 222}, "ref": "main", "sha": base},
            "head": {"repo": {"id": 222}, "sha": head},
            "body": "PR contents are not queue data",
        },
    }


class IntakeTest(unittest.TestCase):
    def setUp(self) -> None:
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.state = root / "state"
        self.state.mkdir(mode=0o700)
        self.body = root / "delivery.json"
        self.signature = root / "signature.txt"
        self.config = root / "allowlist.json"
        self.config.write_text(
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
        self.key = secrets.token_hex(32).encode("ascii")
        self.key_file = root / "webhook-secret"
        self.key_file.write_bytes(self.key + b"\n")
        os.chmod(self.key_file, 0o600)

    def invoke(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(SCRIPT), *args, "--state-dir", str(self.state)],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )

    def ingest(
        self, body: bytes | dict[str, Any], *, valid_signature: bool = True
    ) -> subprocess.CompletedProcess[str]:
        if not isinstance(body, bytes):
            body = json.dumps(body, indent=2).encode("utf-8") + b"\n"
        self.body.write_bytes(body)
        signed = body if valid_signature else body + b" "
        self.signature.write_text(
            f"sha256={hmac.digest(self.key, signed, 'sha256').hex()}\n",
            encoding="ascii",
        )
        return self.invoke(
            "ingest",
            str(self.body),
            "--signature-file",
            str(self.signature),
            "--secret-file",
            str(self.key_file),
            "--config",
            str(self.config),
        )

    def assert_status(
        self, result: subprocess.CompletedProcess[str], status: str
    ) -> None:
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), status)

    def test_signed_comparison_persists_and_only_exact_comparisons_deduplicate(
        self,
    ) -> None:
        self.assert_status(self.ingest(pull_event()), "queued")
        self.assert_status(self.ingest(pull_event()), "duplicate")
        self.assert_status(self.ingest(pull_event("ready_for_review")), "duplicate")
        self.assert_status(
            self.ingest(pull_event("synchronize", head="c" * 40)), "queued"
        )
        self.assert_status(
            self.ingest(pull_event("synchronize", base="d" * 40)), "queued"
        )
        result = self.invoke("list")
        self.assertEqual(result.returncode, 0, result.stderr)
        first = {
            "installation_id": 111,
            "repository_id": 222,
            "pr_number": 7,
            "base_ref": "main",
            "base_sha": BASE,
            "head_sha": HEAD,
        }
        self.assertEqual(
            [json.loads(line) for line in result.stdout.splitlines()],
            [first, first | {"head_sha": "c" * 40}, first | {"base_sha": "d" * 40}],
        )
        raw_queue = (self.state / "queue.sqlite3").read_bytes()
        self.assertNotIn(b"PR contents are not queue data", raw_queue)
        self.assertNotIn(self.key, raw_queue)

    def test_invalid_signature_and_malformed_signed_body_never_create_state(
        self,
    ) -> None:
        for body, valid, message in (
            (b"not JSON", False, "signature did not verify"),
            (b"not JSON", True, "Invalid intake JSON"),
            (b" " * (256 * 1024 + 1), True, "size limit"),
        ):
            with self.subTest(valid=valid, message=message):
                result = self.ingest(body, valid_signature=valid)
                self.assertEqual(result.returncode, 1)
                self.assertIn(message, result.stderr)
                self.assertEqual(list(self.state.iterdir()), [])

    def test_scope_exclusions_and_invalid_exact_ids_do_not_enqueue(self) -> None:
        cases = (
            (("installation", "id"), 112, "ignored"),
            (("repository", "id"), 223, "ignored"),
            (("pull_request", "base", "ref"), "unapproved", "ignored"),
            (("pull_request", "base", "repo", "id"), 333, "ignored"),
            (("pull_request", "head", "repo", "id"), 333, "ignored"),
            (("pull_request", "head", "repo"), None, "ignored"),
            (("pull_request", "draft"), True, "ignored"),
            (("pull_request", "state"), "closed", "ignored"),
            (("action",), "edited", "ignored"),
            (("pull_request", "head", "sha"), "main", "commit SHA"),
            (("pull_request", "base", "sha"), "0" * 40, "commit SHA"),
            (("pull_request", "number"), 8, "numbers disagree"),
            (("number",), True, "positive GitHub identifier"),
        )
        for path, value, expected in cases:
            with self.subTest(field=path):
                event = pull_event()
                node = event
                for key in path[:-1]:
                    node = node[key]
                node[path[-1]] = value
                result = self.ingest(event)
                if expected == "ignored":
                    self.assert_status(result, "ignored")
                else:
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(expected, result.stderr)
                self.assertEqual(list(self.state.iterdir()), [])
        result = self.invoke("list")
        self.assertEqual((result.returncode, result.stdout), (0, ""))
        self.assertEqual(list(self.state.iterdir()), [])

    def test_secret_and_state_must_be_private(self) -> None:
        self.key_file.chmod(0o644)
        refused = self.ingest(pull_event())
        self.assertEqual(refused.returncode, 1)
        self.assertIn("owner-only", refused.stderr)
        self.key_file.chmod(0o600)
        self.state.chmod(0o755)
        refused = self.ingest(pull_event())
        self.assertEqual(refused.returncode, 1)
        self.assertIn("private state directory", refused.stderr)
        self.assertEqual(list(self.state.iterdir()), [])

    def test_queue_file_must_be_owner_only(self) -> None:
        self.assert_status(self.ingest(pull_event()), "queued")
        queue = self.state / "queue.sqlite3"
        self.assertEqual(queue.stat().st_mode & 0o077, 0)
        queue.chmod(0o640)
        refused = self.ingest(pull_event("synchronize", head="c" * 40))
        self.assertEqual(refused.returncode, 1)
        self.assertIn("owner-only regular file", refused.stderr)
        queue.chmod(0o600)
        self.assertEqual(len(self.invoke("list").stdout.splitlines()), 1)

    def test_queue_cannot_follow_a_symlink(self) -> None:
        other = self.state.parent / "other-file"
        other.write_bytes(b"not a database")
        (self.state / "queue.sqlite3").symlink_to(other)
        self.assertEqual(self.ingest(pull_event()).returncode, 1)
        result = self.invoke("list")
        self.assertEqual((result.returncode, result.stdout), (1, ""))
        self.assertEqual(other.read_bytes(), b"not a database")


if __name__ == "__main__":
    unittest.main()
