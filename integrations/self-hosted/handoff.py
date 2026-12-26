"""Transfer a pinned comparison to a fixed, separately authorized review helper."""

from __future__ import annotations

import errno
import json
import os
import pwd
import selectors
import signal
import stat
import subprocess
import tempfile
import time
from collections.abc import Iterator
from pathlib import Path
from types import FrameType
from typing import BinaryIO

from intake import (
    Comparison,
    Refused,
    branch,
    commit_sha,
    decode,
    object_value,
    positive_id,
)
from worker import Advisory, Outcome

SCHEMA = 1
PROBE = {"schema": SCHEMA, "operation": "probe"}
MAX_HEADER_BYTES = 16 * 1024
MAX_PACK_BYTES = 64 * 1024 * 1024
MAX_REPLY_BYTES = 2 * 1024 * 1024
PACK_SECONDS = 90
HELPER_SECONDS = 1200
SUDO = Path("/usr/bin/sudo")


def stop_on_sigterm() -> None:
    """Unwind existing child-process and temporary-directory cleanup on service stop."""

    def interrupt(_signum: int, _frame: FrameType | None) -> None:
        # A supervisor and sudo may both forward the stop signal.
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, interrupt)


def read_comparison(value: object) -> Comparison:
    data = object_value(value)
    if data.keys() != set(Comparison._fields):
        raise Refused("Invalid handoff comparison fields.")
    return Comparison(
        positive_id(data["installation_id"]),
        positive_id(data["repository_id"]),
        positive_id(data["pr_number"]),
        branch(data["base_ref"]),
        commit_sha(data["base_sha"]),
        commit_sha(data["head_sha"]),
    )


def git_environment() -> dict[str, str]:
    return {
        "PATH": os.defpath,
        "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_ALLOW_PROTOCOL": "",
        "GIT_NO_LAZY_FETCH": "1",
    }


def _read_output(fd: int, limit: int, deadline: float) -> Iterator[bytes]:
    total = 0
    with selectors.DefaultSelector() as selector:
        selector.register(fd, selectors.EVENT_READ)
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not selector.select(remaining):
                raise TimeoutError
            chunk = os.read(fd, min(65536, limit + 1 - total))
            if not chunk:
                return
            total += len(chunk)
            if total > limit:
                raise Refused("Handoff subprocess output exceeds its size limit.")
            yield chunk


def _write_pack(
    repository: Path, comparison: Comparison, sink: BinaryIO, git: Path
) -> None:
    if not git.is_absolute():
        raise Refused("Configure an absolute Git executable for the handoff.")
    deadline = time.monotonic() + PACK_SECONDS
    with subprocess.Popen(
        [
            str(git),
            "--no-replace-objects",
            "pack-objects",
            "--quiet",
            "--stdout",
            "--revs",
        ],
        cwd=repository,
        env=git_environment(),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    ) as process:
        assert process.stdin is not None and process.stdout is not None
        try:
            with process.stdin as source:
                source.write(
                    f"{comparison.base_sha}\n{comparison.head_sha}\n".encode("ascii")
                )
            wrote_pack = False
            for chunk in _read_output(
                process.stdout.fileno(), MAX_PACK_BYTES, deadline
            ):
                sink.write(chunk)
                wrote_pack = True
            if (
                process.wait(timeout=max(0, deadline - time.monotonic())) != 0
                or not wrote_pack
            ):
                raise Refused("Git did not produce a pack for the pinned objects.")
        finally:
            if process.poll() is None:
                process.kill()


def write_request(
    stream: BinaryIO, comparison: Comparison, repository: Path, *, git: Path
) -> None:
    verified = read_comparison(comparison._asdict())
    header = json.dumps({"schema": SCHEMA, "comparison": verified._asdict()}).encode(
        "ascii"
    )
    if len(header) + 1 > MAX_HEADER_BYTES:
        raise Refused("The review handoff header exceeds its size limit.")
    stream.write(header + b"\n")
    _write_pack(repository, verified, stream, git)


def receive_header(stream: BinaryIO) -> Comparison | None:
    """Return None only for the credential-free, bodyless identity probe."""
    header = stream.readline(MAX_HEADER_BYTES + 1)
    if len(header) > MAX_HEADER_BYTES or not header.endswith(b"\n"):
        raise Refused("Invalid review handoff header framing.")
    envelope = decode(header)
    if type(envelope.get("schema")) is not int or envelope["schema"] != SCHEMA:
        raise Refused("Unsupported review handoff request.")
    if envelope == PROBE:
        if stream.read(1):
            raise Refused("The identity probe must not carry a body.")
        return None
    if envelope.keys() != {"schema", "comparison"}:
        raise Refused("Unsupported review handoff request.")
    return read_comparison(envelope["comparison"])


def receive_pack(stream: BinaryIO, sink: BinaryIO) -> None:
    total = 0
    while chunk := stream.read(min(65536, MAX_PACK_BYTES + 1 - total)):
        total += len(chunk)
        if total > MAX_PACK_BYTES:
            raise Refused("The Git object pack exceeds the handoff limit.")
        sink.write(chunk)
    if not total:
        raise Refused("A review handoff requires a Git object pack.")


def _trusted_helper(path: Path) -> Path:
    error_message = "Use the absolute, non-symlink path to the installed review helper."
    if not path.is_absolute():
        raise Refused(error_message)
    try:
        resolved = path.resolve(strict=True)
    except (RuntimeError, OSError) as error:
        # pathlib reports symlink loops differently before Python 3.13.
        if isinstance(error, OSError) and error.errno != errno.ELOOP:
            raise
        raise Refused(error_message) from None
    if resolved != path:
        raise Refused(error_message)
    for entry in (path, *path.parents):
        info = entry.stat()
        if info.st_uid != 0 or info.st_mode & 0o022 or os.access(entry, os.W_OK):
            raise Refused(
                "The installed review helper and its directories must be administrator-controlled."
            )
        if entry == path and (
            not stat.S_ISREG(info.st_mode) or not info.st_mode & 0o111
        ):
            raise Refused(
                "The installed review helper must be an executable regular file."
            )
    return path


def read_reply(data: bytes, comparison: Comparison, reviewer_uid: int) -> Advisory:
    if len(data) > MAX_REPLY_BYTES:
        raise Refused("The reviewer response exceeded its size limit.")
    reply = decode(data)
    if (
        reply.keys() != {"schema", "reviewer_uid", "comparison", "outcome", "report"}
        or type(reply["schema"]) is not int
        or reply["schema"] != SCHEMA
        or positive_id(reply["reviewer_uid"]) != reviewer_uid
        or read_comparison(reply["comparison"]) != comparison
    ):
        raise Refused(
            "The review helper did not confirm the expected account and comparison."
        )
    value = reply["outcome"]
    if not isinstance(value, str):
        raise Refused("The review helper returned an unknown outcome.")
    try:
        outcome = Outcome(value)
    except ValueError:
        raise Refused("The review helper returned an unknown outcome.") from None
    return Advisory(outcome, object_value(reply["report"]))


def _review_target(uid: int, helper: Path) -> Path:
    positive_id(uid)
    if os.geteuid() == 0 or uid == os.geteuid():
        raise Refused("Use different non-root controller and reviewer accounts.")
    try:
        pwd.getpwuid(uid)
    except (KeyError, OverflowError):
        raise Refused("The reviewer UID does not identify a local account.") from None
    return _trusted_helper(helper)


def _run_helper(
    request: BinaryIO | bytes, installed: Path, uid: int, *, seconds: int, limit: int
) -> bytes:
    deadline = time.monotonic() + seconds
    with subprocess.Popen(
        [str(SUDO), "-n", "-k", "-H", "-u", f"#{uid}", "--", str(installed)],
        cwd="/",
        env={"PATH": os.defpath, "LC_ALL": "C"},
        stdin=subprocess.PIPE if isinstance(request, bytes) else request,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    ) as process:
        assert process.stdout is not None
        try:
            if isinstance(request, bytes):
                assert process.stdin is not None
                with process.stdin as source:
                    source.write(request)
            reply = b"".join(_read_output(process.stdout.fileno(), limit, deadline))
            if process.wait(timeout=max(0, deadline - time.monotonic())) != 0:
                raise OSError("The sudo review helper refused or could not start.")
            return reply
        finally:
            if process.poll() is None:
                try:
                    process.terminate()
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                except KeyboardInterrupt:
                    process.kill()
                    process.wait()
                    raise


def probe_reviewer(helper: Path, uid: int) -> None:
    """Verify the exact sudo command and private reviewer login without a review."""
    installed = _review_target(uid, helper)
    request = json.dumps(PROBE).encode("ascii") + b"\n"
    reply = decode(_run_helper(request, installed, uid, seconds=10, limit=4096))
    if (
        reply.keys() != {"schema", "reviewer_uid"}
        or type(reply["schema"]) is not int
        or reply["schema"] != SCHEMA
        or positive_id(reply["reviewer_uid"]) != uid
    ):
        raise Refused("The sudo helper did not confirm the configured reviewer UID.")


def launch_review(
    comparison: Comparison,
    repository: Path,
    *,
    git: Path,
    helper: Path,
    reviewer_uid: int,
) -> Advisory:
    """Invoke only the fixed helper under a different non-root UID, with no caller secrets."""
    try:
        installed = _review_target(reviewer_uid, helper)
        with tempfile.TemporaryFile() as request:
            write_request(request, comparison, repository, git=git)
            request.seek(0)
            reply = _run_helper(
                request,
                installed,
                reviewer_uid,
                seconds=HELPER_SECONDS,
                limit=MAX_REPLY_BYTES,
            )
            return read_reply(reply, comparison, reviewer_uid)
    except Refused:
        return Advisory(Outcome.REFUSED, {})
    except (OSError, subprocess.TimeoutExpired):
        return Advisory(Outcome.UNAVAILABLE, {})
