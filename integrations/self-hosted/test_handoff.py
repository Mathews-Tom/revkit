from __future__ import annotations

import io
import json
import os
import pwd
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import handoff
import review_helper
from handoff import (
    launch_review,
    probe_reviewer,
    read_reply,
    receive_header,
    receive_pack,
    write_request,
)
from intake import Comparison, Refused
from worker import Advisory, Outcome

NATIVE_BIN = os.environ.get("REVKIT_SELF_HOSTED_E2E_BIN")


class _IO:
    def __init__(self, data: bytes = b"") -> None:
        self.buffer = io.BytesIO(data)


class HandoffTest(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.home = self.root / "reviewer"
        self.home.mkdir(mode=0o700)
        self.repository = self.root / "controller checkout"
        self.repository.mkdir()
        git = os.environ.get("REVKIT_SELF_HOSTED_E2E_GIT") or shutil.which("git")
        assert git is not None
        self.git = Path(git).resolve()
        self.git_run("init", "--quiet", "--template=")
        path = self.repository / "example.py"
        path.write_text("def trial_days():\n    return 1\n", encoding="utf-8")
        self.git_run("add", "example.py")
        self.git_run("commit", "--quiet", "-m", "base")
        base = self.git_run("rev-parse", "HEAD")
        path.write_text("def trial_days():\n    return -1\n", encoding="utf-8")
        self.git_run("commit", "--quiet", "-am", "head")
        head = self.git_run("rev-parse", "HEAD")
        self.comparison = Comparison(1, 2, 3, "main", base, head)

    def git_run(self, *args: str) -> str:
        return (
            subprocess.run(
                [str(self.git), *args],
                cwd=self.repository,
                env=handoff.git_environment()
                | {
                    "GIT_AUTHOR_NAME": "Fixture",
                    "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
                    "GIT_COMMITTER_NAME": "Fixture",
                    "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
                },
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                check=True,
                timeout=5,
            )
            .stdout.decode("ascii")
            .strip()
        )

    def request(self) -> bytes:
        request = io.BytesIO()
        write_request(request, self.comparison, self.repository, git=self.git)
        return request.getvalue()

    def test_refuses_invalid_or_oversized_requests(self) -> None:
        header, _, pack = self.request().partition(b"\n")
        for request in (
            b"x" * handoff.MAX_HEADER_BYTES + b"\n" + pack,
            header,
            header + b"\n",
            header.replace(b'"schema": 1', b'"schema": true') + b"\n" + pack,
            header + b"\n" + pack + b"x",
        ):
            with self.subTest(length=len(request)):
                sink = io.BytesIO()
                with patch.object(handoff, "MAX_PACK_BYTES", len(pack)):
                    with self.assertRaises(Refused):
                        stream = io.BytesIO(request)
                        if receive_header(stream) is not None:
                            receive_pack(stream, sink)
                self.assertLessEqual(sink.tell(), len(pack))
        with patch.object(handoff, "MAX_PACK_BYTES", len(pack) - 1):
            with self.assertRaises(Refused):
                self.request()

    def test_controller_refuses_same_root_or_user_controlled_helper(self) -> None:
        helper = self.root / "helper"
        helper.touch(mode=0o700)
        uid = os.geteuid()
        for reviewer_uid in (uid, 0, uid + 1):
            with (
                self.subTest(reviewer_uid=reviewer_uid),
                patch.object(pwd, "getpwuid"),
            ):
                self.assertEqual(
                    launch_review(
                        self.comparison,
                        self.repository,
                        git=self.git,
                        helper=helper,
                        reviewer_uid=reviewer_uid,
                    ),
                    Advisory(Outcome.REFUSED, {}),
                )

    @unittest.skipIf(os.geteuid() == 0, "requires a non-root test runner")
    def test_launcher_only_passes_the_pinned_request_and_bounds_reply(self) -> None:
        uid = os.geteuid() + 1
        launcher = self.root / "sudo-fixture"
        helper = Path("/var/revkit-test/reviewer")
        script = f"""
import os
import json
import sys
assert sys.argv[1:] == {["-n", "-k", "-H", "-u", f"#{uid}", "--", str(helper)]!r}
assert os.getcwd() == "/"
assert "APP_PRIVATE_KEY" not in os.environ and "REVKIT_GIT_HEADER" not in os.environ
request = json.loads(sys.stdin.buffer.readline())
if request == {handoff.PROBE!r}:
    assert not sys.stdin.buffer.read()
    print(json.dumps({{"schema": 1, "reviewer_uid": {uid}}}))
    sys.exit(0)
assert sys.stdin.buffer.read(4) == b"PACK"
assert "fixture-secret" not in request and request["comparison"] == {self.comparison._asdict()!r}
print(json.dumps({{"schema": 1, "reviewer_uid": {uid}, "comparison": request["comparison"], "outcome": "clean", "report": {{}}}}))
"""
        launcher.write_text(f"#!{sys.executable}\n" + script, encoding="utf-8")
        launcher.chmod(0o700)
        with (
            patch.object(handoff, "SUDO", launcher),
            patch.object(handoff, "_trusted_helper", return_value=helper),
            patch.object(pwd, "getpwuid"),
            patch.dict(
                os.environ,
                {
                    "APP_PRIVATE_KEY": "fixture-secret",
                    "REVKIT_GIT_HEADER": "fixture-secret",
                },
            ),
        ):

            def invoke() -> Advisory:
                return launch_review(
                    self.comparison,
                    self.repository,
                    git=self.git,
                    helper=helper,
                    reviewer_uid=uid,
                )

            self.assertEqual(invoke(), Advisory(Outcome.CLEAN, {}))
            probe_reviewer(helper, uid)
            with patch.object(handoff, "MAX_REPLY_BYTES", 12):
                self.assertEqual(invoke(), Advisory(Outcome.REFUSED, {}))

    def test_reply_must_confirm_the_expected_uid_and_comparison(self) -> None:
        valid = {
            "schema": 1,
            "reviewer_uid": 2,
            "comparison": self.comparison._asdict(),
            "outcome": "clean",
            "report": {},
        }
        for changes in (
            {"reviewer_uid": 3},
            {"schema": True},
            {"outcome": "unknown"},
            {"comparison": self.comparison._replace(head_sha="a" * 40)._asdict()},
        ):
            with self.subTest(changes=changes), self.assertRaises(Refused):
                read_reply(json.dumps(valid | changes).encode(), self.comparison, 2)

    def helper(self, request: bytes, uid: int, revkit: Path) -> tuple[int, bytes]:
        stdout = _IO()
        argv = [
            "review_helper.py",
            "--reviewer-uid",
            str(uid),
            "--git",
            str(self.git),
            "--revkit",
            str(revkit),
            "--profile",
            "fixture-pin",
            "--timeout",
            "5",
        ]
        with (
            patch.object(sys, "argv", argv),
            patch.object(sys, "stdin", _IO(request)),
            patch.object(sys, "stdout", stdout),
            patch.object(
                pwd,
                "getpwuid",
                return_value=SimpleNamespace(pw_dir=str(self.home)),
            ),
            patch.dict(os.environ),
        ):
            status = review_helper.main()
        self.assertEqual(list(self.home.glob(".revkit-handoff-*")), [])
        return status, stdout.buffer.getvalue()

    @unittest.skipIf(os.geteuid() == 0, "requires a non-root test runner")
    def test_probe_confirms_uid_without_importing_git_or_starting_revkit(self) -> None:
        uid = os.geteuid()
        request = json.dumps(handoff.PROBE).encode() + b"\n"
        status, output = self.helper(request, uid, Path("/not-installed"))
        self.assertEqual(status, 0)
        self.assertEqual(json.loads(output), {"schema": 1, "reviewer_uid": uid})
        self.assertEqual(
            self.helper(request + b"PACK", uid, Path("/not-installed")), (1, b"")
        )
        self.home.chmod(0o755)
        self.assertEqual(self.helper(request, uid, Path("/not-installed")), (1, b""))

    def test_helper_refuses_the_wrong_operating_system_identity(self) -> None:
        self.assertEqual(
            self.helper(self.request(), os.geteuid() + 1, Path("/not-used")), (1, b"")
        )

    @unittest.skipIf(os.geteuid() == 0, "requires a non-root test runner")
    def test_invalid_pack_is_refused_without_running_revkit(self) -> None:
        header, _, _ = self.request().partition(b"\n")
        uid = os.geteuid()
        status, output = self.helper(header + b"\nPACKinvalid", uid, Path("/not-used"))
        self.assertEqual(status, 0)
        self.assertEqual(
            read_reply(output, self.comparison, uid), Advisory(Outcome.REFUSED, {})
        )

    @unittest.skipIf(os.geteuid() == 0, "requires a non-root test runner")
    def test_sigterm_stops_review_subprocess_and_removes_imported_source(self) -> None:
        with socket.socket() as ready:
            ready.bind(("127.0.0.1", 0))
            ready.listen(1)
            ready.settimeout(5)
            revkit = self.home / "wait-for-service-stop"
            revkit.write_text(
                f"#!{sys.executable}\n"
                "import socket\n"
                f"with socket.create_connection({ready.getsockname()!r}) as conn:\n"
                "    conn.sendall(b'1')\n"
                "    conn.recv(1)\n",
                encoding="utf-8",
            )
            revkit.chmod(0o700)
            wrapper = (
                "import pwd, runpy, sys; from types import SimpleNamespace; "
                "home = sys.argv.pop(1); pwd.getpwuid = lambda _: SimpleNamespace(pw_dir=home); "
                "sys.argv.pop(0); runpy.run_path(sys.argv[0], run_name='__main__')"
            )
            argv = [
                sys.executable,
                "-EsB",
                "-c",
                wrapper,
                str(self.home),
                str(Path(review_helper.__file__).resolve()),
                "--reviewer-uid",
                str(os.geteuid()),
                "--git",
                str(self.git),
                "--revkit",
                str(revkit),
                "--profile",
                "fixture-pin",
                "--timeout",
                "20",
            ]
            request = self.request()
            with subprocess.Popen(
                argv,
                cwd=Path(__file__).resolve().parent,
                env={"PATH": os.defpath, "LC_ALL": "C"},
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
            ) as helper:
                try:
                    assert helper.stdin is not None
                    helper.stdin.write(request)
                    helper.stdin.close()
                    connection, _ = ready.accept()
                    with connection:
                        connection.settimeout(3)
                        self.assertEqual(connection.recv(1), b"1")
                        helper.send_signal(signal.SIGTERM)
                        self.assertEqual(connection.recv(1), b"")
                    self.assertEqual(helper.wait(timeout=5), 130)
                finally:
                    if helper.poll() is None:
                        helper.kill()
            self.assertEqual(list(self.home.glob(".revkit-handoff-*")), [])

    def test_sigterm_during_helper_cleanup_reaps_the_child(self) -> None:
        with socket.socket() as ready:
            ready.bind(("127.0.0.1", 0))
            ready.listen(1)
            ready.settimeout(5)
            launcher = self.root / "sudo-fixture"
            launcher.write_text(
                f"#!{sys.executable}\n"
                "import signal, socket, sys\n"
                f"with socket.create_connection({ready.getsockname()!r}) as conn:\n"
                "    signal.signal(signal.SIGTERM, lambda *_: conn.sendall(b'T'))\n"
                "    sys.stdout.buffer.write(b'xx')\n"
                "    sys.stdout.buffer.flush()\n"
                "    conn.recv(1)\n",
                encoding="utf-8",
            )
            launcher.chmod(0o700)
            caller = (
                "import handoff, sys; from pathlib import Path\n"
                "handoff.SUDO = Path(sys.argv[1])\n"
                "handoff.stop_on_sigterm()\n"
                "try:\n"
                "    handoff._run_helper(b'', Path('/unused'), 123, seconds=10, limit=1)\n"
                "except KeyboardInterrupt:\n"
                "    sys.exit(130)\n"
            )
            with subprocess.Popen(
                [sys.executable, "-EsB", "-c", caller, str(launcher)],
                cwd=Path(__file__).resolve().parent,
                env={"PATH": os.defpath, "LC_ALL": "C"},
            ) as process:
                try:
                    connection, _ = ready.accept()
                    with connection:
                        connection.settimeout(3)
                        # The child ignores the cleanup TERM and retains its socket.
                        self.assertEqual(connection.recv(1), b"T")
                        process.send_signal(signal.SIGTERM)
                        self.assertEqual(connection.recv(1), b"")
                    self.assertEqual(process.wait(timeout=5), 130)
                finally:
                    if process.poll() is None:
                        process.kill()

    @unittest.skipUnless(
        NATIVE_BIN and os.geteuid() != 0,
        "requires the native RevKit binary and non-root test runner",
    )
    def test_pinned_pack_reaches_real_revkit_without_the_sender_workspace(self) -> None:
        assert NATIVE_BIN is not None
        request = self.request()
        self.repository.rename(self.root / "no longer at source path")
        harness = self.home / "offline-codex"
        fixture = (
            Path(__file__).resolve().parents[1] / "github-actions" / "fixture_codex.py"
        )
        harness.write_bytes(f"#!{sys.executable}\n".encode() + fixture.read_bytes())
        harness.chmod(0o700)
        settings = self.home / ".revkit"
        settings.mkdir(mode=0o700)
        (settings / "settings.toml").write_text(
            '[profiles.fixture-pin]\nadapter = "codex"\n'
            f'executable = {json.dumps(str(harness))}\nmodel = "gpt-fixture"\n',
            encoding="utf-8",
        )
        uid = os.geteuid()
        status, output = self.helper(request, uid, Path(NATIVE_BIN))
        self.assertEqual(status, 0)
        advisory = read_reply(output, self.comparison, uid)
        self.assertEqual(advisory.outcome, Outcome.FINDINGS)
        self.assertEqual(advisory.report["settled"], 1)
        self.assertEqual(advisory.report["selected"], 1)


if __name__ == "__main__":
    unittest.main()
