"""Score frozen, manually normalized review captures without running a reviewer."""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import re
from collections import Counter, defaultdict
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import NoReturn, TypeVar


class Invalid(ValueError):
    pass


T = TypeVar("T")
ARMS = ("published", "direct", "candidate")
PAIRS = (("published", "direct"), ("candidate", "published"), ("candidate", "direct"))
LABELS = ("blocking", "material", "nonmaterial", "disproved", "declined", "unresolved")
STATES = ("complete", "incomplete", "refused", "unavailable")
Revision = tuple[str, str]
Slot = tuple[str, str, str, int]


def fields(value: object, names: str) -> dict[str, object]:
    expected = set(names.split())
    if not isinstance(value, dict) or value.keys() != expected:
        raise Invalid(f"expected object with exactly these fields: {names}")
    return value


def items(value: object) -> list[object]:
    if not isinstance(value, list):
        raise Invalid("expected an array")
    return value


def text(value: object) -> str:
    if not isinstance(value, str) or not value.strip() or value != value.strip():
        raise Invalid("expected nonblank text without surrounding whitespace")
    return value


def choice(value: object, choices: Sequence[str]) -> str:
    result = text(value)
    if result not in choices:
        raise Invalid(f"expected one of {', '.join(choices)}")
    return result


def integer(value: object) -> int:
    if type(value) is not int or value < 0:
        raise Invalid("expected a nonnegative integer")
    return value


def money(value: object) -> float:
    if type(value) not in (int, float) or not isinstance(value, (int, float)):
        raise Invalid("expected a finite nonnegative USD amount")
    try:
        amount = float(value)
    except OverflowError as exc:
        raise Invalid("USD amount is outside the supported range") from exc
    if not math.isfinite(amount) or amount < 0:
        raise Invalid("expected a finite nonnegative USD amount")
    return amount


def boolean(value: object) -> bool:
    if not isinstance(value, bool):
        raise Invalid("expected a boolean")
    return value


def nullable(value: object, parse: Callable[[object], T]) -> T | None:
    return None if value is None else parse(value)


def unique_strings(value: object) -> list[str]:
    result = [text(item) for item in items(value)]
    if len(set(result)) != len(result):
        raise Invalid("array contains duplicate strings")
    return result


def identifier(value: object, pattern: str, name: str) -> str:
    string = text(value)
    if not re.fullmatch(pattern, string):
        raise Invalid(f"invalid {name}")
    return string


def commit(value: object) -> str:
    return identifier(value, r"[0-9a-f]{40}(?:[0-9a-f]{24})?", "full Git object ID")


def sha(value: object) -> str:
    return identifier(value, r"[0-9a-f]{64}", "SHA-256 digest")


def digest(blob: bytes) -> str:
    return hashlib.sha256(blob).hexdigest()


def object_pairs(pairs: list[tuple[str, object]]) -> dict[str, object]:
    result: dict[str, object] = {}
    for key, value in pairs:
        if key in result:
            raise Invalid(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def reject_constant(_: str) -> NoReturn:
    raise Invalid("non-finite JSON number")


def document(path: Path) -> tuple[object, str]:
    blob = path.read_bytes()
    try:
        return json.loads(
            blob, object_pairs_hook=object_pairs, parse_constant=reject_constant
        ), digest(blob)
    except (ValueError, RecursionError) as exc:
        raise Invalid(f"{path.name}: {exc}") from exc


def inputs(raw: object) -> dict[str, object]:
    row = fields(
        raw,
        "mode requested_base resolved_base head requirements_sha256 evidence_sha256 selected_paths",
    )
    return {
        "mode": choice(row["mode"], ("merge-base", "exact-base", "commit")),
        "requested_base": nullable(row["requested_base"], commit),
        "resolved_base": nullable(row["resolved_base"], commit),
        "head": commit(row["head"]),
        "requirements_sha256": sha(row["requirements_sha256"]),
        "evidence_sha256": nullable(row["evidence_sha256"], sha),
        "selected_paths": frozenset(unique_strings(row["selected_paths"])),
    }


def route(raw: object) -> dict[str, str | None]:
    row = fields(
        raw,
        "harness harness_version account_route requested_model observed_model effort",
    )
    result = {key: text(row[key]) for key in ("harness", "account_route")}
    optional = {
        key: nullable(row[key], text)
        for key in ("harness_version", "requested_model", "observed_model", "effort")
    }
    return {**result, **optional}


@dataclass
class Plan:
    cohort: str
    inputs: dict[str, object]
    route: dict[str, str | None]
    order: list[str]


def plans(raw: object) -> tuple[str, dict[str, str], dict[Revision, Plan]]:
    doc = fields(raw, "schema dataset candidate cases")
    if integer(doc["schema"]) != 1:
        raise Invalid("unsupported study schema")
    dataset = choice(doc["dataset"], ("synthetic", "private"))
    versions = {"published": "0.6.0", "direct": "fresh-agent"}
    if doc["candidate"] is not None:
        versions["candidate"] = text(doc["candidate"])
    result: dict[Revision, Plan] = {}
    heads = set()
    for value in items(doc["cases"]):
        case = fields(value, "id cohort original corrected")
        case_id = text(case["id"])
        cohort = choice(case["cohort"], ("development", "holdout"))
        if (case_id, "original") in result:
            raise Invalid(f"duplicate case: {case_id}")
        for revision in ("original", "corrected"):
            if revision == "corrected" and case[revision] is None:
                continue
            row = fields(case[revision], "inputs route order")
            order = unique_strings(row["order"])
            if not {"published", "direct"} <= set(order) <= versions.keys():
                raise Invalid(
                    f"invalid first-attempt schedule for {case_id}/{revision}"
                )
            bound = inputs(row["inputs"])
            if bound["mode"] != "commit":
                for base in ("requested_base", "resolved_base"):
                    if bound[base] is None:
                        raise Invalid(
                            f"{case_id}/{revision} range study must pin {base}"
                        )
            if bound["evidence_sha256"] is None:
                raise Invalid("the study must pin an evidence permissions digest")
            head = bound["head"]
            if head in heads:
                raise Invalid(
                    f"head reused across study revisions: {case_id}/{revision}"
                )
            heads.add(head)
            result[case_id, revision] = Plan(cohort, bound, route(row["route"]), order)
    if not result:
        raise Invalid("no cases in study")
    return dataset, versions, result


@dataclass
class Capture:
    order: int
    admission: bool | None
    outcome: str
    differences: list[str]
    findings: list[str]
    selected: int
    settled: int | None
    metrics: dict[str, int | float]
    artifact: str

    @property
    def comparable(self) -> bool:
        return self.outcome == "complete" and not self.differences

    @property
    def drifted(self) -> bool:
        return any(
            reason
            not in (
                "observed_model_unknown",
                "evidence_unknown",
                "not_fresh",
                "reused_session",
                "order",
            )
            for reason in self.differences
        )


def artifact_digest(path: Path, raw: object) -> str:
    artifact = fields(raw, "file sha256")
    relative = Path(text(artifact["file"]))
    source = (path / relative).resolve()
    if (
        relative.is_absolute()
        or not source.is_relative_to(path)
        or not source.is_file()
    ):
        raise Invalid(
            "capture output must be an existing file under the captures directory"
        )
    expected = sha(artifact["sha256"])
    with source.open("rb") as handle:
        hasher = hashlib.sha256()
        for chunk in iter(lambda: handle.read(65536), b""):
            hasher.update(chunk)
    if hasher.hexdigest() != expected:
        raise Invalid(f"frozen output digest mismatch: {relative}")
    return expected


def observations(raw: object) -> dict[str, int | float]:
    row = fields(
        raw, "elapsed_ms first_useful_ms triage_ms usage estimate_usd charge_usd"
    )
    result: dict[str, int | float] = {}
    for key in ("elapsed_ms", "first_useful_ms", "triage_ms"):
        if row[key] is not None:
            result[key] = integer(row[key])
    if (
        "first_useful_ms" in result
        and "elapsed_ms" in result
        and result["first_useful_ms"] > result["elapsed_ms"]
    ):
        raise Invalid("first useful result cannot occur after the end of the attempt")
    for key in ("estimate_usd", "charge_usd"):
        if row[key] is not None:
            result[key] = money(row[key])
    usage = row["usage"]
    if usage is not None:
        if not isinstance(usage, dict) or not usage:
            raise Invalid("usage must contain named counters or be null")
        result.update(
            (f"usage.{text(key)}", integer(value)) for key, value in usage.items()
        )
    return result


def read_captures(
    raw: object, directory: Path, pinned: dict[Revision, Plan], versions: dict[str, str]
) -> dict[Slot, Capture]:
    captures: dict[Slot, Capture] = {}
    occupied: set[tuple[Revision, int]] = set()
    sessions: dict[str, list[Slot]] = defaultdict(list)
    for value in items(raw):
        row = fields(
            value,
            "case revision arm attempt order implementation session fresh inputs route "
            "admission outcome settled_paths findings observations output",
        )
        case = text(row["case"]), choice(row["revision"], ("original", "corrected"))
        arm = choice(row["arm"], ARMS)
        attempt = integer(row["attempt"])
        order = integer(row["order"])
        key = (*case, arm, attempt)
        plan = pinned.get(case)
        if plan is None or arm not in plan.order or not attempt or key in captures:
            raise Invalid(f"invalid or duplicate capture slot: {key}")
        if not order or (case, order) in occupied:
            raise Invalid(f"invalid or duplicate observed order: {key}")
        occupied.add((case, order))
        bound, resolved = inputs(row["inputs"]), route(row["route"])
        differences = [
            "evidence_unknown"
            if name == "evidence_sha256" and bound[name] is None
            else name
            for name in bound
            if bound[name] != plan.inputs[name]
        ]
        for name in resolved:
            if name != "observed_model" and resolved[name] != plan.route[name]:
                differences.append(name)
        if resolved["observed_model"] is None or plan.route["observed_model"] is None:
            differences.append("observed_model_unknown")
        elif resolved["observed_model"] != plan.route["observed_model"]:
            differences.append("observed_model")
        if text(row["implementation"]) != versions[arm]:
            differences.append("implementation")
        if not boolean(row["fresh"]):
            differences.append("not_fresh")
        admission = nullable(row["admission"], boolean)
        outcome = choice(row["outcome"], STATES)
        findings = unique_strings(row["findings"])
        selected = bound["selected_paths"]
        assert isinstance(selected, frozenset)
        settled = nullable(row["settled_paths"], unique_strings)
        if settled is not None and (
            arm == "direct" or not selected.issuperset(settled)
        ):
            raise Invalid(f"invalid file coverage for {key}")
        if outcome == "complete" and (
            admission is not True
            or not selected
            or (arm != "direct" and (settled is None or len(settled) != len(selected)))
        ):
            raise Invalid(
                f"complete requires an admitted, nonempty, finished attempt: {key}"
            )
        if outcome == "refused":
            if admission is not False:
                raise Invalid(f"refusal means the attempt was not admitted: {key}")
            if settled or findings:
                raise Invalid(f"a refused attempt cannot have review output: {key}")
        sessions[text(row["session"])].append(key)
        captures[key] = Capture(
            order,
            admission,
            outcome,
            differences,
            findings,
            len(selected),
            None if settled is None else len(settled),
            observations(row["observations"]),
            artifact_digest(directory, row["output"]),
        )
    orders: dict[tuple[str, str, str], int] = {}
    for (case_id, revision, arm, attempt), cap in sorted(captures.items()):
        queue = case_id, revision, arm
        if cap.order <= orders.get(queue, 0):
            raise Invalid(f"retry precedes an earlier attempt: {(*queue, attempt)}")
        orders[queue] = cap.order
    for slots in sessions.values():
        if len(slots) == 1:
            continue
        earliest = min(slots, key=lambda slot: captures[slot].order)
        # Observed order is local to a revision. A sole first attempt followed
        # only by retries in that revision cannot be contaminated retroactively.
        keep_first = earliest[3] == 1 and all(
            slot == earliest or (slot[:2] == earliest[:2] and slot[3] > 1)
            for slot in slots
        )
        for slot in slots:
            if not keep_first or slot != earliest:
                captures[slot].differences.append("reused_session")
    for case, plan in pinned.items():
        scheduled = [
            first
            for arm in plan.order
            if (first := captures.get((*case, arm, 1))) is not None
        ]
        for expected, observed in zip(
            scheduled, sorted(scheduled, key=lambda cap: cap.order)
        ):
            if expected is not observed:
                observed.differences.append("order")
    return captures


@dataclass
class Labels:
    roots: dict[str, str]
    basis: dict[str, str]
    claims: dict[Slot, set[str]]
    incumbent_status: str
    incumbent_head: str | None
    incumbent_roots: set[str]
    corrected: set[str]
    recurrences: dict[str, str]

    def positives(self, blocking: bool = False) -> set[str]:
        eligible = ("blocking",) if blocking else ("blocking", "material")
        return {key for key, label in self.roots.items() if label in eligible}


def adjudicate(
    raw: object, pinned: dict[Revision, Plan], captures: dict[Slot, Capture]
) -> dict[Revision, Labels]:
    result = {}
    labelled: dict[Slot, set[str]] = {}
    for value in items(raw):
        row = fields(
            value, "case revision roots claims incumbent corrected_roots recurrences"
        )
        case = text(row["case"]), choice(row["revision"], ("original", "corrected"))
        if case not in pinned or case in result:
            raise Invalid(f"invalid or duplicate adjudication: {case}")
        roots = {}
        basis = {}
        for value in items(row["roots"]):
            root = fields(value, "id label basis")
            root_id = text(root["id"])
            if root_id in roots:
                raise Invalid(f"duplicate adjudicated root: {case}/{root_id}")
            roots[root_id] = choice(root["label"], LABELS)
            basis[root_id] = text(root["basis"])
        incumbent = fields(row["incumbent"], "head roots")
        head = nullable(incumbent["head"], commit)
        refs = set(unique_strings(incumbent["roots"]))
        incumbent_status = (
            "absent"
            if head is None
            else "exact"
            if head == pinned[case].inputs["head"]
            else "drifted"
        )
        if (incumbent_status != "exact" and refs) or any(
            roots.get(ref) not in ("blocking", "material") for ref in refs
        ):
            raise Invalid(
                f"incumbent references must be independently confirmed and exact-head: {case}"
            )
        claims: dict[Slot, set[str]] = {}
        for value in items(row["claims"]):
            claim = fields(value, "arm attempt finding root")
            key = (*case, choice(claim["arm"], ARMS), integer(claim["attempt"]))
            cap = captures.get(key)
            finding, root_id = text(claim["finding"]), text(claim["root"])
            if (
                cap is None
                or finding not in cap.findings
                or root_id not in roots
                or finding in labelled.get(key, ())
            ):
                raise Invalid(f"invalid or duplicate claim label: {key}/{finding}")
            if "head" in cap.differences or "resolved_base" in cap.differences:
                raise Invalid(
                    f"cannot label claims from different committed bytes as case roots: {key}"
                )
            claims.setdefault(key, set()).add(root_id)
            labelled.setdefault(key, set()).add(finding)
        corrected = set(unique_strings(row["corrected_roots"]))
        recurrences: dict[str, str] = {}
        for value in items(row["recurrences"]):
            link = fields(value, "root corrected_root")
            root_id = text(link["root"])
            fixed = text(link["corrected_root"])
            if (
                root_id in recurrences
                or fixed in recurrences.values()
                or fixed not in corrected
                or roots.get(root_id) != "disproved"
            ):
                raise Invalid(f"invalid corrected recurrence: {case}/{root_id}")
            recurrences[root_id] = fixed
        if case[1] == "original" and corrected:
            raise Invalid(f"original revision cannot have correction controls: {case}")
        result[case] = Labels(
            roots, basis, claims, incumbent_status, head, refs, corrected, recurrences
        )
    if result.keys() != pinned.keys():
        raise Invalid("adjudication must include every pinned revision")
    for key, cap in captures.items():
        if (
            key[3] == 1
            and cap.comparable
            and set(cap.findings) != labelled.get(key, set())
        ):
            raise Invalid(
                f"label every comparable finding (unresolved is allowed): {key}"
            )
    for (case_id, revision), labels in result.items():
        if (
            revision == "corrected"
            and not labels.corrected <= result[case_id, "original"].positives()
        ):
            raise Invalid(
                f"correction controls must name material roots on the original: {case_id}"
            )
    return result


def fraction(numerator: int, denominator: int) -> dict[str, object]:
    return {
        "numerator": numerator,
        "denominator": denominator,
        "rate": numerator / denominator if denominator else None,
    }


def recall(found: int, references: int) -> dict[str, object]:
    return {**fraction(found, references), "missed": references - found}


def resources(rows: Sequence[Capture | None]) -> dict[str, object]:
    observed = [cap for cap in rows if cap is not None]
    metrics: dict[str, object] = {}
    names = {
        "elapsed_ms",
        "first_useful_ms",
        "triage_ms",
        "estimate_usd",
        "charge_usd",
        "usage",
    }
    names.update(key for cap in observed for key in cap.metrics)
    for name in sorted(names):
        values = [cap.metrics[name] for cap in observed if name in cap.metrics]
        known = len(values)
        if name == "usage":
            known = sum(
                any(key.startswith("usage.") for key in cap.metrics) for cap in observed
            )
        total = sum(values) if values else None
        if isinstance(total, float) and not math.isfinite(total):
            raise Invalid(f"aggregate {name} exceeds the supported numeric range")
        metrics[name] = {"total": total, "known": known, "unknown": len(rows) - known}
    coverage = [cap for cap in observed if cap.settled is not None]
    admitted = sum(cap.admission is True for cap in observed)
    refused = sum(cap.admission is False for cap in observed)
    complete = sum(cap.outcome == "complete" for cap in observed)
    return {
        "outcomes": {
            state: sum(cap.outcome == state for cap in observed) for state in STATES
        },
        "drifted": sum(cap.drifted for cap in observed),
        "schedule_deviations": sum("order" in cap.differences for cap in observed),
        "observed_model_unverified": sum(
            "observed_model_unknown" in cap.differences for cap in observed
        ),
        "evidence_unverified": sum(
            "evidence_unknown" in cap.differences for cap in observed
        ),
        "not_independent": sum(
            "not_fresh" in cap.differences or "reused_session" in cap.differences
            for cap in observed
        ),
        "missing_capture": len(rows) - len(observed),
        "admission": {
            **fraction(admitted, len(rows)),
            "not_admitted": refused,
            "unknown": len(rows) - admitted - refused,
        },
        "completion_of_admitted": fraction(complete, admitted),
        "end_to_end_completion": fraction(complete, len(rows)),
        "coverage": {
            "settled": sum(cap.settled or 0 for cap in coverage) if coverage else None,
            "selected_with_coverage": sum(cap.selected for cap in coverage)
            if coverage
            else None,
            "selected_in_captures": sum(cap.selected for cap in observed)
            if observed
            else None,
            "known": len(coverage),
            "unknown": len(rows) - len(coverage),
        },
        "observations": metrics,
    }


@dataclass
class Scored:
    capture: Capture
    seen: set[str]
    labels: Labels

    def detail(self) -> dict[str, object]:
        positives = self.labels.positives()
        blockers = self.labels.positives(blocking=True)
        return {
            "material_found": sorted(self.seen & positives),
            "material_missed": sorted(positives - self.seen),
            "blocking_found": sorted(self.seen & blockers),
            "blocking_missed": sorted(blockers - self.seen),
            "incumbent_found": sorted(self.seen & self.labels.incumbent_roots),
            "incumbent_missed": sorted(self.labels.incumbent_roots - self.seen),
            "incumbent_blocking_found": sorted(
                self.seen & self.labels.incumbent_roots & blockers
            ),
            "incumbent_blocking_missed": sorted(
                (self.labels.incumbent_roots & blockers) - self.seen
            ),
            "recurred_after_correction": sorted(
                self.labels.recurrences[root]
                for root in self.seen & self.labels.recurrences.keys()
            ),
        }


def quality(rows: Sequence[Scored]) -> dict[str, object]:
    outcomes = Counter(row.labels.roots[root] for row in rows for root in row.seen)
    references = sum(len(row.labels.positives()) for row in rows)
    blockers = sum(len(row.labels.positives(blocking=True)) for row in rows)
    material_found = outcomes["material"] + outcomes["blocking"]
    incumbent = sum(len(row.labels.incumbent_roots) for row in rows)
    incumbent_found = sum(len(row.seen & row.labels.incumbent_roots) for row in rows)
    incumbent_blockers = sum(
        len(row.labels.incumbent_roots & row.labels.positives(blocking=True))
        for row in rows
    )
    incumbent_blocking_found = sum(
        len(row.seen & row.labels.incumbent_roots & row.labels.positives(blocking=True))
        for row in rows
    )
    distinct = sum(outcomes.values())
    return {
        "labels": {label: outcomes[label] for label in LABELS},
        "raw_findings": sum(len(row.capture.findings) for row in rows),
        "distinct_claimed_roots": distinct,
        "precision_lower": fraction(material_found, distinct),
        "precision_upper": fraction(
            material_found + outcomes["unresolved"] + outcomes["declined"], distinct
        ),
        "known_union_material_recall": recall(material_found, references),
        "known_union_blocking_recall": recall(outcomes["blocking"], blockers),
        "exact_incumbent_material_recall": recall(incumbent_found, incumbent),
        "exact_incumbent_blocking_recall": recall(
            incumbent_blocking_found, incumbent_blockers
        ),
        "incumbent_status": {
            state: sum(row.labels.incumbent_status == state for row in rows)
            for state in ("exact", "absent", "drifted")
        },
        "corrected_recurrence": fraction(
            sum(len(row.seen & row.labels.recurrences.keys()) for row in rows),
            sum(len(row.labels.corrected) for row in rows),
        ),
    }


def report(
    dataset: str,
    versions: dict[str, str],
    pinned: dict[Revision, Plan],
    captures: dict[Slot, Capture],
    labels: dict[Revision, Labels],
) -> dict[str, object]:
    revisions = []
    by_arm: dict[tuple[str, str], list[Capture | None]] = {}
    by_pair: dict[tuple[str, str, str], list[tuple[Scored, Scored]]] = {}
    pair_counts: Counter[tuple[str, str, str]] = Counter()
    ordered: dict[Revision, list[tuple[Slot, Capture]]] = defaultdict(list)
    for key, cap in sorted(captures.items(), key=lambda entry: entry[1].order):
        ordered[key[:2]].append((key, cap))
    for case, plan in pinned.items():
        label = labels[case]
        firsts = {arm: captures.get((*case, arm, 1)) for arm in plan.order}
        for arm, first in firsts.items():
            by_arm.setdefault((plan.cohort, arm), []).append(first)
        attempts = []
        for key, cap in ordered.get(case, ()):
            seen = label.claims.get(key, set())
            attempts.append(
                {
                    "arm": key[2],
                    "attempt": key[3],
                    "retry": key[3] != 1,
                    "order": cap.order,
                    "outcome": cap.outcome,
                    "admitted": cap.admission,
                    "drifted": cap.drifted,
                    "mismatches": cap.differences,
                    "selected": cap.selected,
                    "settled": cap.settled,
                    "observations": cap.metrics,
                    "output_sha256": cap.artifact,
                    "finding_ids": cap.findings,
                    "labelled_roots": sorted(seen),
                    "identified_material_roots": sorted(seen & label.positives()),
                    "identified_blocking_roots": sorted(
                        seen & label.positives(blocking=True)
                    ),
                }
            )
        pairs: dict[str, dict[str, object]] = {}
        for left, right in PAIRS:
            if left not in firsts or right not in firsts:
                continue
            pair = (plan.cohort, left, right)
            pair_counts[pair] += 1
            scored = by_pair.setdefault(pair, [])
            a, b = firsts[left], firsts[right]
            if a is None or b is None or not (a.comparable and b.comparable):
                pairs[f"{left}_vs_{right}"] = {"matched": False}
                continue
            x, y = (
                Scored(cap, label.claims.get((*case, arm, 1), set()), label)
                for arm, cap in ((left, a), (right, b))
            )
            scored.append((x, y))
            pairs[f"{left}_vs_{right}"] = {
                "matched": True,
                left: {**x.detail(), **quality([x])},
                right: {**y.detail(), **quality([y])},
                "left_only_material": sorted((x.seen - y.seen) & label.positives()),
                "right_only_material": sorted((y.seen - x.seen) & label.positives()),
            }
        revisions.append(
            {
                "case": case[0],
                "revision": case[1],
                "cohort": plan.cohort,
                "head": plan.inputs["head"],
                "expected_order": plan.order,
                "not_scheduled": [arm for arm in ARMS if arm not in firsts],
                "missing_first_captures": [
                    arm for arm, cap in firsts.items() if cap is None
                ],
                "roots": label.roots,
                "adjudication_basis": label.basis,
                "corrected_roots": sorted(label.corrected),
                "incumbent_status": label.incumbent_status,
                "incumbent_head": label.incumbent_head,
                "incumbent_roots": sorted(label.incumbent_roots),
                "attempts": attempts,
                "pairs": pairs,
            }
        )
    cohorts = {}
    for cohort in ("development", "holdout"):
        cohorts[cohort] = {
            "first_attempts": {
                arm: resources(rows)
                for (group, arm), rows in by_arm.items()
                if group == cohort
            },
            "pairs": {
                f"{left}_vs_{right}": {
                    "scheduled": pair_counts[group, left, right],
                    "matched": len(rows),
                    left: {
                        **quality([x for x, _ in rows]),
                        "resources": resources([x.capture for x, _ in rows]),
                    },
                    right: {
                        **quality([y for _, y in rows]),
                        "resources": resources([y.capture for _, y in rows]),
                    },
                    "left_only_material": sum(
                        len((x.seen - y.seen) & x.labels.positives()) for x, y in rows
                    ),
                    "right_only_material": sum(
                        len((y.seen - x.seen) & y.labels.positives()) for x, y in rows
                    ),
                }
                for (group, left, right), rows in by_pair.items()
                if group == cohort
            },
        }
    return {
        "dataset": dataset,
        "implementations": versions,
        "revisions": revisions,
        "cohorts": cohorts,
    }


def evaluate(study: Path, captures: Path, adjudication: Path) -> dict[str, object]:
    raw_study, study_sha = document(study)
    raw_captures, capture_sha = document(captures)
    raw_labels, label_sha = document(adjudication)
    frozen = fields(raw_captures, "study_sha256 attempts")
    labels = fields(raw_labels, "study_sha256 captures_sha256 revisions")
    if (
        sha(frozen["study_sha256"]) != study_sha
        or sha(labels["study_sha256"]) != study_sha
    ):
        raise Invalid("capture or adjudication does not bind the frozen study bytes")
    if sha(labels["captures_sha256"]) != capture_sha:
        raise Invalid("adjudication does not bind the frozen capture bytes")
    dataset, versions, pinned = plans(raw_study)
    attempts = read_captures(
        frozen["attempts"], captures.resolve().parent, pinned, versions
    )
    roots = adjudicate(labels["revisions"], pinned, attempts)
    return {
        "study_sha256": study_sha,
        "captures_sha256": capture_sha,
        "adjudication_sha256": label_sha,
        **report(dataset, versions, pinned, attempts, roots),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("study", type=Path)
    parser.add_argument("captures", type=Path)
    parser.add_argument("adjudication", type=Path)
    args = parser.parse_args()
    try:
        result = evaluate(args.study, args.captures, args.adjudication)
        print(json.dumps(result, indent=2, sort_keys=True, allow_nan=False))
    except (Invalid, OSError) as exc:
        parser.exit(2, f"evaluation refused: {exc}\n")


if __name__ == "__main__":
    main()
