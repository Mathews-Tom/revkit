from __future__ import annotations

import os
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/prepare_worker_bundle.py"
VERSION = "0.8.0"
ARCHIVE_ROOT = f"revkit-worker-{VERSION}"
ARCHIVE_NAME = f"{ARCHIVE_ROOT}.tar.gz"
SELF_HOSTED = Path("integrations/self-hosted")
CODEX_FIXTURE = Path("integrations/github-actions/fixture_codex.py")
EXPECTED_FILES = (
    Path("LICENSE"),
    CODEX_FIXTURE,
    *(
        SELF_HOSTED / name
        for name in (
            "README.md",
            "controller.py",
            "github_app.py",
            "handoff.py",
            "intake.py",
            "receiver.py",
            "review_helper.py",
            "reviewer.py",
            "setup_worker.py",
            "test_controller.py",
            "test_handoff.py",
            "test_intake.py",
            "test_receiver.py",
            "test_worker.py",
            "worker.py",
            "worker_service.py",
        )
    ),
)


class WorkerBundleTest(unittest.TestCase):
    def setUp(self) -> None:
        temporary = self.enterContext(tempfile.TemporaryDirectory())
        self.root = Path(temporary).resolve()
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.output = self.root / ARCHIVE_NAME
        self.env = {
            "PATH": os.environ.get("PATH", os.defpath),
            "LC_ALL": "C",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
        }
        self.git("init", "-q", "--template=")
        self.contents = {path: (ROOT / path).read_bytes() for path in EXPECTED_FILES}
        for path, data in self.contents.items():
            target = self.repo / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
        (self.repo / CODEX_FIXTURE).chmod(0o755)
        (self.repo / "Cargo.toml").write_text(
            f'[package]\nname = "revkit"\nversion = "{VERSION}"\n', encoding="utf-8"
        )
        (self.repo / SELF_HOSTED / "test_github_app.py").write_text(
            "# A committed test that the wizard does not import.\n", encoding="utf-8"
        )
        self.commit = self.commit_changes()

    def git(self, *args: str) -> str:
        return subprocess.run(
            [
                "git",
                "-c",
                "user.name=Worker bundle fixture",
                "-c",
                "user.email=worker@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.filemode=true",
                *args,
            ],
            cwd=self.repo,
            env=self.env,
            timeout=10,
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()

    def commit_changes(self) -> str:
        self.git("add", "-A")
        self.git("commit", "-qm", "Worker bundle fixture")
        return self.git("rev-parse", "HEAD")

    def build(
        self,
        *,
        output: Path | None = None,
        version: str = VERSION,
        commit: str | None = None,
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [
                sys.executable,
                "-B",
                str(SCRIPT),
                "--version",
                version,
                "--commit",
                commit if commit is not None else self.commit,
                "--output",
                str(output or self.output),
            ],
            cwd=self.repo,
            env=self.env,
            timeout=15,
            capture_output=True,
            text=True,
            check=False,
        )

    def test_exact_committed_files_and_deterministic_bytes(self) -> None:
        result = self.build()
        self.assertEqual(result.returncode, 0, result.stderr)

        worker = SELF_HOSTED / "worker.py"
        old_blob = self.git("rev-parse", f"HEAD:{worker}")
        (self.repo / worker).write_bytes(b"staged content not approved for release")
        self.git("add", str(worker))
        self.git("replace", old_blob, self.git("rev-parse", f":{worker}"))
        (self.repo / "Cargo.toml").write_text(
            '[package]\nversion = "9.9.9"\n', encoding="utf-8"
        )
        fixture = self.repo / CODEX_FIXTURE
        fixture.unlink()
        fixture.symlink_to(self.repo / "Cargo.toml")
        (self.repo / SELF_HOSTED / "controller-state.sqlite3").touch()
        elsewhere = self.root / "second"
        elsewhere.mkdir()
        second = elsewhere / ARCHIVE_NAME
        result = self.build(output=second)
        self.assertEqual(result.returncode, 0, result.stderr)
        compressed = self.output.read_bytes()
        self.assertEqual(compressed, second.read_bytes())
        self.assertEqual(compressed[4:8], b"\0\0\0\0")  # No gzip wall-clock timestamp.

        with tarfile.open(self.output, "r:gz") as archive:
            self.assertEqual(archive.pax_headers["comment"], self.commit)
            entries = archive.getmembers()
            self.assertCountEqual(
                [entry.name for entry in entries if entry.isdir()],
                [
                    ARCHIVE_ROOT,
                    f"{ARCHIVE_ROOT}/integrations",
                    f"{ARCHIVE_ROOT}/integrations/github-actions",
                    f"{ARCHIVE_ROOT}/integrations/self-hosted",
                ],
            )
            files = [entry for entry in entries if not entry.isdir()]
            self.assertCountEqual(
                [entry.name for entry in files],
                (f"{ARCHIVE_ROOT}/{path}" for path in EXPECTED_FILES),
            )
            for entry in files:
                path = Path(entry.name).relative_to(ARCHIVE_ROOT)
                self.assertTrue(entry.isfile(), entry.name)
                self.assertEqual(entry.mode, 0o755 if path == CODEX_FIXTURE else 0o644)
                data = archive.extractfile(entry)
                assert data is not None
                with data:
                    self.assertEqual(data.read(), self.contents[path], entry.name)

    def test_missing_or_linked_commit_member_is_refused(self) -> None:
        fixture = self.repo / CODEX_FIXTURE
        fixture.unlink()
        missing = self.commit_changes()
        fixture.write_bytes(self.contents[CODEX_FIXTURE])
        result = self.build(commit=missing)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"Missing committed input: {CODEX_FIXTURE}", result.stderr)
        self.assertFalse(self.output.exists())

        fixture.unlink()
        fixture.symlink_to("../../Cargo.toml")
        linked = self.commit_changes()
        result = self.build(commit=linked)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(
            f"Expected a committed regular file: {CODEX_FIXTURE}", result.stderr
        )
        self.assertFalse(self.output.exists())

    def test_invalid_release_inputs_cannot_create_an_archive(self) -> None:
        self.git("tag", "-a", "candidate", "-m", "candidate")
        for version, commit, name, message in (
            (VERSION, self.commit, "renamed.tar.gz", ARCHIVE_NAME),
            (
                "0.8.1",
                self.commit,
                "revkit-worker-0.8.1.tar.gz",
                "committed Cargo.toml",
            ),
            ("../0.8.0", self.commit, ARCHIVE_NAME, "SemVer"),
            (
                VERSION,
                self.commit[:12],
                ARCHIVE_NAME,
                "full nonzero lowercase Git commit ID",
            ),
            (VERSION, self.git("rev-parse", "candidate"), ARCHIVE_NAME, "not a tag"),
        ):
            with self.subTest(version=version, commit=commit, name=name):
                output = self.root / name
                result = self.build(output=output, version=version, commit=commit)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
                self.assertFalse(output.exists())

    def test_output_is_not_replaced(self) -> None:
        self.output.write_bytes(b"earlier output")
        result = self.build()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Refusing to overwrite", result.stderr)
        self.assertEqual(self.output.read_bytes(), b"earlier output")

        self.output.unlink()
        target = self.root / "missing"
        self.output.symlink_to(target)
        result = self.build()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.output.readlink(), target)
        self.assertFalse(target.exists())

    def test_extracted_wizard_and_controller_rehearsal_run_without_checkout(
        self,
    ) -> None:
        result = self.build()
        self.assertEqual(result.returncode, 0, result.stderr)
        with tarfile.open(self.output, "r:gz") as archive:
            archive.extractall(self.root, filter="data")
        extracted = self.root / ARCHIVE_ROOT / SELF_HOSTED
        for args in (
            ("setup_worker.py", "--help"),
            (
                "-m",
                "unittest",
                "-v",
                "test_controller.ControllerTest.test_signed_delivery_reaches_advisory_check_via_controller",
            ),
        ):
            with self.subTest(args=args):
                result = subprocess.run(
                    (sys.executable, "-EsB", *args),
                    cwd=extracted,
                    env=self.env,
                    timeout=15,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
