#!/usr/bin/env python3
"""Generate and verify Revkit release manifests without signing or publishing."""

from __future__ import annotations

import argparse
import base64
import binascii
import hashlib
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import BinaryIO, TypedDict

SIGNER = "revkit-release@mathews-tom"
NAMESPACE = "revkit-release-manifest-v1"
MACOS = "aarch64-apple-darwin"
LINUX = "x86_64-unknown-linux-gnu"
ARCHIVE = "github-release-archive"
CRATE = "crates-io-source-package"
MAX_METADATA = 64 * 1024
MAX_REVOCATIONS = 4 * 1024 * 1024
SSH_KEYGEN = "/usr/bin/ssh-keygen"


class ManifestError(ValueError):
    pass


class Artifact(TypedDict):
    name: str
    kind: str
    target: str | None
    size: int
    sha256: str


class Manifest(TypedDict):
    schema_version: int
    version: str
    commit: str
    tag: str
    artifacts: list[Artifact]


@contextmanager
def regular_input(path: Path) -> Iterator[BinaryIO]:
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        before = os.fstat(stream.fileno())
        if not stat.S_ISREG(before.st_mode):
            raise ManifestError(f"Not a regular input file: {path}")
        yield stream
        after = os.fstat(stream.fileno())
        if (before.st_size, before.st_mtime_ns, before.st_ctime_ns) != (
            after.st_size,
            after.st_mtime_ns,
            after.st_ctime_ns,
        ):
            raise ManifestError(f"Input changed while reading: {path}")


def read_metadata(path: Path, limit: int = MAX_METADATA) -> bytes:
    with regular_input(path) as stream:
        data = stream.read(limit + 1)
    if not data or len(data) > limit:
        raise ManifestError(f"Input must contain 1–{limit} bytes: {path}")
    return data


def file_identity(path: Path) -> tuple[int, str]:
    digest = hashlib.sha256()
    size = 0
    with regular_input(path) as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            size += len(chunk)
            digest.update(chunk)
        if size != os.fstat(stream.fileno()).st_size:
            raise ManifestError(f"Input size changed while reading: {path}")
    if size == 0:
        raise ManifestError(f"Empty release artifact: {path}")
    return size, digest.hexdigest()


def validate_version(version: str) -> None:
    semver = re.fullmatch(
        r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
        r"(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
        r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?",
        version,
    )
    if not semver or any(
        part.isdigit() and len(part) > 1 and part.startswith("0")
        for part in (semver.group(4) or "").split(".")
    ):
        raise ManifestError("Expected a SemVer release version")


def validate_release(version: str, commit: str) -> None:
    validate_version(version)
    if not re.fullmatch(r"(?:[0-9a-f]{40}|[0-9a-f]{64})", commit) or set(commit) == {
        "0"
    }:
        raise ManifestError("Expected a full nonzero lowercase Git commit ID")


def expected_manifest(
    version: str, commit: str, macos: Path, linux: Path, crate: Path
) -> Manifest:
    validate_release(version, commit)
    files = ((macos, ARCHIVE, MACOS), (linux, ARCHIVE, LINUX), (crate, CRATE, None))
    names = [path.name for path, _, _ in files]
    if len(set(names)) != len(names) or any(
        not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._+-]{0,254}", name) for name in names
    ):
        raise ManifestError("Release artifact basenames must be unique and safe")
    if crate.name != f"revkit-{version}.crate" or any(
        path.name.endswith(".crate") for path in (macos, linux)
    ):
        raise ManifestError(
            "Expected two archives and the exact versioned Revkit .crate"
        )
    artifacts: list[Artifact] = []
    for path, kind, target in files:
        size, sha256 = file_identity(path)
        artifacts.append(
            {
                "name": path.name,
                "kind": kind,
                "target": target,
                "size": size,
                "sha256": sha256,
            }
        )
    return {
        "schema_version": 1,
        "version": version,
        "commit": commit,
        "tag": f"v{version}",
        "artifacts": artifacts,
    }


def unique_object(pairs: list[tuple[str, object]]) -> dict[str, object]:
    result: dict[str, object] = {}
    for key, value in pairs:
        if key in result:
            raise ManifestError("Duplicate JSON field in release manifest")
        result[key] = value
    return result


def validate_manifest(data: bytes, expected: Manifest) -> None:
    actual: object = json.loads(data.decode("utf-8"), object_pairs_hook=unique_object)
    if not isinstance(actual, dict) or actual.keys() != expected.keys():
        raise ManifestError("Invalid release manifest fields")
    if type(actual["schema_version"]) is not int or actual["schema_version"] != 1:
        raise ManifestError("Unsupported release manifest schema version")
    for key, value in (
        ("version", expected["version"]),
        ("commit", expected["commit"]),
        ("tag", expected["tag"]),
    ):
        if actual[key] != value:
            raise ManifestError(
                f"Release manifest {key} does not match expected identity"
            )
    entries = actual["artifacts"]
    if not isinstance(entries, list) or len(entries) != len(expected["artifacts"]):
        raise ManifestError(
            "Expected exactly two target archives and one source package"
        )
    remaining = {entry["name"]: entry for entry in expected["artifacts"]}
    for entry in entries:
        if not isinstance(entry, dict) or not isinstance(entry.get("name"), str):
            raise ManifestError("Invalid release manifest artifact entry")
        reference = remaining.pop(entry["name"], None)
        if reference is None:
            raise ManifestError("Unexpected or duplicate release artifact name")
        if type(entry.get("size")) is not int or entry != reference:
            raise ManifestError(
                f"Release artifact binding mismatch: {reference['name']}"
            )


def validate_signer_policy(data: bytes) -> None:
    # Restrict the independently obtained policy to the release principal and
    # dedicated Ed25519 keys. Multiple distinct keys permit approved rotation.
    prefix = b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x20"
    keys: set[bytes] = set()
    for line in data.decode("utf-8").splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        fields = line.split(maxsplit=4)
        if (
            len(fields) < 4
            or fields[0] != SIGNER
            or fields[1]
            not in (
                f'namespaces="git,{NAMESPACE}"',
                f'namespaces="{NAMESPACE},git"',
            )
            or fields[2] != "ssh-ed25519"
        ):
            raise ManifestError(
                "Allowed-signers policy must contain dedicated release keys only"
            )
        try:
            key = base64.b64decode(fields[3], validate=True)
        except (ValueError, binascii.Error) as error:
            raise ManifestError("Malformed Ed25519 release public key") from error
        if len(key) != len(prefix) + 32 or not key.startswith(prefix) or key in keys:
            raise ManifestError("Malformed or duplicate Ed25519 release public key")
        keys.add(key)
    if not keys:
        raise ManifestError("Allowed-signers policy has no release key")


def verify_signature(
    data: bytes, signature: Path, allowed_signers: Path, revocations: Path | None
) -> None:
    sig = read_metadata(signature)
    policy = read_metadata(allowed_signers)
    validate_signer_policy(policy)
    revoked = read_metadata(revocations, MAX_REVOCATIONS) if revocations else None
    # OpenSSH consumes path inputs; snapshot the exact files in an isolated
    # directory so verification does not reopen caller-controlled paths.
    with tempfile.TemporaryDirectory(prefix="revkit-release-verify-") as directory:
        root = Path(directory)
        (root / "signature").write_bytes(sig)
        (root / "allowed_signers").write_bytes(policy)
        argv = [
            SSH_KEYGEN,
            "-Y",
            "verify",
            "-f",
            str(root / "allowed_signers"),
            "-I",
            SIGNER,
            "-n",
            NAMESPACE,
            "-s",
            str(root / "signature"),
        ]
        if revoked is not None:
            (root / "revocations").write_bytes(revoked)
            argv.extend(["-r", str(root / "revocations")])
        result = subprocess.run(
            argv, input=data, capture_output=True, timeout=15, check=False
        )
        if result.returncode != 0:
            raise ManifestError(
                "Release signature rejected by OpenSSH or current trust policy"
            )


def parser() -> argparse.ArgumentParser:
    root = argparse.ArgumentParser(description=__doc__)
    commands = root.add_subparsers(dest="command", required=True)
    generate = commands.add_parser(
        "generate", help="write an unsigned release manifest"
    )
    verify = commands.add_parser(
        "verify", help="verify signature and all expected artifact bytes"
    )
    for command in (generate, verify):
        command.add_argument("--version", required=True)
        command.add_argument("--commit", required=True)
        command.add_argument("--macos-archive", type=Path, required=True)
        command.add_argument("--linux-archive", type=Path, required=True)
        command.add_argument("--crate", type=Path, required=True)
    generate.add_argument("--output", type=Path, required=True)
    verify.add_argument("--manifest", type=Path, required=True)
    verify.add_argument("--signature", type=Path, required=True)
    verify.add_argument(
        "--allowed-signers",
        type=Path,
        required=True,
        help="independently trusted current policy",
    )
    verify.add_argument(
        "--revocations", type=Path, help="current OpenSSH revoked-key list or KRL"
    )
    return root


def main() -> int:
    args = parser().parse_args()
    try:
        if args.command == "verify":
            data = read_metadata(args.manifest)
            verify_signature(
                data, args.signature, args.allowed_signers, args.revocations
            )
        manifest = expected_manifest(
            args.version,
            args.commit,
            args.macos_archive,
            args.linux_archive,
            args.crate,
        )
        if args.command == "generate":
            payload = (json.dumps(manifest, indent=2) + "\n").encode("utf-8")
            if len(payload) > MAX_METADATA:
                raise ManifestError("Release manifest exceeds metadata size limit")
            with args.output.open("xb") as stream:
                stream.write(payload)
            print("Unsigned release manifest generated")
        else:
            validate_manifest(data, manifest)
            print(
                "Release manifest signature and all three artifact identities verified"
            )
    except (
        ManifestError,
        OSError,
        UnicodeError,
        ValueError,
        RecursionError,
        subprocess.SubprocessError,
    ) as error:
        print(f"Release manifest rejected: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
