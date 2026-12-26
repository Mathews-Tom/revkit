"""Prepare exact Git objects in the controller, away from the reviewer login."""

from __future__ import annotations

import argparse
import base64
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable
from functools import partial
from pathlib import Path
from typing import Literal

from github_app import REPOSITORY, GitHubApp, GitHubUnavailable, GitSource
from handoff import launch_review, probe_reviewer, stop_on_sigterm
from intake import Comparison, Refused, commit_sha, load_allowlist, queue_path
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


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Consume the private RevKit webhook queue and publish advisory GitHub Checks."
    )
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--once", action="store_true", help="process at most one queued comparison"
    )
    mode.add_argument(
        "--watch",
        action="store_true",
        help="keep polling the queue for new comparisons",
    )
    parser.add_argument(
        "--state-dir",
        required=True,
        type=Path,
        help="existing owner-private queue directory",
    )
    parser.add_argument(
        "--config", required=True, type=Path, help="repository allowlist JSON"
    )
    parser.add_argument("--app-id", required=True, type=int)
    parser.add_argument(
        "--app-key-file", required=True, type=Path, help="owner-only GitHub App key"
    )
    parser.add_argument("--git", type=Path, default=Path("/usr/bin/git"))
    parser.add_argument("--reviewer-helper", required=True, type=Path)
    parser.add_argument("--reviewer-uid", required=True, type=int)
    args = parser.parse_args()
    try:
        queue_path(args.state_dir)
        load_allowlist(args.config)
        if (
            not args.git.is_absolute()
            or not args.git.is_file()
            or not os.access(args.git, os.X_OK)
        ):
            raise Refused("Configure an absolute, executable Git binary.")
        probe_reviewer(args.reviewer_helper, args.reviewer_uid)
        app = GitHubApp(args.app_id, args.app_key_file)
        if args.watch:
            # On reboot the queue can exist before GitHub is reachable. Don't
            # claim (and permanently interrupt) a comparison during startup.
            app.check_access()
        else:
            app.check_key()
        handoff = partial(
            launch_review,
            git=args.git,
            helper=args.reviewer_helper,
            reviewer_uid=args.reviewer_uid,
        )
        while True:
            result = run_advisory(
                args.state_dir,
                args.config,
                app=app,
                git=args.git,
                review_snapshot=handoff,
            )
            if result is not None or args.once:
                print(result or "idle", flush=True)
            if args.once:
                return 0
            if result is None:
                time.sleep(1)
    except KeyboardInterrupt:
        return 130
    except (Refused, GitHubUnavailable) as error:
        print(f"RevKit controller stopped: {error}", file=sys.stderr)
    except (OSError, sqlite3.Error, subprocess.TimeoutExpired):
        print(
            "RevKit controller could not access its queue or reviewer helper.",
            file=sys.stderr,
        )
    return 1


if __name__ == "__main__":
    stop_on_sigterm()
    sys.exit(main())
