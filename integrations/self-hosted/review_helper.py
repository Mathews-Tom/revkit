"""Receive a pinned review under an operator-provisioned account.

The administrator-owned, no-argument sudo target must invoke this file with an
absolute Python interpreter (with -EsB), fixed options, and no caller inputs
other than stdin. Keep this module and its imports administrator-controlled.
"""

from __future__ import annotations

import argparse
import json
import os
import pwd
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import BinaryIO

from handoff import (
    MAX_REPLY_BYTES,
    PACK_SECONDS,
    SCHEMA,
    git_environment,
    receive_header,
    receive_pack,
    stop_on_sigterm,
)
from intake import Comparison, Refused
from reviewer import run_review
from worker import Advisory, Outcome


def _import_pack(repository: Path, pack: BinaryIO, git: Path) -> None:
    environment = git_environment()
    for args, source in (
        (["init", "--quiet", "--template=", "--object-format=sha1"], None),
        (["index-pack", "--stdin", "--strict"], pack),
    ):
        process = subprocess.run(
            [str(git), "--no-replace-objects", *args],
            cwd=repository,
            env=environment,
            stdin=source if source is not None else subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=PACK_SECONDS,
            check=False,
        )
        if process.returncode != 0:
            raise Refused("The helper could not import the pinned Git pack.")


def _reply(
    stream: BinaryIO, uid: int, comparison: Comparison, advisory: Advisory
) -> None:
    data = json.dumps(
        {
            "schema": SCHEMA,
            "reviewer_uid": uid,
            "comparison": comparison._asdict(),
            "outcome": advisory.outcome,
            "report": advisory.report,
        },
        ensure_ascii=False,
    ).encode("utf-8")
    if len(data) > MAX_REPLY_BYTES:
        raise Refused("The bounded review response cannot be transferred.")
    stream.write(data)
    stream.flush()


def main() -> int:
    parser = argparse.ArgumentParser(description="Review one pinned Git object pack")
    parser.add_argument("--reviewer-uid", required=True, type=int)
    parser.add_argument("--git", required=True, type=Path)
    parser.add_argument("--revkit", required=True, type=Path)
    parser.add_argument("--profile", required=True)
    parser.add_argument("--timeout", required=True, type=int)
    args = parser.parse_args()
    uid = os.geteuid()
    if uid == 0 or uid != args.reviewer_uid or os.getuid() != uid:
        return 1
    if not args.git.is_absolute() or not args.revkit.is_absolute():
        return 1
    try:
        home = Path(pwd.getpwuid(uid).pw_dir)
        if not home.is_absolute() or home.resolve(strict=True) != home:
            raise Refused("The review account must have a canonical home directory.")
        info = home.stat()
        if not home.is_dir() or info.st_uid != uid or info.st_mode & 0o077:
            raise Refused(
                "The review account must have an owner-private home directory."
            )
        comparison = receive_header(sys.stdin.buffer)
        if comparison is None:
            sys.stdout.buffer.write(
                json.dumps({"schema": SCHEMA, "reviewer_uid": uid}).encode("ascii")
            )
            sys.stdout.buffer.flush()
            return 0
        os.environ["HOME"] = str(home)
        os.environ["PATH"] = os.pathsep.join((str(args.git.parent), os.defpath))
        with tempfile.TemporaryDirectory(
            prefix=".revkit-handoff-", dir=home
        ) as workspace:
            repository = Path(workspace) / "repository"
            repository.mkdir(mode=0o700)
            with tempfile.TemporaryFile(dir=workspace) as pack:
                receive_pack(sys.stdin.buffer, pack)
                pack.seek(0)
                try:
                    _import_pack(repository, pack, args.git)
                except Refused:
                    advisory = Advisory(Outcome.REFUSED, {})
                except (OSError, subprocess.TimeoutExpired):
                    advisory = Advisory(Outcome.UNAVAILABLE, {})
                else:
                    advisory = run_review(
                        comparison,
                        repository,
                        revkit=args.revkit,
                        profile=args.profile,
                        timeout=args.timeout,
                    )
        _reply(sys.stdout.buffer, uid, comparison, advisory)
    except KeyboardInterrupt:
        return 130
    except (Refused, KeyError, OSError):
        return 1
    return 0


if __name__ == "__main__":
    stop_on_sigterm()
    sys.exit(main())
