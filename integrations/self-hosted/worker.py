#!/usr/bin/env python3
"""Coordinate one advisory review without silently repeating side effects."""

from __future__ import annotations

import argparse
import json
import sqlite3
import sys
from collections.abc import Callable, Iterator
from contextlib import closing
from enum import StrEnum
from pathlib import Path
from typing import Literal, NamedTuple

from intake import (
    COLUMNS,
    CREATE_ATTEMPTS,
    CREATE_QUEUE,
    Comparison,
    Refused,
    create_ready_deliveries,
    load_allowlist,
    open_queue,
    pull_comparison,
    queue_path,
    requeue_unreviewed_stale,
)


class Outcome(StrEnum):
    CLEAN = "clean"
    FINDINGS = "findings"
    INCOMPLETE = "incomplete"
    REFUSED = "refused"
    UNAVAILABLE = "unavailable"


class Advisory(NamedTuple):
    outcome: Outcome
    report: dict[str, object]


class CurrentPull(NamedTuple):
    """PR metadata read with a fresh token for the verified App installation."""

    installation_id: int
    document: dict[str, object]


class Claim(NamedTuple):
    id: int
    comparison: Comparison
    ready_id: int


class StaleComparison(Refused):
    """The connector detected drift before performing its side effect."""


def _claim(path: Path) -> Claim | None:
    try:
        queue = open_queue(path, mode="rw")
    except FileNotFoundError:
        return None
    with closing(queue), queue:
        queue.execute("BEGIN IMMEDIATE")
        # Intake can create the file before committing its first comparison.
        queue.execute(CREATE_QUEUE)
        queue.execute(CREATE_ATTEMPTS)
        create_ready_deliveries(queue)
        row = queue.execute(
            f"SELECT id, {COLUMNS}, COALESCE("
            "(SELECT MAX(id) FROM ready_deliveries WHERE comparison_id = comparisons.id), 0) "
            "FROM comparisons "
            "WHERE NOT EXISTS (SELECT 1 FROM review_attempts WHERE comparison_id = comparisons.id) "
            "ORDER BY id LIMIT 1"
        ).fetchone()
        if row is None:
            return None
        identifier, *fields, ready_id = row
        queue.execute(
            "INSERT INTO review_attempts (comparison_id, state) VALUES (?, 'claimed')",
            (identifier,),
        )
        return Claim(identifier, Comparison(*fields), ready_id)


def _transition(
    path: Path,
    claim: Claim,
    *,
    previous: Literal["claimed", "publishing"],
    state: Literal["stale", "publishing", "published"],
    outcome: Outcome | None = None,
) -> None:
    with closing(open_queue(path, mode="rw")) as queue, queue:
        result = queue.execute(
            "UPDATE review_attempts SET state = ?, outcome = ? "
            "WHERE comparison_id = ? AND state = ?",
            (state, outcome, claim.id, previous),
        )
        if result.rowcount != 1:
            raise Refused("The review attempt is no longer in its expected state.")
        if state == "stale" and outcome is None:
            # A ready delivery may have arrived while GitHub's stale snapshot was in flight.
            requeue_unreviewed_stale(queue, claim.id, after_ready=claim.ready_id)


def comparison_current(
    comparison: Comparison,
    allowlist: Path,
    read_pull: Callable[[Comparison], CurrentPull | None],
) -> bool:
    branches = load_allowlist(allowlist).get(
        (comparison.installation_id, comparison.repository_id)
    )
    if not branches or comparison.base_ref not in branches:
        return False
    pull = read_pull(comparison)
    return pull is not None and comparison_matches_pull(comparison, allowlist, pull)


def comparison_matches_pull(
    comparison: Comparison, allowlist: Path, pull: CurrentPull
) -> bool:
    # Use current policy, not the snapshot taken before the GitHub request.
    if pull.installation_id != comparison.installation_id:
        return False
    branches = load_allowlist(allowlist).get(
        (comparison.installation_id, comparison.repository_id)
    )
    return (
        branches is not None
        and pull_comparison(
            pull.document,
            installation=pull.installation_id,
            repository=comparison.repository_id,
            number=comparison.pr_number,
            branches=branches,
        )
        == comparison
    )


def run_one(
    directory: Path,
    allowlist: Path,
    *,
    read_pull: Callable[[Comparison], CurrentPull | None],
    review: Callable[[Comparison], Advisory],
    publish: Callable[[Comparison, Advisory], None],
) -> Literal["stale", "published"] | None:
    """Claim one job; connectors bind GitHub access, RevKit, and publication.

    An exception leaves the persisted attempt in its last recorded state.
    An attempt left in 'publishing' has no confirmed GitHub outcome: it may
    have stopped before the request or after GitHub accepted it. A restart
    retries neither 'claimed' nor 'publishing' attempts.
    """
    path = queue_path(directory)
    claim = _claim(path)
    if claim is None:
        return None
    comparison = claim.comparison
    try:
        if not comparison_current(comparison, allowlist, read_pull):
            raise StaleComparison("PR became stale before review.")
        result = review(comparison)
    except StaleComparison:
        _transition(path, claim, previous="claimed", state="stale")
        return "stale"
    if not comparison_current(comparison, allowlist, read_pull):
        _transition(
            path, claim, previous="claimed", state="stale", outcome=result.outcome
        )
        return "stale"
    _transition(
        path, claim, previous="claimed", state="publishing", outcome=result.outcome
    )
    try:
        publish(comparison, result)
    except StaleComparison:
        _transition(
            path, claim, previous="publishing", state="stale", outcome=result.outcome
        )
        return "stale"
    _transition(
        path, claim, previous="publishing", state="published", outcome=result.outcome
    )
    return "published"


def status(directory: Path) -> Iterator[dict[str, object]]:
    try:
        queue = open_queue(queue_path(directory), mode="ro")
    except FileNotFoundError:
        return
    with closing(queue):
        tables = {
            row[0]
            for row in queue.execute(
                "SELECT name FROM sqlite_master WHERE type = 'table'"
            )
        }
        if "comparisons" not in tables:
            return
        attempted = "review_attempts" in tables
        queue.row_factory = sqlite3.Row
        query = (
            f"SELECT {COLUMNS}, COALESCE(state, 'queued') AS state, outcome FROM comparisons "
            "LEFT JOIN review_attempts ON comparison_id = comparisons.id ORDER BY comparisons.id"
            if attempted
            else f"SELECT {COLUMNS}, 'queued' AS state, NULL AS outcome FROM comparisons ORDER BY id"
        )
        for row in queue.execute(query):
            yield dict(row)


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Inspect the local advisory review queue",
        epilog="A 'publishing' attempt has no confirmed GitHub outcome. Inspect the "
        "comparison's Check on GitHub before taking manual action; the worker does not retry it.",
    )
    parser.add_argument("--state-dir", required=True, type=Path)
    args = parser.parse_args()
    try:
        for record in status(args.state_dir):
            print(json.dumps(record))
    except Refused as error:
        print(f"RevKit worker refused: {error}", file=sys.stderr)
        return 1
    except (OSError, sqlite3.Error):
        print("RevKit worker could not read its queue.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
