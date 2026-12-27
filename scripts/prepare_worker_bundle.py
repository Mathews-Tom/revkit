#!/usr/bin/env python3
"""Build the standalone worker archive from an exact local Git commit."""

from __future__ import annotations

import argparse
import gzip
import io
import os
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from pathlib import Path, PurePosixPath

from release_manifest import ManifestError, validate_release, worker_name

SELF_HOSTED = "integrations/self-hosted"
FILES = (
    "LICENSE",
    "integrations/github-actions/fixture_codex.py",
    f"{SELF_HOSTED}/README.md",
    f"{SELF_HOSTED}/controller.py",
    f"{SELF_HOSTED}/github_app.py",
    f"{SELF_HOSTED}/handoff.py",
    f"{SELF_HOSTED}/intake.py",
    f"{SELF_HOSTED}/receiver.py",
    f"{SELF_HOSTED}/review_helper.py",
    f"{SELF_HOSTED}/reviewer.py",
    f"{SELF_HOSTED}/setup_worker.py",
    # setup_worker._rehearse runs test_controller and test_handoff. Controller
    # also imports test_intake, test_receiver and test_worker. Handoff reads
    # fixture_codex.py in its original sibling GitHub Actions directory.
    f"{SELF_HOSTED}/test_controller.py",
    f"{SELF_HOSTED}/test_handoff.py",
    f"{SELF_HOSTED}/test_intake.py",
    f"{SELF_HOSTED}/test_receiver.py",
    f"{SELF_HOSTED}/test_worker.py",
    f"{SELF_HOSTED}/worker.py",
    f"{SELF_HOSTED}/worker_service.py",
)


def _git(*args: str) -> bytes:
    return subprocess.check_output(
        ("git", "--no-replace-objects", "--literal-pathspecs", *args),
        env=dict(os.environ, GIT_NO_LAZY_FETCH="1"),
    )


def _committed_inputs(commit: str) -> dict[str, tuple[int, str]]:
    if _git("rev-parse", "--verify", f"{commit}^{{commit}}").strip() != commit.encode():
        raise ManifestError("Expected the ID of a Git commit, not a tag")

    expected = ("Cargo.toml", *FILES)
    tree = _git("ls-tree", "-r", "-z", "--full-tree", commit, "--", *expected)
    entries = {}
    for entry in tree.split(b"\0")[:-1]:
        metadata, raw_path = entry.split(b"\t", 1)
        mode, kind, oid = metadata.split()
        entries[os.fsdecode(raw_path)] = (mode, kind, oid)

    inputs = {}
    for path in expected:
        if path not in entries:
            raise ManifestError(f"Missing committed input: {path}")
        mode, kind, oid = entries[path]
        if kind != b"blob" or mode not in (b"100644", b"100755"):
            raise ManifestError(f"Expected a committed regular file: {path}")
        inputs[path] = (int(mode[-3:], 8), oid.decode("ascii"))
    return inputs


def _assemble(version: str, commit: str, output: Path) -> None:
    validate_release(version, commit)
    name = worker_name(version)
    if output.name != name:
        raise ManifestError(f"Output must be named {name}")
    if os.path.lexists(output):
        raise ManifestError(f"Refusing to overwrite {output}")

    inputs = _committed_inputs(commit)
    _, cargo_oid = inputs["Cargo.toml"]
    cargo = tomllib.loads(_git("cat-file", "blob", cargo_oid).decode("utf-8"))
    package = cargo.get("package")
    if not isinstance(package, dict) or package.get("version") != version:
        raise ManifestError(
            f"Expected package version {version} in committed Cargo.toml"
        )

    root = name.removesuffix(".tar.gz")
    directories = sorted(
        {
            str(parent)
            for path in FILES
            for parent in PurePosixPath(root, path).parents
            if parent.parts
        }
    )
    with tempfile.TemporaryDirectory(
        prefix=".revkit-worker-", dir=output.parent
    ) as tmp:
        temporary = Path(tmp) / name
        with (
            temporary.open("xb") as stream,
            gzip.GzipFile(
                filename="", mode="wb", fileobj=stream, mtime=0
            ) as compressed,
            tarfile.open(
                fileobj=compressed,
                mode="w",
                format=tarfile.PAX_FORMAT,
                pax_headers={"comment": commit},  # Git archive commit convention.
            ) as archive,
        ):
            for directory in directories:
                member = tarfile.TarInfo(directory)
                member.type = tarfile.DIRTYPE
                member.mode = 0o755
                archive.addfile(member)
            for path in FILES:
                mode, oid = inputs[path]
                data = _git("cat-file", "blob", oid)
                member = tarfile.TarInfo(f"{root}/{path}")
                member.mode = mode
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))
        # Publish only complete bytes, without replacing a concurrent output.
        os.link(temporary, output)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        _assemble(args.version, args.commit, args.output)
    except (ValueError, OSError, subprocess.CalledProcessError) as exc:
        print(f"Worker bundle error: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
