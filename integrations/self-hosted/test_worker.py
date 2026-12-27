from __future__ import annotations

import json
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Event
from typing import Any

from intake import Comparison, enqueue
from worker import Advisory, CurrentPull, Outcome, StaleComparison, run_one, status

JOB = Comparison(111, 222, 7, "main", "a" * 40, "b" * 40)


def current_pull(comparison: Comparison) -> dict[str, Any]:
    return {
        "number": comparison.pr_number,
        "state": "open",
        "draft": False,
        "base": {
            "ref": comparison.base_ref,
            "sha": comparison.base_sha,
            "repo": {"id": comparison.repository_id},
        },
        "head": {"sha": comparison.head_sha, "repo": {"id": comparison.repository_id}},
    }


class WorkerTest(unittest.TestCase):
    def setUp(self) -> None:
        self.directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.allowlist = self.directory / "config.json"
        self.set_base(JOB.base_ref)
        self.assertTrue(enqueue(self.directory, JOB))
        self.events: list[str] = []

    def set_base(self, base: str) -> None:
        self.allowlist.write_text(
            json.dumps(
                {
                    "repositories": [
                        {"installation_id": 111, "repository_id": 222, "base_ref": base}
                    ]
                }
            ),
            encoding="utf-8",
        )

    def read(self, comparison: Comparison) -> CurrentPull:
        self.events.append("read")
        return CurrentPull(comparison.installation_id, current_pull(comparison))

    def review(self, comparison: Comparison) -> Advisory:
        self.events.append("review")
        return Advisory(Outcome.INCOMPLETE, {"head": comparison.head_sha})

    def publish(self, comparison: Comparison, result: Advisory) -> None:
        self.events.append("publish")
        self.assertEqual((comparison, result.outcome), (JOB, Outcome.INCOMPLETE))

    def consume(self) -> str | None:
        return run_one(
            self.directory,
            self.allowlist,
            read_pull=self.read,
            review=self.review,
            publish=self.publish,
        )

    def attempt(self) -> tuple[object, object]:
        record = next(status(self.directory))
        return record["state"], record["outcome"]

    def test_current_review_publishes_incomplete_as_incomplete_only_once(self) -> None:
        self.assertEqual(self.attempt(), ("queued", None))
        self.assertEqual(self.consume(), "published")
        self.assertEqual(self.events, ["read", "review", "read", "publish"])
        self.assertEqual(self.attempt(), ("published", "incomplete"))
        self.assertIsNone(self.consume())
        self.assertEqual(self.events.count("review"), 1)
        self.assertEqual(self.events.count("publish"), 1)

    def test_stale_base_draft_and_fork_never_reach_the_reviewer(self) -> None:
        for reason in ("base", "draft", "fork", "installation"):
            with self.subTest(reason=reason):
                work = self.directory / reason
                work.mkdir(mode=0o700)
                enqueue(work, JOB)
                self.events.clear()

                def read(comparison: Comparison) -> CurrentPull:
                    snapshot = self.read(comparison)
                    if reason == "base":
                        snapshot.document["base"] = {
                            "sha": "c" * 40,
                            "ref": "main",
                            "repo": {"id": JOB.repository_id},
                        }
                    elif reason == "draft":
                        snapshot.document["draft"] = True
                    elif reason == "fork":
                        snapshot.document["head"] = {
                            "sha": JOB.head_sha,
                            "repo": {"id": 333},
                        }
                    else:
                        return snapshot._replace(installation_id=999)
                    return snapshot

                self.assertEqual(
                    run_one(
                        work,
                        self.allowlist,
                        read_pull=read,
                        review=self.review,
                        publish=self.publish,
                    ),
                    "stale",
                )
                self.assertEqual(self.events, ["read"])
                self.assertEqual(next(status(work))["state"], "stale")

    def test_moved_head_or_revoked_scope_suppresses_publication(self) -> None:
        for revoked in (False, True):
            with self.subTest(revoked=revoked):
                work = self.directory / str(revoked)
                work.mkdir(mode=0o700)
                enqueue(work, JOB)
                self.events.clear()

                def read(comparison: Comparison) -> CurrentPull:
                    self.events.append("read")
                    observed = (
                        comparison
                        if "review" not in self.events
                        else comparison._replace(head_sha="d" * 40)
                    )
                    return CurrentPull(observed.installation_id, current_pull(observed))

                def review(comparison: Comparison) -> Advisory:
                    if revoked:
                        self.set_base("other")
                    return self.review(comparison)

                self.assertEqual(
                    run_one(
                        work,
                        self.allowlist,
                        read_pull=read,
                        review=review,
                        publish=self.publish,
                    ),
                    "stale",
                )
                self.assertEqual(
                    self.events,
                    ["read", "review"] if revoked else ["read", "review", "read"],
                )
                record = next(status(work))
                self.assertEqual(
                    (record["state"], record["outcome"]), ("stale", "incomplete")
                )

    def test_publish_preflight_can_refuse_a_stale_comparison(self) -> None:
        def publish(comparison: Comparison, result: Advisory) -> None:
            self.assertEqual(self.attempt(), ("publishing", "incomplete"))
            raise StaleComparison("PR moved before the check write.")

        self.assertEqual(
            run_one(
                self.directory,
                self.allowlist,
                read_pull=self.read,
                review=self.review,
                publish=publish,
            ),
            "stale",
        )
        self.assertEqual(self.attempt(), ("stale", "incomplete"))
        self.assertFalse(
            enqueue(self.directory, JOB, ready_delivery=b"new ready event")
        )
        self.assertIsNone(self.consume())

    def test_interrupted_attempts_are_not_replayed(self) -> None:
        for phase in ("review", "publish"):
            with self.subTest(phase=phase):
                work = self.directory / phase
                work.mkdir(mode=0o700)
                enqueue(work, JOB)
                self.events.clear()

                def review(comparison: Comparison) -> Advisory:
                    result = self.review(comparison)
                    self.assertEqual(next(status(work))["state"], "claimed")
                    if phase == "review":
                        raise InterruptedError("review interrupted")
                    return result

                def publish(comparison: Comparison, result: Advisory) -> None:
                    self.assertEqual(next(status(work))["state"], "publishing")
                    self.publish(comparison, result)
                    raise InterruptedError("publication interrupted")

                with self.assertRaisesRegex(InterruptedError, "interrupted"):
                    run_one(
                        work,
                        self.allowlist,
                        read_pull=self.read,
                        review=review,
                        publish=publish,
                    )
                self.assertFalse(enqueue(work, JOB, ready_delivery=b"new ready event"))
                self.assertIsNone(
                    run_one(
                        work,
                        self.allowlist,
                        read_pull=self.read,
                        review=self.review,
                        publish=self.publish,
                    )
                )
                self.assertEqual(self.events.count("review"), 1)
                self.assertEqual(self.events.count("publish"), int(phase == "publish"))
                expected = "claimed" if phase == "review" else "publishing"
                self.assertEqual(next(status(work))["state"], expected)

    def test_competing_workers_cannot_both_attempt_one_comparison(self) -> None:
        entered, release = Event(), Event()

        def review(comparison: Comparison) -> Advisory:
            entered.set()
            if not release.wait(5):
                raise TimeoutError("test did not release the reviewer")
            return self.review(comparison)

        with ThreadPoolExecutor(max_workers=1) as pool:
            future = pool.submit(
                run_one,
                self.directory,
                self.allowlist,
                read_pull=self.read,
                review=review,
                publish=self.publish,
            )
            try:
                self.assertTrue(entered.wait(5))
                self.assertIsNone(self.consume())
            finally:
                release.set()
            self.assertEqual(future.result(timeout=5), "published")
        self.assertEqual(self.events.count("review"), 1)
        self.assertEqual(self.events.count("publish"), 1)


if __name__ == "__main__":
    unittest.main()
