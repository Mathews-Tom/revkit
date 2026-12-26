"""Prepare exact Git objects in the controller, away from the reviewer login."""

from __future__ import annotations

import base64
import os
import subprocess
import tempfile
from collections.abc import Callable
from functools import partial
from pathlib import Path
from typing import Literal

from github_app import REPOSITORY, GitHubApp, GitSource
from intake import Comparison, Refused, commit_sha
from worker import Advisory, StaleComparison, comparison_current, run_one


def fetch_snapshot(
    comparison: Comparison, source: GitSource, workspace: Path, *, git: Path
) -> Path:
    if not git.is_absolute():
        raise Refused(
            "The Git executable must use an operator-configured absolute path."
        )
    if not REPOSITORY.fullmatch(source.repository):
        raise Refused("The Git source must be a canonical GitHub repository name.")
    base, head = commit_sha(comparison.base_sha), commit_sha(comparison.head_sha)
    repository = workspace / "repository"
    home = workspace / "git-home"
    repository.mkdir(mode=0o700)
    home.mkdir(mode=0o700)
    env = {
        "HOME": str(home),
        "PATH": os.defpath,
        "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_ALLOW_PROTOCOL": "https",
    }

    def run(*args: str, fetch: bool = False) -> bytes:
        command = [
            str(git),
            "-c",
            f"core.hooksPath={os.devnull}",
            "-c",
            "credential.helper=",
            "-c",
            "http.followRedirects=false",
            "-c",
            "http.sslVerify=true",
        ]
        process_env = env
        if fetch:
            header = base64.b64encode(f"x-access-token:{source.token}".encode()).decode(
                "ascii"
            )
            command.append(
                "--config-env=http.https://github.com/.extraHeader=REVKIT_GIT_HEADER"
            )
            process_env = env | {"REVKIT_GIT_HEADER": f"Authorization: Basic {header}"}
        try:
            process = subprocess.run(
                [*command, *args],
                cwd=repository,
                env=process_env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                timeout=90 if fetch else 10,
                check=False,
            )
        except (OSError, subprocess.TimeoutExpired):
            raise Refused(
                f"Git {args[0]} could not finish preparing the pinned objects."
            ) from None
        if process.returncode != 0:
            raise Refused(f"Git {args[0]} could not prepare the pinned objects.")
        return process.stdout.strip()

    run("init", "--quiet", "--template=", "--initial-branch=revkit-snapshot")
    run(
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-recurse-submodules",
        "--no-write-fetch-head",
        f"https://github.com/{source.repository}.git",
        base,
        head,
        fetch=True,
    )
    for expected in (base, head):
        if run("rev-parse", "--verify", f"{expected}^{{commit}}") != expected.encode(
            "ascii"
        ):
            raise Refused("Fetched Git object does not match the requested commit.")
    return repository


def run_advisory(
    directory: Path,
    allowlist: Path,
    *,
    app: GitHubApp,
    git: Path,
    review_snapshot: Callable[[Comparison, Path], Advisory],
) -> Literal["stale", "published"] | None:
    """Run one job through a caller-provided isolated reviewer handoff.

    The handoff must transfer only the prepared objects and comparison to the
    dedicated review UID. It never receives the controller's App credentials.
    """

    def review(comparison: Comparison) -> Advisory:
        with tempfile.TemporaryDirectory(prefix="review-", dir=directory) as workspace:
            repository = fetch_snapshot(
                comparison, app.source(comparison), Path(workspace), git=git
            )
            if not comparison_current(comparison, allowlist, app.read_pull):
                raise StaleComparison("PR moved while fetching its pinned objects.")
            return review_snapshot(comparison, repository)

    return run_one(
        directory,
        allowlist,
        read_pull=app.read_pull,
        review=review,
        publish=partial(app.publish, allowlist=allowlist),
    )
