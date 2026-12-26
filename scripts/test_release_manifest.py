from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any, ClassVar

SCRIPT = Path(__file__).with_name("release_manifest.py").resolve()
SSH = "/usr/bin/ssh-keygen"
PRINCIPAL = "revkit-release@mathews-tom"
NAMESPACE = "revkit-release-manifest-v1"
COMMIT = "1234567890abcdef" * 2 + "12345678"
VERSION = "0.3.0"
WORKER_VERSION = "0.8.0"


class ReleaseManifestTests(unittest.TestCase):
    key: ClassVar[Path]
    other_key: ClassVar[Path]

    @classmethod
    def setUpClass(cls) -> None:
        keys = tempfile.TemporaryDirectory(prefix="revkit-manifest-test-keys-")
        cls.addClassCleanup(keys.cleanup)
        cls.key = Path(keys.name) / "fixture"
        cls.other_key = Path(keys.name) / "other-fixture"
        for key in (cls.key, cls.other_key):
            subprocess.run(
                [
                    SSH,
                    "-q",
                    "-t",
                    "ed25519",
                    "-N",
                    "",
                    "-C",
                    "test-only",
                    "-f",
                    str(key),
                ],
                check=True,
                capture_output=True,
                timeout=10,
            )

    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory(prefix="revkit-manifest-test-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.linux = self.root / f"revkit-{VERSION}-x86_64-unknown-linux-gnu.tar.gz"
        self.crate = self.root / f"revkit-{VERSION}.crate"
        self.linux.write_bytes(b"linux fixture")
        self.crate.write_bytes(b"registry fixture")
        self.manifest = self.root / "RELEASE-MANIFEST.json"
        self.signature = self.manifest.with_suffix(".json.sig")
        self.policy = self.root / "allowed_signers"
        self.policy.write_text(self.policy_line(self.key), encoding="utf-8")
        self.assert_ok(self.generate())

    @staticmethod
    def policy_line(key: Path) -> str:
        public = key.with_suffix(".pub").read_text(encoding="utf-8").strip()
        return f'{PRINCIPAL} namespaces="git,{NAMESPACE}" {public}\n'

    def cli(
        self,
        command: str,
        *extra: str,
        version: str = VERSION,
        commit: str = COMMIT,
        linux: Path | None = None,
        crate: Path | None = None,
    ) -> subprocess.CompletedProcess[str]:
        artifacts = (
            (
                "--linux-archive",
                str(linux or self.linux),
                "--crate",
                str(crate or self.crate),
            )
            if command != "verify-worker"
            else ()
        )
        return subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                command,
                "--version",
                version,
                "--commit",
                commit,
                *artifacts,
                *extra,
            ],
            text=True,
            capture_output=True,
            timeout=20,
            check=False,
        )

    def generate(self) -> subprocess.CompletedProcess[str]:
        return self.cli("generate", "--output", str(self.manifest))

    def verify(
        self,
        *extra: str,
        version: str = VERSION,
        commit: str = COMMIT,
        linux: Path | None = None,
        crate: Path | None = None,
        command: str = "verify",
    ) -> subprocess.CompletedProcess[str]:
        return self.cli(
            command,
            "--manifest",
            str(self.manifest),
            "--signature",
            str(self.signature),
            "--allowed-signers",
            str(self.policy),
            *extra,
            version=version,
            commit=commit,
            linux=linux,
            crate=crate,
        )

    def sign(self, key: Path | None = None, namespace: str = NAMESPACE) -> None:
        self.signature.unlink(missing_ok=True)
        subprocess.run(
            [
                SSH,
                "-Y",
                "sign",
                "-f",
                str(key or self.key),
                "-n",
                namespace,
                str(self.manifest),
            ],
            check=True,
            capture_output=True,
            timeout=10,
        )

    def assert_ok(self, result: subprocess.CompletedProcess[str]) -> None:
        self.assertEqual(result.returncode, 0, result.stderr)

    def assert_rejected(
        self, result: subprocess.CompletedProcess[str], diagnostic: str
    ) -> None:
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(diagnostic, result.stderr)
        self.assertEqual(result.stdout, "")

    def test_deterministic_manifest_and_real_detached_signature(self) -> None:
        data = self.manifest.read_bytes()
        parsed = json.loads(data)
        self.assertEqual(parsed["schema_version"], 1)
        self.assertEqual(parsed["version"], VERSION)
        self.assertEqual(parsed["commit"], COMMIT)
        self.assertEqual(parsed["tag"], f"v{VERSION}")
        self.assertEqual(
            parsed["artifacts"],
            [
                {
                    "name": path.name,
                    "kind": kind,
                    "target": target,
                    "size": len(path.read_bytes()),
                    "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
                }
                for path, kind, target in (
                    (self.linux, "github-release-archive", "x86_64-unknown-linux-gnu"),
                    (self.crate, "crates-io-source-package", None),
                )
            ],
        )
        self.assert_rejected(self.generate(), "Release manifest rejected")
        self.assertEqual(self.manifest.read_bytes(), data)
        another = self.root / "regenerated.json"
        self.assert_ok(self.cli("generate", "--output", str(another)))
        self.assertEqual(data, another.read_bytes())
        self.sign()
        self.assert_ok(self.verify())

    def worker_release_inputs(self, version: str) -> tuple[Path, Path, Path]:
        linux = self.root / f"revkit-{version}-x86_64-unknown-linux-gnu.tar.gz"
        crate = self.root / f"revkit-{version}.crate"
        worker = self.root / f"revkit-worker-{version}.tar.gz"
        for path, content in (
            (linux, b"Linux fixture"),
            (crate, b"source fixture"),
            (worker, b"worker fixture"),
        ):
            path.write_bytes(content)
        return linux, crate, worker

    def test_worker_requirement_follows_numeric_release_core(self) -> None:
        for version in (WORKER_VERSION, "0.8.0-rc.1+candidate", "0.10.0", "1.0.0"):
            with self.subTest(version=version):
                linux, crate, worker = self.worker_release_inputs(version)
                output = self.root / f"{version}.json"
                generation = ("generate", "--output", str(output))
                self.assert_rejected(
                    self.cli(*generation, version=version, linux=linux, crate=crate),
                    "Expected --worker-bundle",
                )
                self.assert_ok(
                    self.cli(
                        *generation,
                        "--worker-bundle",
                        str(worker),
                        version=version,
                        linux=linux,
                        crate=crate,
                    )
                )
                data = json.loads(output.read_bytes())
                self.assertEqual(data["schema_version"], 2)
                self.assertEqual(
                    data["artifacts"],
                    [
                        {
                            "name": path.name,
                            "kind": kind,
                            "target": target,
                            "size": len(content),
                            "sha256": hashlib.sha256(content).hexdigest(),
                        }
                        for path, kind, target in (
                            (
                                linux,
                                "github-release-archive",
                                "x86_64-unknown-linux-gnu",
                            ),
                            (crate, "crates-io-source-package", None),
                            (worker, "github-release-worker-bundle", None),
                        )
                        for content in (path.read_bytes(),)
                    ],
                )
        worker = self.root / f"revkit-worker-{VERSION}.tar.gz"
        worker.write_bytes(b"unexpected historical worker")
        self.assert_rejected(
            self.cli(
                "generate",
                "--output",
                str(self.root / "older.json"),
                "--worker-bundle",
                str(worker),
            ),
            "not allowed for historical",
        )
        self.sign()
        self.assert_rejected(
            self.verify("--worker-bundle", str(worker)), "not allowed for historical"
        )
        self.assert_rejected(
            self.verify("--worker-bundle", str(worker), command="verify-worker"),
            "Historical release versions do not include a worker bundle",
        )

    def test_full_and_worker_only_verification_bind_worker_bytes(self) -> None:
        version = WORKER_VERSION
        linux, crate, worker = self.worker_release_inputs(version)
        self.manifest.unlink()
        bundle = ("--worker-bundle", str(worker))
        self.assert_rejected(
            self.cli(
                "generate",
                "--output",
                str(self.manifest),
                "--worker-bundle",
                str(linux),
                version=version,
                linux=linux,
                crate=crate,
            ),
            "exact versioned worker bundle",
        )
        self.assert_ok(
            self.cli(
                "generate",
                "--output",
                str(self.manifest),
                *bundle,
                version=version,
                linux=linux,
                crate=crate,
            )
        )
        self.sign()
        self.assert_rejected(
            self.verify(version=version, linux=linux, crate=crate),
            "Expected --worker-bundle",
        )
        self.assert_ok(self.verify(*bundle, version=version, linux=linux, crate=crate))
        self.assert_rejected(
            self.verify(
                "--worker-bundle", str(linux), version=version, command="verify-worker"
            ),
            "exact versioned worker bundle",
        )
        worker.write_bytes(b"Worker fixture")
        self.assert_rejected(
            self.verify(*bundle, version=version, linux=linux, crate=crate),
            f"binding mismatch: {worker.name}",
        )
        self.assert_rejected(
            self.verify(*bundle, version=version, command="verify-worker"),
            f"binding mismatch: {worker.name}",
        )
        worker.unlink()
        self.assert_rejected(
            self.verify(*bundle, version=version, linux=linux, crate=crate), worker.name
        )
        self.assert_rejected(
            self.verify(*bundle, version=version, command="verify-worker"), worker.name
        )
        worker.write_bytes(b"worker fixture")
        linux.unlink()
        crate.unlink()
        result = self.verify(*bundle, version=version, command="verify-worker")
        self.assert_ok(result)
        self.assertIn("only worker bundle bytes verified", result.stdout)

    def test_worker_verification_requires_exact_signed_v2_metadata(self) -> None:
        version = WORKER_VERSION
        linux, crate, worker = self.worker_release_inputs(version)
        self.manifest.unlink()
        bundle = ("--worker-bundle", str(worker))
        self.assert_ok(
            self.cli(
                "generate",
                "--output",
                str(self.manifest),
                *bundle,
                version=version,
                linux=linux,
                crate=crate,
            )
        )
        original = self.manifest.read_bytes()
        self.sign()
        self.assert_rejected(
            self.verify(
                *bundle, version=version, commit="f" * 40, command="verify-worker"
            ),
            "commit does not match",
        )
        revoked = self.root / "revoked"
        revoked.write_bytes(self.key.with_suffix(".pub").read_bytes())
        self.assert_rejected(
            self.verify(
                *bundle,
                "--revocations",
                str(revoked),
                version=version,
                command="verify-worker",
            ),
            "signature rejected",
        )
        for change, diagnostic in (
            ("wrong_schema", "schema version"),
            ("missing", "Expected exactly"),
            ("extra", "Expected exactly"),
            ("duplicate_name", "Unexpected or duplicate"),
            ("wrong_worker_target", "binding mismatch"),
            ("invalid_unverified_digest", "binding mismatch"),
            ("invalid_unverified_size", "binding mismatch"),
            ("unknown_artifact_field", "binding mismatch"),
        ):
            with self.subTest(change=change):
                data: dict[str, Any] = json.loads(original)
                entries = data["artifacts"]
                if change == "wrong_schema":
                    data["schema_version"] = 1
                elif change == "missing":
                    del entries[0]
                elif change == "extra":
                    entries.append(entries[1])
                elif change == "duplicate_name":
                    entries[0] = entries[1]
                elif change == "wrong_worker_target":
                    entries[2]["target"] = entries[0]["target"]
                elif change == "invalid_unverified_digest":
                    entries[0]["sha256"] = "0" * 63
                elif change == "invalid_unverified_size":
                    entries[1]["size"] = 0
                elif change == "unknown_artifact_field":
                    entries[1]["extra"] = True
                self.manifest.write_text(json.dumps(data), encoding="utf-8")
                self.sign()
                self.assert_rejected(
                    self.verify(*bundle, version=version, command="verify-worker"),
                    diagnostic,
                )
                self.assert_rejected(
                    self.verify(*bundle, version=version, linux=linux, crate=crate),
                    diagnostic,
                )

    def test_release_archive_over_development_verifier_limit(self) -> None:
        with self.linux.open("wb") as stream:
            stream.truncate(17 * 1024 * 1024)
        self.manifest.unlink()
        self.assert_ok(self.generate())
        self.sign()
        self.assert_ok(self.verify())

    def test_modified_manifest_bytes_and_same_size_artifact_rejected(self) -> None:
        original = self.manifest.read_bytes()
        self.sign()
        self.manifest.write_bytes(original + b"\n")
        self.assert_rejected(self.verify(), "signature rejected")
        self.manifest.write_bytes(original)
        self.linux.write_bytes(b"Linux fixture")
        self.assert_rejected(self.verify(), "artifact binding mismatch")

    def test_wrong_key_namespace_and_revocation(self) -> None:
        self.sign(self.other_key)
        self.assert_rejected(self.verify(), "signature rejected")
        self.sign(namespace="git")
        self.assert_rejected(self.verify(), "signature rejected")
        self.sign()
        revoked = self.root / "revoked"
        revoked.write_bytes(self.key.with_suffix(".pub").read_bytes())
        self.assert_rejected(
            self.verify("--revocations", str(revoked)), "signature rejected"
        )
        self.policy.write_text(self.policy_line(self.other_key), encoding="utf-8")
        self.assert_rejected(self.verify(), "signature rejected")

    def test_rotation_overlap_and_restricted_signer_policy(self) -> None:
        self.policy.write_text(
            self.policy_line(self.key) + self.policy_line(self.other_key),
            encoding="utf-8",
        )
        self.sign(self.other_key)
        self.assert_ok(self.verify())
        self.policy.write_text(
            self.policy_line(self.other_key).replace(PRINCIPAL, "*"), encoding="utf-8"
        )
        self.assert_rejected(self.verify(), "dedicated release keys only")
        self.policy.write_text(
            self.policy_line(self.other_key).replace(f"git,{NAMESPACE}", "*"),
            encoding="utf-8",
        )
        self.assert_rejected(self.verify(), "dedicated release keys only")

    def test_independent_expected_commit_version_and_basenames(self) -> None:
        self.sign()
        self.assert_rejected(self.verify(commit="f" * 40), "commit does not match")
        another_crate = self.root / "revkit-0.3.1.crate"
        another_crate.write_bytes(self.crate.read_bytes())
        another_linux = self.root / "revkit-0.3.1-x86_64-unknown-linux-gnu.tar.gz"
        another_linux.write_bytes(self.linux.read_bytes())
        self.assert_rejected(
            self.verify(version="0.3.1", crate=another_crate, linux=another_linux),
            "version does not match",
        )
        renamed = self.root / "another-linux.tar.gz"
        renamed.write_bytes(self.linux.read_bytes())
        self.assert_rejected(self.verify(linux=renamed), "exact versioned Linux")

    def test_valid_signature_does_not_override_manifest_schema(self) -> None:
        original = self.manifest.read_bytes()
        for change, diagnostic in (
            ("duplicate_name", "Unexpected or duplicate"),
            ("duplicate_target", "artifact binding mismatch"),
            ("missing", "Expected exactly"),
            ("extra", "Expected exactly"),
            ("extra_macos", "Expected exactly"),
            ("wrong_target", "artifact binding mismatch"),
            ("wrong_tag", "tag does not match"),
            ("wrong_schema", "schema version"),
            ("wrong_size_type", "artifact binding mismatch"),
            ("unsafe_name", "Unexpected or duplicate"),
            ("unknown_field", "Invalid release manifest fields"),
        ):
            with self.subTest(change=change):
                value: dict[str, Any] = json.loads(original)
                entries = value["artifacts"]
                if change == "duplicate_name":
                    entries[1]["name"] = entries[0]["name"]
                elif change == "duplicate_target":
                    entries[1]["target"] = entries[0]["target"]
                elif change == "missing":
                    entries.pop()
                elif change == "extra":
                    entries.append(entries[0])
                elif change == "extra_macos":
                    entries.append(
                        {
                            **entries[0],
                            "name": f"revkit-{VERSION}-aarch64-apple-darwin.zip",
                            "target": "aarch64-apple-darwin",
                        }
                    )
                elif change == "wrong_target":
                    entries[0]["target"] = "aarch64-apple-darwin"
                elif change == "wrong_tag":
                    value["tag"] = "v9.9.9"
                elif change == "wrong_schema":
                    value["schema_version"] = True
                elif change == "wrong_size_type":
                    entries[0]["size"] = float(entries[0]["size"])
                elif change == "unsafe_name":
                    entries[0]["name"] = "../revkit-linux.tar.gz"
                elif change == "unknown_field":
                    value["command"] = "not an allowed field"
                self.manifest.write_text(json.dumps(value), encoding="utf-8")
                self.sign()
                self.assert_rejected(self.verify(), diagnostic)
        self.manifest.write_bytes(
            original.replace(
                b'"schema_version": 1', b'"schema_version": 1, "schema_version": 1'
            )
        )
        self.sign()
        self.assert_rejected(self.verify(), "Duplicate JSON field")

    def test_invalid_generation_inputs_leave_no_manifest(self) -> None:
        target = self.root / "invalid.json"
        for version, commit, linux in (
            ("0.03.0", COMMIT, self.linux),
            (VERSION, "abcd", self.linux),
            (VERSION, "0" * 40, self.linux),
            (VERSION, COMMIT, self.root / f"revkit-{VERSION}-aarch64-apple-darwin.zip"),
        ):
            with self.subTest(version=version, commit=commit, linux=linux):
                self.assertEqual(
                    self.cli(
                        "generate",
                        "--output",
                        str(target),
                        version=version,
                        commit=commit,
                        linux=linux,
                    ).returncode,
                    1,
                )
                self.assertFalse(target.exists())
        unsafe = self.root / "name with spaces.tar.gz"
        unsafe.write_bytes(b"fixture")
        self.assert_rejected(
            self.cli("generate", "--output", str(target), linux=unsafe),
            "exact versioned Linux",
        )
        linked = self.root / "linked"
        linked.mkdir()
        link = linked / self.linux.name
        link.symlink_to(self.linux)
        self.assertEqual(
            self.cli("generate", "--output", str(target), linux=link).returncode, 1
        )
        self.assertFalse(target.exists())


if __name__ == "__main__":
    unittest.main()
