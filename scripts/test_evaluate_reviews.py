from __future__ import annotations

import hashlib
import json
import shutil
import tempfile
import unittest
from pathlib import Path
from typing import Any

from evaluate_reviews import Invalid, evaluate

FIXTURE = Path(__file__).with_name("p10-fixture")
PAIR = "published_vs_direct"


def load(path: Path) -> Any:
    return json.loads(path.read_bytes())


def run(path: Path) -> Any:
    return evaluate(
        path / "study.json", path / "captures.json", path / "adjudication.json"
    )


class SyntheticPairTests(unittest.TestCase):
    def test_original_and_correction_arithmetic(self) -> None:
        result = run(FIXTURE)
        original, corrected, display, _ = result["revisions"]
        comparison = result["cohorts"]["development"]["pairs"][PAIR]
        published, direct = comparison["published"], comparison["direct"]

        # Before looking at the report: f1 + f2 = one material root, f3 = one
        # nonmaterial root, and the correction contributes one disproved root.
        self.assertEqual(
            (
                comparison["matched"],
                published["raw_findings"],
                published["distinct_claimed_roots"],
            ),
            (2, 4, 3),
        )
        self.assertEqual(published["precision_lower"]["rate"], 1 / 3)
        self.assertEqual(published["precision_upper"]["rate"], 1 / 3)
        self.assertEqual(direct["precision_lower"]["rate"], 1 / 4)
        self.assertEqual(direct["precision_upper"]["rate"], 3 / 4)
        self.assertEqual(
            published["labels"],
            {
                "blocking": 0,
                "material": 1,
                "nonmaterial": 1,
                "disproved": 1,
                "declined": 0,
                "unresolved": 0,
            },
        )
        self.assertEqual(
            direct["labels"],
            {
                "blocking": 1,
                "material": 0,
                "nonmaterial": 0,
                "disproved": 1,
                "declined": 1,
                "unresolved": 1,
            },
        )
        self.assertEqual(
            original["pairs"][PAIR]["published"]["blocking_missed"], ["negative-total"]
        )
        self.assertEqual(
            original["pairs"][PAIR]["direct"]["material_missed"], ["rounding"]
        )
        self.assertEqual(
            (comparison["left_only_material"], comparison["right_only_material"]),
            (1, 1),
        )
        self.assertEqual(published["known_union_material_recall"]["rate"], 1 / 2)
        self.assertEqual(published["exact_incumbent_material_recall"]["rate"], 0)
        self.assertEqual(direct["known_union_material_recall"]["rate"], 1 / 2)
        self.assertEqual(direct["exact_incumbent_material_recall"]["rate"], 1)
        self.assertEqual(published["corrected_recurrence"]["rate"], 1)
        self.assertEqual(direct["corrected_recurrence"]["rate"], 0)
        self.assertEqual(
            corrected["pairs"][PAIR]["published"]["recurred_after_correction"],
            ["rounding"],
        )
        for name in (
            "known_union_material_recall",
            "known_union_blocking_recall",
            "exact_incumbent_material_recall",
        ):
            self.assertEqual(
                corrected["pairs"][PAIR]["published"][name],
                {"numerator": 0, "denominator": 0, "rate": None, "missed": 0},
            )
        # Same ID, but this is an unrelated held-out material root, not a recurrence.
        self.assertEqual(
            display["pairs"][PAIR]["direct"]["material_found"], ["rounding"]
        )
        self.assertEqual(display["incumbent_status"], "drifted")
        holdout = result["cohorts"]["holdout"]["pairs"][PAIR]
        self.assertEqual((holdout["scheduled"], holdout["matched"]), (2, 1))
        self.assertEqual(holdout["direct"]["known_union_material_recall"]["rate"], 1)
        self.assertIsNone(holdout["direct"]["exact_incumbent_material_recall"]["rate"])

    def test_partial_refused_missing_and_retry_are_not_matched(self) -> None:
        result = run(FIXTURE)
        original, corrected, _, queue = result["revisions"]
        partial = original["attempts"][2]
        self.assertEqual(partial["identified_blocking_roots"], ["negative-total"])
        self.assertEqual(
            (partial["outcome"], partial["settled"], partial["selected"]),
            ("incomplete", 1, 2),
        )
        dev = result["cohorts"]["development"]
        self.assertEqual(dev["pairs"]["candidate_vs_published"]["matched"], 0)
        self.assertEqual(
            dev["first_attempts"]["candidate"]["completion_of_admitted"]["rate"], 0
        )
        self.assertEqual(corrected["not_scheduled"], ["candidate"])
        self.assertEqual(queue["missing_first_captures"], ["direct"])
        self.assertEqual(queue["incumbent_status"], "absent")
        refused, drifted, retry, unavailable = queue["attempts"]
        self.assertEqual(
            (refused["outcome"], refused["admitted"], refused["drifted"]),
            ("refused", False, False),
        )
        self.assertEqual(drifted["mismatches"], ["head"])
        self.assertEqual(retry["identified_material_roots"], ["repeat-append"])
        self.assertEqual(
            (retry["outcome"], retry["retry"], retry["attempt"]), ("complete", True, 2)
        )
        self.assertEqual(
            (unavailable["outcome"], unavailable["admitted"]), ("unavailable", None)
        )
        first = result["cohorts"]["holdout"]["first_attempts"]
        self.assertEqual(
            first["direct"]["admission"],
            {
                "numerator": 1,
                "denominator": 2,
                "rate": 0.5,
                "not_admitted": 0,
                "unknown": 1,
            },
        )
        self.assertEqual(first["published"]["admission"]["not_admitted"], 1)
        self.assertEqual(first["published"]["outcomes"]["complete"], 1)
        self.assertEqual(first["candidate"]["drifted"], 1)

    def test_coverage_time_and_usage_denominators(self) -> None:
        dev = run(FIXTURE)["cohorts"]["development"]["first_attempts"]
        published = dev["published"]
        direct = dev["direct"]
        self.assertEqual(published["coverage"]["settled"], 4)
        self.assertEqual(published["coverage"]["selected_with_coverage"], 4)
        self.assertEqual(
            direct["coverage"],
            {
                "settled": None,
                "selected_with_coverage": None,
                "selected_in_captures": 4,
                "known": 0,
                "unknown": 2,
            },
        )
        self.assertEqual(
            published["observations"]["elapsed_ms"],
            {"total": 3300, "known": 2, "unknown": 0},
        )
        self.assertEqual(
            direct["observations"]["first_useful_ms"],
            {"total": 1900, "known": 1, "unknown": 1},
        )
        self.assertEqual(
            published["observations"]["usage.totalTokens"],
            {"total": 1900, "known": 2, "unknown": 0},
        )
        self.assertEqual(
            published["observations"]["usage.input"],
            {"total": 1500, "known": 2, "unknown": 0},
        )
        self.assertEqual(
            direct["observations"]["usage.totalTokens"],
            {"total": 500, "known": 1, "unknown": 1},
        )
        self.assertEqual(
            direct["observations"]["estimate_usd"],
            {"total": None, "known": 0, "unknown": 2},
        )
        self.assertEqual(
            direct["observations"]["charge_usd"], {"total": 0, "known": 1, "unknown": 1}
        )
        self.assertAlmostEqual(
            published["observations"]["estimate_usd"]["total"], 0.022
        )
        self.assertIsNone(published["observations"]["charge_usd"]["total"])


class CaptureContractTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "study"
        shutil.copytree(FIXTURE, self.path)
        self.capture_file = self.path / "captures.json"
        self.labels_file = self.path / "adjudication.json"
        self.captures = load(self.capture_file)
        self.labels = load(self.labels_file)

    def resave(self, study: dict[str, Any] | None = None) -> None:
        if study is not None:
            frozen = json.dumps(study).encode()
            (self.path / "study.json").write_bytes(frozen)
            self.captures["study_sha256"] = hashlib.sha256(frozen).hexdigest()
            self.labels["study_sha256"] = self.captures["study_sha256"]
        raw = json.dumps(self.captures).encode()
        self.capture_file.write_bytes(raw)
        self.labels["captures_sha256"] = hashlib.sha256(raw).hexdigest()
        self.labels_file.write_text(json.dumps(self.labels), encoding="utf-8")

    def test_changed_raw_output_cannot_be_rescored(self) -> None:
        output = self.path / self.captures["attempts"][0]["output"]["file"]
        output.write_bytes(output.read_bytes() + b"\n")
        with self.assertRaisesRegex(Invalid, "frozen output digest mismatch"):
            run(self.path)

    def test_adjudication_does_not_follow_changed_capture(self) -> None:
        self.capture_file.write_bytes(self.capture_file.read_bytes() + b"\n")
        with self.assertRaisesRegex(
            Invalid, "adjudication does not bind the frozen capture"
        ):
            run(self.path)

    def test_frozen_plan_cannot_be_changed_after_capture(self) -> None:
        study = self.path / "study.json"
        study.write_bytes(study.read_bytes() + b"\n")
        with self.assertRaisesRegex(Invalid, "does not bind the frozen study"):
            run(self.path)

    def test_route_drift_unknown_model_and_reused_sessions_are_not_matched(
        self,
    ) -> None:
        partner = self.captures["attempts"][1]
        orig = self.captures["attempts"][0]
        for changes, expected in (
            ({"account_route": "other"}, "account_route"),
            ({"effort": "low"}, "effort"),
            ({"observed_model": None}, "observed_model_unknown"),
        ):
            with self.subTest(expected=expected):
                partner["route"] = {**orig["route"], **changes}
                self.resave()
                row = run(self.path)["revisions"][0]
                self.assertFalse(row["pairs"][PAIR]["matched"])
                self.assertEqual(row["attempts"][1]["mismatches"], [expected])
        partner["route"] = orig["route"]
        partner["session"] = orig["session"]
        self.resave()
        row = run(self.path)["revisions"][0]
        self.assertFalse(row["pairs"][PAIR]["matched"])
        self.assertEqual(
            [item["mismatches"] for item in row["attempts"][:2]],
            [["reused_session"], ["reused_session"]],
        )

    def test_range_study_requires_both_base_commits(self) -> None:
        for mode in ("merge-base", "exact-base"):
            for missing in ("requested_base", "resolved_base"):
                with self.subTest(mode=mode, missing=missing):
                    study = load(FIXTURE / "study.json")
                    inputs = study["cases"][0]["original"]["inputs"]
                    inputs.update(mode=mode, **{missing: None})
                    self.resave(study)
                    with self.assertRaisesRegex(
                        Invalid, f"range study must pin {missing}"
                    ):
                        run(self.path)

    def test_unknown_capture_base_is_retained_but_not_matched(self) -> None:
        published = self.captures["attempts"][0]
        published["inputs"]["resolved_base"] = None
        labels = self.labels["revisions"][0]
        labels["claims"] = [
            claim
            for claim in labels["claims"]
            if (claim["arm"], claim["attempt"])
            != (published["arm"], published["attempt"])
        ]
        self.resave()
        row = run(self.path)["revisions"][0]
        self.assertFalse(row["pairs"][PAIR]["matched"])
        attempt = row["attempts"][0]
        self.assertEqual(attempt["mismatches"], ["resolved_base"])
        self.assertEqual(attempt["finding_ids"], published["findings"])

    def test_root_commit_study_can_match_without_a_base(self) -> None:
        study = load(self.path / "study.json")
        case = study["cases"][0]
        root = {"mode": "commit", "requested_base": None, "resolved_base": None}
        case["original"]["inputs"].update(root)
        for cap in self.captures["attempts"]:
            if (cap["case"], cap["revision"]) == (case["id"], "original"):
                cap["inputs"].update(root)
        self.resave(study)
        self.assertTrue(run(self.path)["revisions"][0]["pairs"][PAIR]["matched"])

    def test_retry_reuse_preserves_only_an_earlier_first_attempt(self) -> None:
        published, direct, candidate = self.captures["attempts"][:3]
        output = self.path / "outputs/ledger-original-reused-retry.json"
        retry_bytes = b'{"status":"unavailable","run_id":"ledger-reused-retry"}\n'
        output.write_bytes(retry_bytes)
        retry = {
            **published,
            "attempt": 2,
            "order": 4,
            "outcome": "unavailable",
            "admission": None,
            "settled_paths": None,
            "findings": [],
            "output": {
                "file": f"outputs/{output.name}",
                "sha256": hashlib.sha256(retry_bytes).hexdigest(),
            },
        }
        self.captures["attempts"].insert(0, retry)
        self.resave()
        row = run(self.path)["revisions"][0]
        self.assertTrue(row["pairs"][PAIR]["matched"])
        self.assertEqual(row["attempts"][0]["mismatches"], [])
        self.assertEqual(row["attempts"][3]["mismatches"], ["reused_session"])

        # Resuming the same session before a different arm's first attempt is
        # not independent, even though only one of the two captures is attempt 1.
        retry["order"], direct["order"], candidate["order"] = 2, 3, 4
        retry["session"] = direct["session"]
        self.resave()
        row = run(self.path)["revisions"][0]
        self.assertFalse(row["pairs"][PAIR]["matched"])
        self.assertEqual(
            [item["mismatches"] for item in row["attempts"][1:3]],
            [["reused_session"], ["reused_session"]],
        )

    def test_session_reuse_across_revisions_is_not_matched(self) -> None:
        published = self.captures["attempts"][0]
        corrected = next(
            cap
            for cap in self.captures["attempts"]
            if (cap["case"], cap["revision"], cap["arm"], cap["attempt"])
            == (published["case"], "corrected", published["arm"], 1)
        )
        corrected["session"] = published["session"]
        self.resave()
        original_row, corrected_row = run(self.path)["revisions"][:2]
        for row in (original_row, corrected_row):
            self.assertFalse(row["pairs"][PAIR]["matched"])
            self.assertTrue(
                any("reused_session" in cap["mismatches"] for cap in row["attempts"])
            )

    def test_default_selector_still_requires_the_same_observed_model(self) -> None:
        study = load(self.path / "study.json")
        study["cases"][0]["original"]["route"]["requested_model"] = None
        published, direct, candidate = self.captures["attempts"][:3]
        for cap in (published, direct, candidate):
            cap["route"]["requested_model"] = None
        self.resave(study)
        self.assertTrue(run(self.path)["revisions"][0]["pairs"][PAIR]["matched"])

        direct["route"]["requested_model"] = "demo/model-1"
        self.resave()
        revision = run(self.path)["revisions"][0]
        self.assertFalse(revision["pairs"][PAIR]["matched"])
        self.assertTrue(revision["attempts"][1]["drifted"])
        self.assertEqual(revision["attempts"][1]["mismatches"], ["requested_model"])

        direct["route"]["requested_model"] = None
        direct["route"]["observed_model"] = None
        self.resave()
        revision = run(self.path)["revisions"][0]
        self.assertFalse(revision["pairs"][PAIR]["matched"])
        self.assertEqual(
            revision["attempts"][1]["mismatches"], ["observed_model_unknown"]
        )

    def test_incomplete_capacity_output_can_keep_findings_and_unsettled_scope(
        self,
    ) -> None:
        candidate = self.captures["attempts"][2]
        candidate["admission"] = False
        self.resave()
        result = run(self.path)
        attempt = result["revisions"][0]["attempts"][2]
        self.assertEqual(
            (
                attempt["admitted"],
                attempt["outcome"],
                attempt["settled"],
                attempt["selected"],
            ),
            (False, "incomplete", 1, 2),
        )
        self.assertEqual(attempt["identified_blocking_roots"], ["negative-total"])
        first = result["cohorts"]["development"]["first_attempts"]["candidate"]
        self.assertEqual(first["admission"]["not_admitted"], 1)
        self.assertEqual(first["end_to_end_completion"]["numerator"], 0)

        candidate["outcome"] = "refused"
        self.resave()
        with self.assertRaisesRegex(
            Invalid, "refused attempt cannot have review output"
        ):
            run(self.path)

    def test_relative_first_order_ignores_missing_arms_and_interleaved_retries(
        self,
    ) -> None:
        study = load(self.path / "study.json")
        study["cases"][0]["original"]["order"] = ["candidate", "published", "direct"]
        published, direct, candidate = self.captures["attempts"][:3]
        candidate["order"], published["order"], direct["order"] = 1, 2, 4
        retry_output = self.path / "outputs/ledger-original-test-retry.json"
        retry_bytes = b'{"status":"unavailable","run_id":"ledger-retry"}\n'
        retry_output.write_bytes(retry_bytes)
        retry = {
            **published,
            "attempt": 2,
            "order": 3,
            "session": "ledger-retry",
            "outcome": "unavailable",
            "admission": None,
            "settled_paths": None,
            "findings": [],
            "output": {
                "file": "outputs/ledger-original-test-retry.json",
                "sha256": hashlib.sha256(retry_bytes).hexdigest(),
            },
        }
        self.captures["attempts"].append(retry)
        self.resave(study)
        revision = run(self.path)["revisions"][0]
        self.assertTrue(revision["pairs"][PAIR]["matched"])
        self.assertEqual([a["order"] for a in revision["attempts"]], [1, 2, 3, 4])

        self.captures["attempts"].remove(candidate)
        self.labels["revisions"][0]["claims"] = [
            claim
            for claim in self.labels["revisions"][0]["claims"]
            if claim["arm"] != "candidate"
        ]
        published["order"], retry["order"], direct["order"] = 1, 2, 3
        self.resave()
        revision = run(self.path)["revisions"][0]
        self.assertEqual(revision["missing_first_captures"], ["candidate"])
        self.assertTrue(revision["pairs"][PAIR]["matched"])

        direct["order"], published["order"], retry["order"] = 1, 2, 3
        self.resave()
        result = run(self.path)
        revision = result["revisions"][0]
        self.assertFalse(revision["pairs"][PAIR]["matched"])
        self.assertEqual(
            [a["mismatches"] for a in revision["attempts"]], [["order"], ["order"], []]
        )
        self.assertFalse(any(a["drifted"] for a in revision["attempts"]))
        firsts = result["cohorts"]["development"]["first_attempts"]
        self.assertEqual(firsts["published"]["schedule_deviations"], 1)
        self.assertEqual(firsts["direct"]["schedule_deviations"], 1)

    def test_unknown_access_is_not_a_match_or_a_known_drift(self) -> None:
        self.captures["attempts"][1]["inputs"]["evidence_sha256"] = None
        self.resave()
        row = run(self.path)["revisions"][0]
        self.assertFalse(row["pairs"][PAIR]["matched"])
        self.assertFalse(row["attempts"][1]["drifted"])
        self.assertEqual(row["attempts"][1]["mismatches"], ["evidence_unknown"])

    def test_complete_candidate_uses_each_baseline_independently(self) -> None:
        candidate = self.captures["attempts"][2]
        output = self.path / candidate["output"]["file"]
        report = load(output)
        report["status"] = "findings"
        report["coverage"]["export.py"] = "settled_no_findings"
        raw = json.dumps(report).encode()
        output.write_bytes(raw)
        candidate["output"]["sha256"] = hashlib.sha256(raw).hexdigest()
        candidate["outcome"] = "complete"
        candidate["settled_paths"].append("export.py")
        self.resave()
        pairs = run(self.path)["cohorts"]["development"]["pairs"]
        self.assertEqual(pairs[PAIR]["matched"], 2)
        against_published = pairs["candidate_vs_published"]
        against_direct = pairs["candidate_vs_direct"]
        self.assertEqual(
            (against_published["matched"], against_direct["matched"]), (1, 1)
        )
        self.assertEqual(
            (
                against_published["left_only_material"],
                against_published["right_only_material"],
            ),
            (1, 1),
        )
        self.assertEqual(
            (
                against_direct["left_only_material"],
                against_direct["right_only_material"],
            ),
            (0, 0),
        )

    def test_reused_head_cannot_enter_both_cohorts(self) -> None:
        study = load(self.path / "study.json")
        study["cases"][1]["original"]["inputs"]["head"] = study["cases"][0]["original"][
            "inputs"
        ]["head"]
        self.resave(study)
        with self.assertRaisesRegex(Invalid, "head reused across study revisions"):
            run(self.path)

    def test_partial_end_state_cannot_be_declared_complete(self) -> None:
        self.captures["attempts"][2]["outcome"] = "complete"
        self.resave()
        with self.assertRaisesRegex(
            Invalid, "complete requires an admitted, nonempty, finished attempt"
        ):
            run(self.path)

    def test_cannot_invent_plain_agent_path_verdicts(self) -> None:
        self.captures["attempts"][1]["settled_paths"] = ["ledger.py", "export.py"]
        self.resave()
        with self.assertRaisesRegex(Invalid, "invalid file coverage"):
            run(self.path)

    def test_comparable_finding_cannot_be_silently_dropped(self) -> None:
        self.labels["revisions"][0]["claims"].pop(0)
        self.resave()
        with self.assertRaisesRegex(Invalid, "label every comparable finding"):
            run(self.path)

    def test_drifted_incumbent_cannot_be_added_to_head_denominator(self) -> None:
        self.labels["revisions"][2]["incumbent"]["roots"] = ["rounding"]
        self.resave()
        with self.assertRaisesRegex(Invalid, "independently confirmed and exact-head"):
            run(self.path)
