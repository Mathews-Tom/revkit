from __future__ import annotations

import hashlib
import io
import json
import os
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest.mock import patch

from prepare_distribution import (
    LINKED_FILE,
    NOTICE_FILE,
    assemble_archive,
    notice_header,
    package_ids,
    render_notices,
    verify_archive,
)
from publish_distribution import (
    crate_request,
    download_packet,
    match_remote_assets,
    names,
    release_details,
    unpack_crate,
)
from release_manifest import (
    LINUX,
    MACOS,
    ManifestError,
    archive_name,
    expected_manifest,
)

VERSION = "0.3.0"
WORKER_VERSION = "0.8.0"
SCRIPT = Path(__file__).with_name("publish_distribution.py").resolve()
SSH = "/usr/bin/ssh-keygen"


def fixture_binary(target: str) -> bytes:
    if target == MACOS:
        return bytes.fromhex("cffaedfe0c000001") + bytes(12) + b"fixture"
    return b"\x7fELF\x02\x01" + bytes(12) + b"\x3e\x00fixture"


class DistributionTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory(prefix="revkit-distribution-test-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def command(self, *args: str, cwd: Path | None = None) -> str:
        env = dict(os.environ, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="/dev/null")
        return subprocess.check_output(
            args,
            cwd=cwd or self.root,
            env=env,
            stderr=subprocess.PIPE,
            timeout=30,
            text=True,
        ).strip()

    def fixture_repository(self) -> tuple[Path, str]:
        repo = self.root / "repo"
        repo.mkdir()
        self.command("git", "init", "-q", cwd=repo)
        self.command("git", "config", "user.name", "Release fixture", cwd=repo)
        self.command("git", "config", "user.email", "fixture@example.invalid", cwd=repo)
        (repo / "Cargo.toml").write_text(
            '[package]\nname = "revkit"\nversion = "0.3.0"\nedition = "2021"\nlicense = "MIT"\ndescription = "release fixture"\nrepository = "https://example.invalid/revkit"\nreadme = "README.md"\n[dependencies]\nserde = { version = "1", features = ["derive"] }\n',
            encoding="utf-8",
        )
        (repo / "README.md").write_text("Release fixture\n", encoding="utf-8")
        (repo / ".gitignore").write_text("/target/\n", encoding="utf-8")
        (repo / "src").mkdir()
        (repo / "src/main.rs").write_text("fn main() {}\n", encoding="utf-8")
        self.command("cargo", "generate-lockfile", "--offline", cwd=repo)
        self.command("git", "add", ".", cwd=repo)
        self.command("git", "commit", "-qm", "fixture", cwd=repo)
        commit = self.command("git", "rev-parse", "HEAD", cwd=repo)
        self.command("git", "update-ref", "refs/remotes/origin/main", commit, cwd=repo)
        return repo, commit

    def test_notice_graph_and_original_copyright_texts(self) -> None:
        dependency = self.root / "unicode-ident"
        dependency.mkdir()
        (dependency / "LICENSE-MIT").write_text(
            "Original MIT copyright\n", encoding="utf-8"
        )
        (dependency / "LICENSE-UNICODE").write_text(
            "Original Unicode terms\n", encoding="utf-8"
        )
        (dependency / "COPYRIGHT").write_text(
            "Additional attribution\n", encoding="utf-8"
        )
        pkg = {
            "name": "unicode-ident",
            "version": "1.2.3",
            "source": "registry+https://github.com/rust-lang/crates.io-index",
            "manifest_path": str(dependency / "Cargo.toml"),
        }
        report = {
            "crates": [{"package": pkg}],
            "licenses": [
                {
                    "id": license,
                    "source_path": str(dependency / file),
                    "used_by": [{"crate": pkg}],
                }
                for license, file in (
                    ("MIT", "LICENSE-MIT"),
                    ("Unicode-3.0", "LICENSE-UNICODE"),
                )
            ],
        }
        graph = package_ids("unicode-ident v1.2.3\nunicode-ident v1.2.3 (*)\n")
        text = render_notices(MACOS, VERSION, graph, report)
        for expected in (
            "MIT AND Unicode-3.0",
            "Original MIT copyright",
            "Original Unicode terms",
            "Additional attribution",
        ):
            self.assertIn(expected, text)
        self.assertNotIn(str(dependency), text)
        with self.assertRaises(ManifestError):
            render_notices(MACOS, VERSION, graph | {("missing", "1.0.0")}, report)
        for path in dependency.iterdir():
            path.unlink()
        with self.assertRaises(ManifestError):
            render_notices(MACOS, VERSION, graph, report)

    def test_linux_archive_includes_exact_notices_and_executable(self) -> None:
        binary = self.root / "binary"
        binary.write_bytes(fixture_binary(LINUX))
        notices = self.root / NOTICE_FILE
        notices.write_bytes(notice_header(LINUX, VERSION) + b"Fixture notices\n")
        linked = self.root / LINKED_FILE
        linked.write_text("Fixture linked-component attribution\n", encoding="utf-8")
        assemble_archive(VERSION, binary, notices, linked, self.root)
        path = self.root / archive_name(VERSION)
        verify_archive(path, VERSION)
        with tarfile.open(path) as tar:
            self.assertEqual(
                set(tar.getnames()), {"revkit", "LICENSE", NOTICE_FILE, LINKED_FILE}
            )
            for member, source in (
                ("revkit", binary),
                (NOTICE_FILE, notices),
                (LINKED_FILE, linked),
            ):
                stream = tar.extractfile(member)
                assert stream is not None
                with stream:
                    self.assertEqual(stream.read(), source.read_bytes())
            self.assertEqual(tar.getmember("revkit").mode, 0o755)
        before = path.read_bytes()
        with self.assertRaises(FileExistsError):
            assemble_archive(VERSION, binary, notices, linked, self.root)
        self.assertEqual(before, path.read_bytes())
        with self.assertRaises(ManifestError):
            verify_archive(path, "0.3.1")
        notices.write_bytes(notice_header(MACOS, "0.3.1") + b"Fixture notices\n")
        with self.assertRaisesRegex(ManifestError, "notice file"):
            assemble_archive("0.3.1", binary, notices, linked, self.root)
        notices.write_bytes(notice_header(LINUX, "0.3.1") + b"Fixture notices\n")
        binary.write_bytes(fixture_binary(MACOS))
        with self.assertRaisesRegex(ManifestError, "Linux x86_64"):
            assemble_archive("0.3.1", binary, notices, linked, self.root)
        binary.write_bytes(fixture_binary(LINUX))
        linked.write_bytes(b"")
        with self.assertRaises(ManifestError):
            assemble_archive("0.3.1", binary, notices, linked, self.root)
        self.assertFalse((self.root / archive_name("0.3.1")).exists())
        incomplete = self.root / "incomplete.tar.gz"
        with tarfile.open(incomplete, "w:gz") as archive:
            info = tarfile.TarInfo("revkit")
            info.size = 1
            archive.addfile(info, io.BytesIO(b"!"))
        with self.assertRaises(ManifestError):
            verify_archive(incomplete, VERSION)

    def test_registry_body_contains_exact_cargo_package_and_metadata(self) -> None:
        repo, commit = self.fixture_repository()
        self.command(
            "cargo", "package", "--locked", "--offline", "--no-verify", cwd=repo
        )
        data = (repo / f"target/package/revkit-{VERSION}.crate").read_bytes()
        body = crate_request(data, VERSION, commit)
        size = struct.unpack_from("<I", body)[0]
        metadata = json.loads(body[4 : 4 + size])
        crate_size = struct.unpack_from("<I", body, 4 + size)[0]
        self.assertEqual(body[8 + size :], data)
        self.assertEqual(crate_size, len(data))
        self.assertEqual(metadata["name"], "revkit")
        self.assertEqual(metadata["vers"], VERSION)
        self.assertEqual(metadata["license"], "MIT")
        self.assertEqual(metadata["readme"], "Release fixture\n")
        self.assertEqual(
            metadata["deps"],
            [
                {
                    "name": "serde",
                    "version_req": "^1",
                    "features": ["derive"],
                    "optional": False,
                    "default_features": True,
                    "target": None,
                    "kind": "normal",
                    "registry": None,
                    "explicit_name_in_toml": None,
                }
            ],
        )
        with self.assertRaises(ManifestError):
            crate_request(data, VERSION, "f" * 40)

    def test_unsafe_source_archive_member_is_rejected(self) -> None:
        output = io.BytesIO()
        with tarfile.open(fileobj=output, mode="w:gz") as archive:
            member = tarfile.TarInfo(f"revkit-{VERSION}/../../outside")
            member.size = 1
            archive.addfile(member, io.BytesIO(b"!"))
        with self.assertRaises(ManifestError):
            unpack_crate(output.getvalue(), VERSION, self.root)
        self.assertFalse((self.root.parent / "outside").exists())

    def test_remote_asset_digest_and_size_must_match_verified_bytes(self) -> None:
        asset = self.root / "file"
        asset.write_bytes(b"original")
        details: dict[str, Any] = {
            "assets": [
                {
                    "name": asset.name,
                    "size": len(asset.read_bytes()),
                    "digest": "sha256:"
                    + hashlib.sha256(asset.read_bytes()).hexdigest(),
                    "state": "uploaded",
                }
            ]
        }
        identities = {
            asset.name: (len(b"original"), hashlib.sha256(b"original").hexdigest())
        }
        match_remote_assets(details, identities)
        details["assets"][0]["digest"] = (
            "sha256:" + hashlib.sha256(b"modified").hexdigest()
        )
        with self.assertRaises(ManifestError):
            match_remote_assets(details, identities)

    def test_remote_release_requires_exact_versioned_packet(self) -> None:
        for version in (VERSION, WORKER_VERSION):
            base = [
                {"id": index, "name": name}
                for index, name in enumerate(
                    (
                        f"revkit-{version}-x86_64-unknown-linux-gnu.tar.gz",
                        f"revkit-{version}.crate",
                        "RELEASE-MANIFEST.json",
                        "RELEASE-MANIFEST.json.sig",
                    ),
                    start=1,
                )
            ]
            worker = {"id": 5, "name": f"revkit-worker-{version}.tar.gz"}
            macos = {"id": 6, "name": f"revkit-{version}-aarch64-apple-darwin.zip"}
            assets = [*base, worker] if version == WORKER_VERSION else base
            for draft in (True, False):
                for selected, allowed in (
                    (base, version == VERSION),
                    ([*base, worker], version == WORKER_VERSION),
                    (assets[:-1], False),
                    ([*assets, macos], False),
                    ([macos, *assets[1:]], False),
                ):
                    with self.subTest(version=version, draft=draft, assets=selected):
                        data = {
                            "id": 1,
                            "draft": draft,
                            "tag_name": f"v{version}",
                            "assets": selected,
                        }
                        with patch(
                            "publish_distribution.subprocess.check_output",
                            return_value=json.dumps(data).encode(),
                        ):
                            if allowed:
                                self.assertEqual(
                                    release_details(1, version, draft=draft), data
                                )
                            else:
                                with self.assertRaisesRegex(
                                    ManifestError, "approved packet filenames"
                                ):
                                    release_details(1, version, draft=draft)

    def test_download_checks_worker_bytes_against_remote_identity(self) -> None:
        version = WORKER_VERSION
        worker = f"revkit-worker-{version}.tar.gz"
        payloads = {
            f"revkit-{version}-x86_64-unknown-linux-gnu.tar.gz": b"linux",
            f"revkit-{version}.crate": b"registry",
            "RELEASE-MANIFEST.json": b"manifest",
            "RELEASE-MANIFEST.json.sig": b"signature",
            worker: b"approved bundle",
        }
        asset_names = tuple(payloads)
        assets = [
            {
                "id": index,
                "name": name,
                "state": "uploaded",
                "size": len(payloads[name]),
                "digest": "sha256:" + hashlib.sha256(payloads[name]).hexdigest(),
            }
            for index, name in enumerate(asset_names, start=1)
        ]
        for tampered in (False, True):
            with self.subTest(tampered=tampered):
                packet = self.root / f"packet-{tampered}"
                details = {
                    "id": 1,
                    "draft": False,
                    "tag_name": f"v{version}",
                    "assets": assets,
                }

                def get_asset(
                    argv: list[str], *, stdout: Any, tampered: bool = tampered, **_: Any
                ) -> None:
                    name = asset_names[int(argv[-1].split("/")[-1]) - 1]
                    stdout.write(
                        b"Approved bundle"
                        if name == worker and tampered
                        else payloads[name]
                    )

                with (
                    patch(
                        "publish_distribution.subprocess.check_output",
                        return_value=json.dumps(details).encode(),
                    ),
                    patch("publish_distribution.subprocess.run", side_effect=get_asset),
                ):
                    if tampered:
                        with self.assertRaisesRegex(ManifestError, "asset bytes"):
                            download_packet(1, version, packet, draft=False)
                    else:
                        download_packet(1, version, packet, draft=False)
                        self.assertEqual(
                            (packet / worker).read_bytes(), payloads[worker]
                        )

    def test_signed_v1_packet_requires_annotated_tag_and_current_key(self) -> None:
        self.assert_signed_packet(VERSION)

    def test_signed_v2_packet_rejects_missing_tampered_or_extra_assets(self) -> None:
        self.assert_signed_packet(WORKER_VERSION)

    def assert_signed_packet(self, version: str) -> None:
        repo, commit = self.fixture_repository()
        key = self.root / "key"
        self.command(SSH, "-q", "-t", "ed25519", "-N", "", "-f", str(key))
        public = key.with_suffix(".pub").read_text(encoding="utf-8").strip()
        policy = self.root / "allowed_signers"
        policy.write_text(
            f'revkit-release@mathews-tom namespaces="git,revkit-release-manifest-v1" {public}\n',
            encoding="utf-8",
        )
        packet = self.root / "packet"
        packet.mkdir()
        linux, crate, *worker_paths, manifest, _ = (
            packet / name for name in names(version)
        )
        worker = worker_paths[0] if worker_paths else None
        if worker is not None:
            self.assertEqual(worker.name, f"revkit-worker-{version}.tar.gz")
            worker.write_bytes(b"approved worker bytes")
        binary = self.root / "fixture-binary"
        binary.write_bytes(fixture_binary(LINUX))
        notices = self.root / "notices"
        linked = self.root / "linked"
        linked.write_text("Fixture linked component license\n", encoding="utf-8")
        notices.write_bytes(notice_header(LINUX, version) + b"Fixture notices\n")
        assemble_archive(version, binary, notices, linked, packet)
        crate.write_bytes(b"signed fixture source bytes")
        manifest.write_text(
            json.dumps(expected_manifest(version, commit, linux, crate, worker=worker)),
            encoding="utf-8",
        )
        self.command(
            SSH,
            "-Y",
            "sign",
            "-f",
            str(key),
            "-n",
            "revkit-release-manifest-v1",
            str(manifest),
        )
        args = [
            sys.executable,
            str(SCRIPT),
            "verify",
            "--version",
            version,
            "--commit",
            commit,
            "--packet",
            str(packet),
            "--allowed-signers",
            str(policy),
            "--expected-manifest-sha256",
            hashlib.sha256(manifest.read_bytes()).hexdigest(),
        ]

        def run(*extra: str) -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                [*args, *extra],
                cwd=repo,
                capture_output=True,
                text=True,
                timeout=20,
                check=False,
            )

        self.command("git", "tag", f"v{version}", cwd=repo)
        self.assertEqual(run().returncode, 1)
        self.command("git", "tag", "-d", f"v{version}", cwd=repo)
        self.command(
            "git",
            "-c",
            "gpg.format=ssh",
            "-c",
            f"user.signingkey={key}",
            "tag",
            "-s",
            f"v{version}",
            "-m",
            "fixture",
            cwd=repo,
        )
        result = run()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(run("--expected-manifest-sha256", "0" * 64).returncode, 1)
        approved = (
            "approved five files"
            if version == WORKER_VERSION
            else "approved four files"
        )
        asset = worker if worker is not None else crate
        original = asset.read_bytes()
        asset.unlink()
        result = run()
        self.assertEqual(result.returncode, 1)
        self.assertIn(approved, result.stderr)
        asset.write_bytes(original.upper())
        result = run()
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"artifact binding mismatch: {asset.name}", result.stderr)
        asset.write_bytes(original)
        other = self.root / "other-key"
        self.command(SSH, "-q", "-t", "ed25519", "-N", "", "-f", str(other))
        self.command(
            "git",
            "-c",
            "gpg.format=ssh",
            "-c",
            f"user.signingkey={other}",
            "tag",
            "-f",
            "-s",
            f"v{version}",
            "-m",
            "other fixture",
            cwd=repo,
        )
        self.assertEqual(run().returncode, 1)
        self.command(
            "git",
            "-c",
            "gpg.format=ssh",
            "-c",
            f"user.signingkey={key}",
            "tag",
            "-f",
            "-s",
            f"v{version}",
            "-m",
            "fixture",
            cwd=repo,
        )
        revoked = self.root / "revoked"
        revoked.write_text(public + "\n", encoding="utf-8")
        self.assertEqual(run("--revocations", str(revoked)).returncode, 1)
        extra = packet / f"revkit-{version}-aarch64-apple-darwin.zip"
        extra.write_bytes(b"former macOS release asset")
        result = run()
        self.assertEqual(result.returncode, 1)
        self.assertIn(approved, result.stderr)
        extra.unlink()
        self.assertEqual(run().returncode, 0)


if __name__ == "__main__":
    unittest.main()
