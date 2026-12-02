#!/usr/bin/env python3
"""Build target-specific notice files and assemble locally prepared release archives."""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path
from typing import Any

from release_manifest import (
    LINUX,
    MACOS,
    ManifestError,
    archive_name,
    file_identity,
    regular_input,
    validate_version,
)

ROOT = Path(__file__).resolve().parents[1]
NOTICE_FILE = "THIRD-PARTY-NOTICES.txt"
LINKED_FILE = "LINKED-COMPONENT-NOTICES.txt"
LICENSE_NAMES = ("LICENSE", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE")


def notice_header(target: str, version: str) -> bytes:
    digest = file_identity(ROOT / "Cargo.lock")[1]
    return (
        f"Revkit Cargo dependency notices — {target}\n"
        f"version={version}\nCargo.lock SHA-256={digest}\n"
    ).encode()


def verify_binary_header(header: bytes) -> None:
    if header[:6] != b"\x7fELF\x02\x01" or header[18:20] != b"\x3e\x00":
        raise ManifestError("Archive binary must be Linux x86_64 ELF")


def cargo(*args: str) -> bytes:
    return subprocess.check_output(["cargo", *args], cwd=ROOT, timeout=120)


def package_ids(tree: str) -> set[tuple[str, str]]:
    result: set[tuple[str, str]] = set()
    for line in tree.splitlines():
        match = re.fullmatch(
            r"([A-Za-z0-9_-]+) v([^\s]+)(?: \([^\n]+\))?(?: \(\*\))?", line
        )
        if not match:
            raise ManifestError("Unrecognized Cargo dependency-tree entry")
        result.add((match[1], match[2]))
    return result


def identity(package: dict[str, Any]) -> tuple[str, str]:
    return package["name"], package["version"]


def render_notices(
    target: str, version: str, tree: set[tuple[str, str]], report: dict[str, Any]
) -> str:
    packages = {identity(item["package"]): item["package"] for item in report["crates"]}
    if set(packages) != tree or len(packages) != len(report["crates"]):
        raise ManifestError(
            "License scanner coverage does not match the target normal/build graph"
        )
    selected: dict[tuple[str, str], set[str]] = {}
    for license in report["licenses"]:
        for item in license["used_by"]:
            key = identity(item["crate"])
            if key not in packages or not license["source_path"]:
                raise ManifestError("Missing or unexpected license source")
            selected.setdefault(key, set()).add(license["id"])
    if set(selected) != tree:
        raise ManifestError("License assignment missing from target graph")
    lines = [
        notice_header(target, version).decode().rstrip("\n"),
        "",
        "Selected license terms are shown per package. The original packaged license and copyright texts, including alternative terms where present, follow each entry.",
        "Linked toolchain and platform components are covered separately in LINKED-COMPONENT-NOTICES.txt.",
    ]
    for key, package in sorted(packages.items()):
        if package["source"] is None:
            if key[0] != "revkit":
                raise ManifestError("Unexpected local dependency in release graph")
            continue
        if package["source"] != "registry+https://github.com/rust-lang/crates.io-index":
            raise ManifestError("Unexpected release dependency registry")
        root = Path(package["manifest_path"]).parent
        files = sorted(
            path
            for path in root.rglob("*")
            if path.is_file() and path.name.upper().startswith(LICENSE_NAMES)
        )
        if not files:
            raise ManifestError(
                f"No packaged license/notice text for {key[0]} {key[1]}"
            )
        lines.extend(
            (
                "",
                "=" * 72,
                f"{key[0]} {key[1]}",
                f"Selected: {' AND '.join(sorted(selected[key]))}",
            )
        )
        for path in files:
            with regular_input(path) as stream:
                text = stream.read().decode("utf-8")
            if not text.strip():
                raise ManifestError(f"Empty license text for {key[0]} {key[1]}")
            lines.extend(
                ("", f"--- {path.relative_to(root).as_posix()} ---", text.rstrip("\n"))
            )
    return "\n".join(lines) + "\n"


def write_notices(target: str, output: Path) -> None:
    graph = package_ids(
        cargo(
            "tree",
            "--locked",
            "--offline",
            "--target",
            target,
            "-e",
            "normal,build",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ).decode()
    )
    report = json.loads(
        cargo(
            "about",
            "generate",
            "--locked",
            "--offline",
            "--fail",
            "--format",
            "json",
            "--config",
            str(ROOT / "scripts/release-about.toml"),
            "--target",
            target,
        )
    )
    versions = [version for name, version in graph if name == "revkit"]
    if len(versions) != 1:
        raise ManifestError("Expected exactly one Revkit version in the target graph")
    text = render_notices(target, versions[0], graph, report)
    with output.open("x", encoding="utf-8", newline="\n") as stream:
        stream.write(text)


def assemble_archive(
    version: str, binary: Path, notices: Path, linked: Path, output: Path
) -> None:
    # Assembly does not claim a commit, signature, or linked-component audit.
    validate_version(version)
    with regular_input(notices) as stream:
        header = notice_header(LINUX, version)
        if stream.read(len(header)) != header:
            raise ManifestError(
                "Cargo notice file does not match target, version and lockfile"
            )
    with regular_input(linked) as stream:
        if not stream.read().strip():
            raise ManifestError("A reviewed linked-component notice file is required")
    with regular_input(binary) as stream:
        verify_binary_header(stream.read(20))
    files = (
        ("revkit", binary, 0o755),
        ("LICENSE", ROOT / "LICENSE", 0o644),
        (NOTICE_FILE, notices, 0o644),
        (LINKED_FILE, linked, 0o644),
    )
    destination = output / archive_name(version)
    with tempfile.TemporaryDirectory(
        prefix=".revkit-archive-", dir=output
    ) as directory:
        temporary = Path(directory) / "archive"
        with tarfile.open(temporary, "x:gz") as tar:
            for name, path, mode in files:
                with regular_input(path) as stream:
                    info = tarfile.TarInfo(name)
                    info.size = os.fstat(stream.fileno()).st_size
                    info.mode = mode
                    if not info.size:
                        raise ManifestError(f"Empty archive member: {name}")
                    tar.addfile(info, stream)
        # Promote only a complete archive, and never replace an earlier output.
        os.link(temporary, destination)


def verify_archive(path: Path, version: str) -> None:
    required = {"revkit", "LICENSE", NOTICE_FILE, LINKED_FILE}
    limit = 4 * 1024 * 1024
    metadata: dict[str, bytes] = {}
    with (
        regular_input(path) as stream,
        tarfile.open(fileobj=stream, mode="r:gz") as archive,
    ):
        entries = archive.getmembers()
        if (
            len(entries) != len(required)
            or {entry.name for entry in entries} != required
        ):
            raise ManifestError("Unexpected or duplicate archive members")
        for entry in entries:
            if not entry.isfile() or not entry.size:
                raise ManifestError("Archive member must be a nonempty regular file")
            source = archive.extractfile(entry)
            if source is None:
                raise ManifestError("Archive member is unreadable")
            with source:
                if entry.name == "revkit":
                    if not entry.mode & 0o111:
                        raise ManifestError("Archive binary is not executable")
                    verify_binary_header(source.read(20))
                    while source.read(1024 * 1024):
                        pass
                else:
                    if entry.size > limit:
                        raise ManifestError("Archive notice exceeds metadata limit")
                    metadata[entry.name] = source.read(limit + 1)
    if metadata["LICENSE"] != (ROOT / "LICENSE").read_bytes():
        raise ManifestError("Archive project license does not match the release source")
    if (
        not metadata[NOTICE_FILE].startswith(notice_header(LINUX, version))
        or not metadata[LINKED_FILE].strip()
    ):
        raise ManifestError(
            "Archive lacks target Cargo notices or linked-component notices"
        )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    notices = commands.add_parser("notices")
    notices.add_argument("--target", choices=(MACOS, LINUX), required=True)
    notices.add_argument("--output", type=Path, required=True)
    archive = commands.add_parser("archive")
    archive.add_argument("--version", required=True)
    archive.add_argument("--binary", type=Path, required=True)
    archive.add_argument("--notices", type=Path, required=True)
    archive.add_argument("--linked-notices", type=Path, required=True)
    archive.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args()
    try:
        if args.command == "notices":
            write_notices(args.target, args.output)
        else:
            assemble_archive(
                args.version,
                args.binary,
                args.notices,
                args.linked_notices,
                args.output_dir,
            )
    except (
        OSError,
        ValueError,
        KeyError,
        UnicodeError,
        subprocess.SubprocessError,
    ) as error:
        print(f"Distribution preparation rejected: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
