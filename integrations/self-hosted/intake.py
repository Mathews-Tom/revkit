#!/usr/bin/env python3
"""Admit saved, signed GitHub PR deliveries to a private local queue."""

from __future__ import annotations

import argparse
import hashlib
import hmac
import json
import os
import re
import sqlite3
import stat
import sys
import tempfile
from collections.abc import Collection
from contextlib import closing
from pathlib import Path
from typing import Literal, NamedTuple, cast

MAX_PAYLOAD_BYTES = 256 * 1024
MAX_CONFIG_BYTES = 64 * 1024
PR_ACTIONS = frozenset({"opened", "reopened", "ready_for_review", "synchronize"})
SHA = re.compile(r"[0-9a-f]{40}")


class Refused(ValueError):
    """A safe diagnostic for invalid intake data or configuration."""


class Comparison(NamedTuple):
    installation_id: int
    repository_id: int
    pr_number: int
    base_ref: str
    base_sha: str
    head_sha: str


COLUMNS = ", ".join(Comparison._fields)
CREATE_QUEUE = f"""
CREATE TABLE IF NOT EXISTS comparisons (
    id INTEGER PRIMARY KEY,
    installation_id INTEGER NOT NULL,
    repository_id INTEGER NOT NULL,
    pr_number INTEGER NOT NULL,
    base_ref TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    head_sha TEXT NOT NULL,
    UNIQUE ({COLUMNS})
)
"""


CREATE_ATTEMPTS = """
CREATE TABLE IF NOT EXISTS review_attempts (
    comparison_id INTEGER PRIMARY KEY REFERENCES comparisons(id),
    state TEXT NOT NULL CHECK (state IN ('claimed', 'stale', 'publishing', 'published')),
    outcome TEXT CHECK (outcome IN ('clean', 'findings', 'incomplete', 'refused', 'unavailable'))
)
"""


def prepare_queue(queue: sqlite3.Connection) -> None:
    """Initialize or upgrade the queue inside the caller's writer transaction."""
    version = queue.execute("PRAGMA user_version").fetchone()[0]
    if version == 1:
        return
    if version != 0:
        raise Refused("Unsupported queue schema version.")
    queue.execute(CREATE_QUEUE)
    # Older receivers did not retain signed body digests. Do not treat an
    # unfamiliar body for a retained comparison as proof of a new delivery.
    queue.execute(
        "ALTER TABLE comparisons ADD COLUMN tracks_ready INTEGER NOT NULL DEFAULT 0"
    )
    queue.execute(CREATE_ATTEMPTS)
    queue.execute("""
        CREATE TABLE IF NOT EXISTS ready_deliveries (
            id INTEGER PRIMARY KEY,
            comparison_id INTEGER NOT NULL REFERENCES comparisons(id),
            digest BLOB NOT NULL UNIQUE
        )
        """)
    queue.execute(
        "CREATE INDEX IF NOT EXISTS ready_deliveries_by_comparison "
        "ON ready_deliveries (comparison_id)"
    )
    queue.execute("PRAGMA user_version = 1")


def requeue_unreviewed_stale(
    queue: sqlite3.Connection, comparison_id: int, *, after_ready: int
) -> bool:
    return (
        queue.execute(
            "DELETE FROM review_attempts WHERE comparison_id = ? "
            "AND state = 'stale' AND outcome IS NULL "
            "AND EXISTS (SELECT 1 FROM ready_deliveries WHERE comparison_id = ? AND id > ?)",
            (comparison_id, comparison_id, after_ready),
        ).rowcount
        == 1
    )


def read_file(path: Path, limit: int, *, private: bool = False) -> bytes:
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode):
            raise Refused("Intake inputs must be regular files, not links or devices.")
        if private and (info.st_uid != os.geteuid() or info.st_mode & 0o077):
            raise Refused("The webhook secret must be an owner-only file.")
        raw = stream.read(limit + 1)
    if len(raw) > limit:
        raise Refused("An intake input exceeded its size limit.")
    return raw


def object_value(value: object) -> dict[str, object]:
    if not isinstance(value, dict):
        raise Refused("Expected a JSON object in the intake input.")
    return cast("dict[str, object]", value)


def decode(raw: bytes) -> dict[str, object]:
    try:
        value: object = json.loads(raw)
    except (ValueError, RecursionError):
        raise Refused("Invalid intake JSON.") from None
    return object_value(value)


def positive_id(value: object) -> int:
    if type(value) is not int or not 0 < value < 2**63:
        raise Refused("Expected a positive GitHub identifier.")
    return value


def branch(value: object) -> str:
    if (
        not isinstance(value, str)
        or not value
        or len(value) > 1024
        or any(c <= " " or c == "\x7f" for c in value)
    ):
        raise Refused("Expected an exact base branch name.")
    try:
        value.encode("utf-8")
    except UnicodeEncodeError:
        raise Refused("Expected a UTF-8 base branch name.") from None
    return value


def commit_sha(value: object) -> str:
    if not isinstance(value, str) or not SHA.fullmatch(value) or value == "0" * 40:
        raise Refused("Expected an exact, nonzero GitHub commit SHA.")
    return value


def load_allowlist(path: Path) -> dict[tuple[int, int], set[str]]:
    root = decode(read_file(path, MAX_CONFIG_BYTES))
    entries = root.get("repositories")
    if root.keys() != {"repositories"} or not isinstance(entries, list) or not entries:
        raise Refused(
            "Configure at least one installation, repository and base branch."
        )
    allowed: dict[tuple[int, int], set[str]] = {}
    for item in entries:
        entry = object_value(item)
        if entry.keys() != {"installation_id", "repository_id", "base_ref"}:
            raise Refused("Invalid repository allowlist fields.")
        key = (
            positive_id(entry["installation_id"]),
            positive_id(entry["repository_id"]),
        )
        base = branch(entry["base_ref"])
        branches = allowed.setdefault(key, set())
        if base in branches:
            raise Refused("Duplicate repository allowlist entry.")
        branches.add(base)
    return allowed


def admit(
    event: dict[str, object], allowed: dict[tuple[int, int], set[str]]
) -> Comparison | None:
    action = event.get("action")
    if not isinstance(action, str):
        raise Refused("Expected a pull request action.")
    if action not in PR_ACTIONS:
        return None
    installation = positive_id(object_value(event.get("installation")).get("id"))
    repository = positive_id(object_value(event.get("repository")).get("id"))
    branches = allowed.get((installation, repository))
    if not branches:
        return None
    return pull_comparison(
        object_value(event.get("pull_request")),
        installation=installation,
        repository=repository,
        number=positive_id(event.get("number")),
        branches=branches,
    )


def pull_comparison(
    pull: dict[str, object],
    *,
    installation: int,
    repository: int,
    number: int,
    branches: Collection[str],
) -> Comparison | None:
    if positive_id(pull.get("number")) != number:
        raise Refused("Expected and observed PR numbers disagree.")
    state, draft = pull.get("state"), pull.get("draft")
    if state not in ("open", "closed") or type(draft) is not bool:
        raise Refused("Expected the pull request state and draft flag.")
    if state != "open" or draft:
        return None
    base, head = object_value(pull.get("base")), object_value(pull.get("head"))
    base_ref = branch(base.get("ref"))
    if base_ref not in branches:
        return None
    if positive_id(object_value(base.get("repo")).get("id")) != repository:
        return None
    head_repo = head.get("repo")
    if (
        head_repo is None
        or positive_id(object_value(head_repo).get("id")) != repository
    ):
        return None
    return Comparison(
        installation,
        repository,
        number,
        base_ref,
        commit_sha(base.get("sha")),
        commit_sha(head.get("sha")),
    )


def queue_path(directory: Path) -> Path:
    info = directory.lstat()
    if (
        not stat.S_ISDIR(info.st_mode)
        or info.st_uid != os.geteuid()
        or info.st_mode & 0o077
    ):
        raise Refused("Use a private state directory owned by the current user.")
    return directory / "queue.sqlite3"


def open_queue(
    path: Path, *, mode: Literal["ro", "rw", "rwc"], timeout: float = 5.0
) -> sqlite3.Connection:
    # Closing a separate descriptor on an existing queue can drop SQLite's POSIX locks.
    try:
        info = path.lstat()
    except FileNotFoundError:
        if mode != "rwc":
            raise
        fd, new = tempfile.mkstemp(prefix=".queue-", dir=path.parent)
        try:
            os.close(fd)
            try:
                # Publish the private inode only after its raw descriptor is closed.
                os.link(new, path)
            except FileExistsError:
                pass  # Another initializer won; validate its file below.
        finally:
            os.unlink(new)
        info = path.lstat()
    if (
        not stat.S_ISREG(info.st_mode)
        or info.st_uid != os.geteuid()
        or info.st_mode & 0o077
    ):
        raise Refused("The intake queue must be an owner-only regular file.")
    uri_mode = "ro" if mode == "ro" else "rw"
    return sqlite3.connect(
        f"{path.absolute().as_uri()}?mode={uri_mode}", uri=True, timeout=timeout
    )


def enqueue(
    directory: Path,
    comparison: Comparison,
    *,
    ready_delivery: bytes | None = None,
    timeout: float = 5.0,
) -> bool:
    # Only the authenticated ready-for-review body can requeue an unreviewed attempt.
    digest = (
        hashlib.sha256(ready_delivery).digest() if ready_delivery is not None else None
    )
    with (
        closing(
            open_queue(queue_path(directory), mode="rwc", timeout=timeout)
        ) as connection,
        connection,
    ):
        connection.execute("BEGIN IMMEDIATE")
        prepare_queue(connection)
        result = connection.execute(
            f"INSERT INTO comparisons ({COLUMNS}, tracks_ready) "
            "VALUES (?, ?, ?, ?, ?, ?, 1) "
            f"ON CONFLICT ({COLUMNS}) DO NOTHING",
            comparison,
        )
        inserted = result.rowcount == 1
        if digest is None:
            return inserted
        ready = connection.execute(
            "INSERT INTO ready_deliveries (comparison_id, digest) "
            f"SELECT id, ? FROM comparisons WHERE ({COLUMNS}) = (?, ?, ?, ?, ?, ?) "
            "AND tracks_ready = 1 ON CONFLICT (digest) DO NOTHING",
            (digest, *comparison),
        )
        if inserted or ready.rowcount != 1:
            return inserted
        comparison_id = connection.execute(
            "SELECT comparison_id FROM ready_deliveries WHERE id = ?",
            (ready.lastrowid,),
        ).fetchone()[0]
        return requeue_unreviewed_stale(connection, comparison_id, after_ready=0)


def list_queue(directory: Path) -> None:
    path = queue_path(directory)
    try:
        queue = open_queue(path, mode="ro")
    except FileNotFoundError:
        return
    with closing(queue):
        for row in queue.execute(f"SELECT {COLUMNS} FROM comparisons ORDER BY id"):
            print(json.dumps(Comparison(*row)._asdict()))


def read_webhook_secret(path: Path) -> bytes:
    secret = read_file(path, 4096, private=True).removesuffix(b"\n")
    if len(secret) < 32:
        raise Refused("Use a webhook secret of at least 32 bytes.")
    return secret


def verify_signature(secret: bytes, body: bytes, signature: bytes) -> None:
    expected = b"sha256=" + hmac.digest(secret, body, "sha256").hex().encode("ascii")
    if not hmac.compare_digest(signature, expected):
        raise Refused("Webhook signature did not verify.")


def ingest(args: argparse.Namespace) -> str:
    body = read_file(args.delivery, MAX_PAYLOAD_BYTES)
    signature = read_file(args.signature_file, 128).removesuffix(b"\n")
    verify_signature(read_webhook_secret(args.secret_file), body, signature)
    event = decode(body)
    comparison = admit(event, load_allowlist(args.config))
    if comparison is None:
        return "ignored"
    ready = body if event["action"] == "ready_for_review" else None
    return (
        "queued"
        if enqueue(args.state_dir, comparison, ready_delivery=ready)
        else "duplicate"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    delivery = commands.add_parser("ingest", help="Admit a saved pull_request delivery")
    delivery.add_argument(
        "delivery", type=Path, help="File with the original request bytes"
    )
    delivery.add_argument(
        "--signature-file",
        required=True,
        type=Path,
        help="File with X-Hub-Signature-256",
    )
    delivery.add_argument(
        "--secret-file", required=True, type=Path, help="Owner-only webhook secret file"
    )
    delivery.add_argument(
        "--config",
        required=True,
        type=Path,
        help="JSON repositories allowlist with installation_id, repository_id and base_ref",
    )
    delivery.add_argument(
        "--state-dir", required=True, type=Path, help="Existing owner-private directory"
    )
    queue = commands.add_parser(
        "list", help="Print queued comparisons as newline-delimited JSON"
    )
    queue.add_argument("--state-dir", required=True, type=Path)
    args = parser.parse_args()
    try:
        if args.command == "ingest":
            print(ingest(args))
        else:
            list_queue(args.state_dir)
    except Refused as error:
        print(f"RevKit intake refused: {error}", file=sys.stderr)
        return 1
    except (OSError, sqlite3.Error):
        print("RevKit intake could not read its input files or queue.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
