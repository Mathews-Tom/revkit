from __future__ import annotations

import io
import pwd
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

from handoff import _trusted_helper
from intake import Refused
from setup_worker import guide


def account(name: str, uid: int) -> pwd.struct_passwd:
    return pwd.struct_passwd(
        (name, "*", uid, 20, "", f"/home/{name}", "/usr/bin/false")
    )


class SetupWorkerTest(unittest.TestCase):
    def test_policy_uses_only_exact_uids_for_special_account_names(self) -> None:
        output = io.StringIO()
        with redirect_stdout(output):
            guide(
                Path("/opt/revkit-worker"),
                account("ALL", 29000),
                account("REVIEWERS", 29001),
                python=Path("/usr/bin/python3"),
                git=Path("/usr/bin/git"),
                revkit=Path("/opt/revkit-worker/revkit"),
                profile="fixture",
                timeout=10,
            )
        policy = [
            line
            for line in output.getvalue().splitlines()
            if line.startswith("Defaults:") or "NOPASSWD:" in line
        ]
        self.assertEqual(
            policy,
            [
                "Defaults:#29000 env_reset,!setenv",
                '#29000 ALL=(#29001) NOPASSWD: /opt/revkit-worker/review ""',
            ],
        )

    def test_helper_path_symlink_loop_is_refused(self) -> None:
        root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        loop = root / "loop"
        loop.symlink_to(loop.name)
        with self.assertRaisesRegex(Refused, "absolute, non-symlink path"):
            _trusted_helper(loop / "review")


if __name__ == "__main__":
    unittest.main()
