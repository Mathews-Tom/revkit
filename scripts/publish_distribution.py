#!/usr/bin/env python3
"""Verify independent release inputs and promote exact signed distribution bytes."""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
from pathlib import Path, PurePosixPath
from typing import Any

from prepare_distribution import verify_archive
from release_manifest import (
    CRATE,
    MAX_REVOCATIONS,
    Manifest,
    ManifestError,
    artifact_inventory,
    expected_manifest,
    file_identity,
    read_metadata,
    validate_manifest,
    validate_release,
    validate_signer_policy,
    verify_signature,
)

REPO = "Mathews-Tom/revkit"
REGISTRY = "https://crates.io/api/v1/crates/new"
REGISTRY_SOURCE = "registry+https://github.com/rust-lang/crates.io-index"
MAX_CRATE = 10 * 1024 * 1024
MAX_UNPACKED = 64 * 1024 * 1024
METADATA = ("RELEASE-MANIFEST.json", "RELEASE-MANIFEST.json.sig")


def names(version: str) -> tuple[str, ...]:
    return (*(name for name, _, _ in artifact_inventory(version)), *METADATA)


def git(*args: str) -> bytes:
    return subprocess.check_output(["git", *args], timeout=30, stderr=subprocess.PIPE)


def verify_tag(
    version: str, commit: str, policy: Path, revocations: Path | None
) -> None:
    validate_release(version, commit)
    tag = f"v{version}"
    tag_oid = git("rev-parse", "--verify", f"refs/tags/{tag}").decode().strip()
    raw = git("cat-file", "tag", tag_oid)
    expected = f"object {commit}\ntype commit\ntag {tag}\n".encode()
    if not raw.startswith(expected) or b"\n-----BEGIN SSH SIGNATURE-----\n" not in raw:
        raise ManifestError(
            "Expected an annotated SSH-signed release tag binding the approved commit"
        )
    if git("rev-parse", "--verify", "HEAD").decode().strip() != commit:
        raise ManifestError("Checked-out release commit does not match approved commit")
    git("merge-base", "--is-ancestor", commit, "refs/remotes/origin/main")
    trusted = read_metadata(policy)
    validate_signer_policy(trusted)
    with tempfile.TemporaryDirectory(prefix="revkit-release-tag-") as directory:
        root = Path(directory)
        allowed = root / "allowed_signers"
        allowed.write_bytes(trusted)
        argv = [
            "-c",
            "gpg.format=ssh",
            "-c",
            "gpg.ssh.program=/usr/bin/ssh-keygen",
            "-c",
            f"gpg.ssh.allowedSignersFile={allowed}",
            "-c",
            "gpg.openpgp.program=/usr/bin/false",
            "-c",
            "gpg.x509.program=/usr/bin/false",
        ]
        if revocations is not None:
            revoked = root / "revoked"
            revoked.write_bytes(read_metadata(revocations, MAX_REVOCATIONS))
            argv.extend(["-c", f"gpg.ssh.revocationFile={revoked}"])
        git(*argv, "verify-tag", tag_oid)


def verify_packet(
    version: str,
    commit: str,
    packet: Path,
    policy: Path,
    revocations: Path | None,
    expected_manifest_sha256: str,
) -> Manifest:
    expected_names = names(version)
    if {path.name for path in packet.iterdir()} != set(expected_names):
        count = "five" if len(expected_names) == 5 else "four"
        raise ManifestError(
            f"Release packet must contain exactly the approved {count} files"
        )
    linux, crate, *worker, manifest, signature = (
        packet / name for name in expected_names
    )
    data = read_metadata(manifest)
    if hashlib.sha256(data).hexdigest() != expected_manifest_sha256:
        raise ManifestError("Release manifest differs from the approved digest")
    verify_signature(data, signature, policy, revocations)
    reference = expected_manifest(
        version, commit, linux, crate, worker=worker[0] if worker else None
    )
    validate_manifest(data, reference)
    verify_archive(linux, version)
    verify_tag(version, commit, policy, revocations)
    return reference


def release_details(release_id: int, version: str, *, draft: bool) -> dict[str, Any]:
    result = subprocess.check_output(
        ["gh", "api", f"repos/{REPO}/releases/{release_id}"],
        timeout=30,
        stderr=subprocess.PIPE,
    )
    data: dict[str, Any] = json.loads(result)
    if (
        data.get("id") != release_id
        or data.get("draft") is not draft
        or data.get("tag_name") != f"v{version}"
    ):
        raise ManifestError(
            "Release ID, tag or draft state does not match the approved release"
        )
    assets = data["assets"]
    expected = set(names(version))
    if len(assets) != len(expected) or {asset["name"] for asset in assets} != expected:
        raise ManifestError("Release assets do not match the approved packet filenames")
    if len({asset["id"] for asset in assets}) != len(assets) or any(
        type(asset["id"]) is not int or asset["id"] <= 0 for asset in assets
    ):
        raise ManifestError("Invalid or duplicate release asset identity")
    return data


def match_remote_assets(
    details: dict[str, Any], identities: dict[str, tuple[int, str]]
) -> None:
    for asset in details["assets"]:
        size, digest = identities[asset["name"]]
        if (
            asset.get("size") != size
            or asset.get("digest") != f"sha256:{digest}"
            or asset.get("state") != "uploaded"
        ):
            raise ManifestError(
                "Remote release asset bytes do not match the verified packet"
            )


def download_packet(
    release_id: int, version: str, packet: Path, *, draft: bool
) -> None:
    details = release_details(release_id, version, draft=draft)
    packet.mkdir(mode=0o700)
    for asset in details["assets"]:
        with (packet / asset["name"]).open("xb") as stream:
            subprocess.run(
                [
                    "gh",
                    "api",
                    "-H",
                    "Accept: application/octet-stream",
                    f"repos/{REPO}/releases/assets/{asset['id']}",
                ],
                stdout=stream,
                stderr=subprocess.PIPE,
                check=True,
                timeout=180,
            )
    match_remote_assets(
        details, {path.name: file_identity(path) for path in packet.iterdir()}
    )


def unpack_crate(data: bytes, version: str, destination: Path) -> Path:
    prefix = f"revkit-{version}"
    seen: set[PurePosixPath] = set()
    total = 0
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        for member in archive:
            relative = PurePosixPath(member.name)
            if (
                relative.is_absolute()
                or not relative.parts
                or relative.parts[0] != prefix
                or ".." in relative.parts
                or relative in seen
                or not (member.isdir() or member.isfile())
            ):
                raise ManifestError(
                    "Unsafe or duplicate member in the signed source package"
                )
            seen.add(relative)
            path = destination.joinpath(*relative.parts)
            if member.isdir():
                path.mkdir(parents=True, exist_ok=True)
                continue
            total += member.size
            if total > MAX_UNPACKED:
                raise ManifestError("Source package exceeds expanded size limit")
            path.parent.mkdir(parents=True, exist_ok=True)
            source = archive.extractfile(member)
            if source is None:
                raise ManifestError("Unreadable source package member")
            with source, path.open("xb") as stream:
                shutil.copyfileobj(source, stream)
    return destination / prefix


def crate_request(data: bytes, version: str, commit: str) -> bytes:
    """Construct the Cargo registry API body from the signed .crate, never repack it."""
    with tempfile.TemporaryDirectory(prefix="revkit-crate-metadata-") as directory:
        root = unpack_crate(data, version, Path(directory))
        vcs = json.loads((root / ".cargo_vcs_info.json").read_bytes())
        if (
            vcs.get("git", {}).get("sha1") != commit
            or vcs["git"].get("dirty", False)
            or vcs.get("path_in_vcs") != ""
        ):
            raise ManifestError(
                "Source package VCS metadata does not bind the clean release commit"
            )
        # Cargo normalizes semver requirements and dependency kinds from the
        # actual packaged manifest. No dependency resolution/build is needed.
        cargo_metadata = subprocess.check_output(
            [
                "cargo",
                "metadata",
                "--no-deps",
                "--locked",
                "--offline",
                "--format-version",
                "1",
            ],
            cwd=root,
            timeout=60,
        )
        packages = json.loads(cargo_metadata)["packages"]
        if len(packages) != 1:
            raise ManifestError("Expected one Revkit source package")
        package = packages[0]
        if (
            package["name"] != "revkit"
            or package["version"] != version
            or package.get("publish") not in (None, ["crates-io"])
        ):
            raise ManifestError(
                "Source package metadata does not match the authorized crate"
            )
        # Cargo metadata does not expose badges. Refuse that declaration rather
        # than silently omit publish metadata if the manifest gains it.
        import tomllib

        manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
        if manifest.get("badges") or manifest.get("package", {}).get("badges"):
            raise ManifestError("Unsupported source package badge metadata")
        deps = []
        for dep in package["dependencies"]:
            if (
                dep["source"] != REGISTRY_SOURCE
                or dep.get("registry") is not None
                or dep.get("artifact") is not None
            ):
                raise ManifestError(
                    "Only ordinary crates.io dependency metadata is supported"
                )
            deps.append(
                {
                    "name": dep["name"],
                    "version_req": dep["req"],
                    "features": dep["features"],
                    "optional": dep["optional"],
                    "default_features": dep["uses_default_features"],
                    "target": dep["target"],
                    "kind": dep["kind"] or "normal",
                    "registry": None,
                    "explicit_name_in_toml": dep["rename"],
                }
            )
        readme = package["readme"]

        def package_path(name: str) -> Path:
            relative = PurePosixPath(name)
            if relative.is_absolute() or ".." in relative.parts:
                raise ManifestError("Unsafe package metadata file path")
            return root.joinpath(*relative.parts)

        if package["license_file"] is not None:
            package_path(package["license_file"]).stat()
        metadata = {
            "name": package["name"],
            "vers": package["version"],
            "deps": deps,
            "features": package["features"],
            "authors": package["authors"],
            "description": package["description"],
            "documentation": package["documentation"],
            "homepage": package["homepage"],
            "readme": package_path(readme).read_text(encoding="utf-8")
            if readme
            else None,
            "readme_file": readme,
            "keywords": package["keywords"],
            "categories": package["categories"],
            "license": package["license"],
            "license_file": package["license_file"],
            "repository": package["repository"],
            "badges": {},
            "links": package["links"],
            "rust_version": package["rust_version"],
        }
    encoded = json.dumps(metadata, separators=(",", ":"), ensure_ascii=False).encode()
    return (
        struct.pack("<I", len(encoded)) + encoded + struct.pack("<I", len(data)) + data
    )


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(
        self,
        req: urllib.request.Request,
        fp: Any,
        code: int,
        msg: str,
        headers: Any,
        newurl: str,
    ) -> None:
        return None


def publish_crate(
    version: str,
    commit: str,
    packet: Path,
    policy: Path,
    revocations: Path | None,
    expected_sha256: str,
    expected_manifest_sha256: str,
) -> None:
    # Remove the short-lived token from the environment before any subprocess.
    token = os.environ.pop("CARGO_REGISTRY_TOKEN", None)
    if not token:
        raise ManifestError(
            "An explicitly authorized crates.io publishing token is required"
        )
    approved = verify_packet(
        version, commit, packet, policy, revocations, expected_manifest_sha256
    )
    crate = next(entry for entry in approved["artifacts"] if entry["kind"] == CRATE)
    if crate["sha256"] != expected_sha256:
        raise ManifestError(
            "Signed source package differs from the previously verified digest"
        )
    data = read_metadata(packet / crate["name"], MAX_CRATE)
    if (
        len(data) != crate["size"]
        or hashlib.sha256(data).hexdigest() != crate["sha256"]
    ):
        raise ManifestError("Source package changed after signed packet verification")
    body = crate_request(data, version, commit)
    request = urllib.request.Request(
        REGISTRY,
        data=body,
        method="PUT",
        headers={
            "Authorization": token,
            "Content-Type": "application/octet-stream",
            "Accept": "application/json",
            "User-Agent": "revkit-release/1 (https://github.com/Mathews-Tom/revkit)",
        },
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    try:
        with opener.open(request, timeout=120) as response:
            result = json.loads(response.read(1024 * 1024 + 1))
        if not isinstance(result, dict) or result.get("errors"):
            raise ManifestError("Registry did not confirm publication")
    except (OSError, ValueError) as error:
        raise ManifestError(
            "Registry upload status uncertain or rejected; inspect the registry before any retry"
        ) from error
    print(
        f"Registry accepted source package SHA-256 {crate['sha256']}; independently retrieve and verify it"
    )


def publish_github(
    release_id: int,
    version: str,
    commit: str,
    packet: Path,
    policy: Path,
    revocations: Path | None,
    expected_manifest_sha256: str,
) -> None:
    approved = verify_packet(
        version, commit, packet, policy, revocations, expected_manifest_sha256
    )
    identities = {
        entry["name"]: (entry["size"], entry["sha256"])
        for entry in approved["artifacts"]
    }
    for name in METADATA:
        identities[name] = file_identity(packet / name)
    if identities[METADATA[0]][1] != expected_manifest_sha256:
        raise ManifestError("Approved manifest changed after verification")
    crate = next(entry for entry in approved["artifacts"] if entry["kind"] == CRATE)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
    with opener.open(
        f"https://static.crates.io/crates/revkit/{crate['name']}", timeout=60
    ) as response:
        registry_bytes = response.read(MAX_CRATE + 1)
    if (
        len(registry_bytes) != crate["size"]
        or hashlib.sha256(registry_bytes).hexdigest() != crate["sha256"]
    ):
        raise ManifestError(
            "Published registry package does not match the signed release; do not promote the draft"
        )
    details = release_details(release_id, version, draft=True)
    match_remote_assets(details, identities)
    # The release owner must freeze edits to this draft. GitHub does not offer
    # an atomic conditional promotion of the complete asset set.
    subprocess.run(
        [
            "gh",
            "api",
            "--method",
            "PATCH",
            f"repos/{REPO}/releases/{release_id}",
            "-F",
            "draft=false",
        ],
        stdout=subprocess.DEVNULL,
        check=True,
        timeout=60,
    )
    match_remote_assets(release_details(release_id, version, draft=False), identities)
    print(
        "Published release metadata matches the verified packet; independently retrieve and verify the assets"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("download", "verify", "publish-crate", "publish-github"):
        sub = commands.add_parser(name)
        sub.add_argument("--version", required=True)
        sub.add_argument("--commit", required=True)
        sub.add_argument("--packet", required=True, type=Path)
        if name in ("download", "publish-github"):
            sub.add_argument("--release-id", required=True, type=int)
        if name == "download":
            sub.add_argument("--published", action="store_true")
        else:
            sub.add_argument("--allowed-signers", required=True, type=Path)
            sub.add_argument("--revocations", type=Path)
            sub.add_argument("--expected-manifest-sha256", required=True)
        if name == "publish-crate":
            sub.add_argument("--expected-crate-sha256", required=True)
    args = parser.parse_args()
    try:
        validate_release(args.version, args.commit)
        if args.command == "download":
            if args.release_id <= 0:
                raise ManifestError("Expected positive release ID")
            download_packet(
                args.release_id, args.version, args.packet, draft=not args.published
            )
        elif args.command == "verify":
            approved = verify_packet(
                args.version,
                args.commit,
                args.packet,
                args.allowed_signers,
                args.revocations,
                args.expected_manifest_sha256,
            )
            count = "all" if approved["schema_version"] == 2 else "both"
            print(f"Signed release tag and {count} artifact identities verified")
        elif args.command == "publish-crate":
            publish_crate(
                args.version,
                args.commit,
                args.packet,
                args.allowed_signers,
                args.revocations,
                args.expected_crate_sha256,
                args.expected_manifest_sha256,
            )
        else:
            publish_github(
                args.release_id,
                args.version,
                args.commit,
                args.packet,
                args.allowed_signers,
                args.revocations,
                args.expected_manifest_sha256,
            )
    except (
        OSError,
        ValueError,
        KeyError,
        tarfile.TarError,
        subprocess.SubprocessError,
    ) as error:
        print(f"Distribution operation rejected: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
