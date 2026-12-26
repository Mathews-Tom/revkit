from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from intake import Comparison
from reviewer import run_review
from worker import Advisory, Outcome

FILE = "example.py"
PROFILE = "fixture-pin"
MODEL = "gpt-fixture"
DIGEST = "a" * 64
TIMEOUT = 5
NATIVE_BIN = os.environ.get("REVKIT_SELF_HOSTED_E2E_BIN")

# The launcher asserts its actual arguments and environment before emitting the
# supplied native JSON fixture. It never runs a harness or touches the network.
LAUNCHER = r"""
import json
import os
import sys
from pathlib import Path

root = Path(__file__).parent
fixture = json.loads((root / "fixture.json").read_text(encoding="utf-8"))
command, *args = sys.argv[1:]
assert Path.cwd() == Path(fixture["repository"])
assert os.environ["HOME"] == str(root / "review home")
assert os.environ["GIT_ALLOW_PROTOCOL"] == ""
assert set(os.environ).isdisjoint(fixture["blocked_env"])
assert not sys.stdin.read()
common = [
    "--repo", fixture["repository"], "--base", fixture["base"], "--head", fixture["head"],
    "--profile", fixture["profile"], "--format", "json",
]
if command == "plan":
    assert args == common
else:
    assert command == "review"
    assert args == common + [
        "--trusted-local", "--context", "diff", "--no-metrics",
        "--timeout-seconds", str(fixture["timeout"]),
    ]
with (root / "calls").open("a", encoding="utf-8") as calls:
    calls.write(command + "\n")
print("synthetic diagnostic must not escape", file=sys.stderr)
if command == "review" and fixture.get("raw_report") is not None:
    print(fixture["raw_report"])
else:
    print(json.dumps(fixture[command]))
sys.exit(fixture[command + "_exit"])
"""


class ReviewerTest(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.home = self.root / "review home"
        self.home.mkdir()
        self.repository = self.root / "object repository"
        self.repository.mkdir()
        self.env = {"PATH": os.defpath, "HOME": str(self.home)}
        self.git_env = self.env | {
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_AUTHOR_NAME": "Fixture",
            "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
            "GIT_COMMITTER_NAME": "Fixture",
            "GIT_COMMITTER_EMAIL": "fixture@example.invalid",
        }
        self.git("init", "--quiet", "--template=", "--initial-branch=fixture")
        fork_tree = self.tree(b"def trial_days():\n    return 1\n")
        self.fork = self.git("commit-tree", fork_tree, "-m", "fork")
        # The requested base isn't the merge base. The worker must pin both.
        self.base = self.git("commit-tree", fork_tree, "-p", self.fork, "-m", "base")
        head_tree = self.tree(b"def trial_days():\n    return -1\n")
        self.head = self.git("commit-tree", head_tree, "-p", self.fork, "-m", "head")
        self.comparison = Comparison(1, 2, 3, "main", self.base, self.head)
        self.exact = {"requested_base": self.base, "base": self.fork, "head": self.head}
        self.revkit = self.root / "fixture revkit"
        self.revkit.write_text(f"#!{sys.executable}\n" + LAUNCHER, encoding="utf-8")
        self.revkit.chmod(0o700)
        self.calls = self.root / "calls"
        self.secrets = {
            name: "synthetic-never-inherit"
            for name in (
                "GITHUB_TOKEN",
                "GH_TOKEN",
                "REVKIT_GIT_HEADER",
                "APP_PRIVATE_KEY",
                "OPENAI_API_KEY",
                "GIT_CONFIG_COUNT",
                "CODEX_THREAD_ID",
                "TMPDIR",
            )
        }

    def git(self, *args: str, data: bytes = b"") -> str:
        return (
            subprocess.run(
                ["git", *args],
                input=data,
                cwd=self.repository,
                env=self.git_env,
                check=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                timeout=5,
            )
            .stdout.decode("ascii")
            .strip()
        )

    def tree(self, source: bytes) -> str:
        blob = self.git("hash-object", "-w", "--stdin", data=source)
        self.git("update-index", "--add", "--cacheinfo", f"100644,{blob},{FILE}")
        return self.git("write-tree")

    def plan(self) -> dict[str, object]:
        admission = {"status": "admitted", "changed_lines": 2, "prompt_bytes": 400}
        return {
            "kind": "plan",
            "schema_version": 1,
            "comparison": self.exact,
            "trusted_base": self.base,
            "tier": "standard",
            "checks": [],
            "unit": [FILE],
            "files": [{"path": FILE, "scope": {"status": "selected"}}],
            "admission": admission,
            "capacity": {
                "unassigned_selected_paths": [],
                "units": [
                    {"paths": [FILE], "admission": admission, "prompt_sha256": DIGEST}
                ],
            },
            "input_binding": {
                "plan_sha256": "b" * 64,
                "requirements_sha256": "c" * 64,
                "prompt_sha256": DIGEST,
                "capacity_version": 1,
            },
            "runtime": {
                "selected": {
                    "source": "cli_profile",
                    "profile": PROFILE,
                    "adapter": "codex",
                    "model": MODEL,
                }
            },
        }

    def report(
        self, verdict: str = "clean", coverage: str = "settled_no_findings"
    ) -> dict[str, object]:
        return {
            "kind": "review",
            "schema_version": 1,
            "comparison": self.exact,
            "trusted_base": self.base,
            "trust_mode": "trusted_local",
            "checks": [],
            "input_binding": self.plan()["input_binding"],
            "status": verdict,
            "coverage": {FILE: coverage},
            "findings": [],
            "reasons": [],
            "runtime": {
                "source": "cli_profile",
                "profile": PROFILE,
                "adapter": "codex",
                "requested_model": MODEL,
            },
            "model": None,
            "unit_runs": [
                {"paths": [FILE], "status": verdict, "request_sha256": DIGEST}
            ],
        }

    def invoke(
        self,
        *,
        plan: dict[str, object] | None = None,
        report: dict[str, object] | None = None,
        status: int = 0,
        raw_report: str | None = None,
        comparison: Comparison | None = None,
    ) -> Advisory:
        self.calls.unlink(missing_ok=True)
        (self.root / "fixture.json").write_text(
            json.dumps(
                {
                    "repository": str(self.repository),
                    "base": self.base,
                    "head": self.head,
                    "profile": PROFILE,
                    "timeout": TIMEOUT,
                    "blocked_env": list(self.secrets),
                    "plan": self.plan() if plan is None else plan,
                    "plan_exit": 0,
                    "review": self.report() if report is None else report,
                    "review_exit": status,
                    "raw_report": raw_report,
                }
            ),
            encoding="utf-8",
        )
        with patch.dict(os.environ, self.env | self.secrets, clear=True):
            return run_review(
                self.comparison if comparison is None else comparison,
                self.repository,
                revkit=self.revkit,
                profile=PROFILE,
                timeout=TIMEOUT,
            )

    def test_exact_diff_only_subprocess_can_return_clean(self) -> None:
        self.assertEqual(
            self.invoke(),
            Advisory(
                Outcome.CLEAN,
                {
                    "selected": 1,
                    "settled": 1,
                    "findings": [],
                },
            ),
        )
        self.assertEqual(self.calls.read_text(encoding="utf-8"), "plan\nreview\n")

    def test_findings_keep_only_bounded_fields_and_require_matching_exit(self) -> None:
        for severity, status in (("P2", 2), ("P3", 0)):
            with self.subTest(severity=severity):
                # Base-side findings on moved files use the old path, while
                # native coverage is keyed by the selected (new) path.
                old = "old-example.py"
                plan = self.plan() | {
                    "files": [
                        {
                            "path": FILE,
                            "old_path": old,
                            "scope": {"status": "selected"},
                        }
                    ]
                }
                finding = {
                    "path": old,
                    "side": "base",
                    "line": 2,
                    "severity": severity,
                    "note": "Synthetic issue",
                }
                report = self.report("findings", "settled_with_findings") | {
                    "findings": [
                        finding | {"commit": self.fork, "excerpt": "not returned"}
                    ],
                    "leads": [{"note": "not returned"}],
                }
                result = self.invoke(plan=plan, report=report, status=status)
                self.assertEqual(
                    result,
                    Advisory(
                        Outcome.FINDINGS,
                        {
                            "selected": 1,
                            "settled": 1,
                            "findings": [finding],
                        },
                    ),
                )
                self.assertEqual(
                    self.invoke(plan=plan, report=report, status=2 - status).outcome,
                    Outcome.REFUSED,
                )

    def test_incomplete_or_unavailable_report_never_becomes_clean(self) -> None:
        for verdict, status, expected in (
            ("incomplete", 3, Outcome.INCOMPLETE),
            ("unavailable", 6, Outcome.UNAVAILABLE),
            ("clean", 0, Outcome.REFUSED),
        ):
            with self.subTest(verdict=verdict):
                result = self.invoke(
                    report=self.report(verdict, "unsettled"), status=status
                )
                self.assertEqual(result.outcome, expected)
                if expected != Outcome.REFUSED:
                    self.assertEqual(
                        result.report, {"selected": 1, "settled": 0, "findings": []}
                    )

    def test_invalid_or_stale_plan_never_dispatches_review(self) -> None:
        cases: tuple[dict[str, object], ...] = (
            {"comparison": self.exact | {"base": self.base}},
            {"comparison": self.exact | {"head": self.fork}},
            {"trusted_base": self.fork},
            {"checks": [{"name": "project-check"}]},
            {"unit": []},
            {"admission": {"status": "over_limit"}},
            {"runtime": {"selected": {"profile": "another-route"}}},
            {"schema_version": True},
        )
        for changes in cases:
            with self.subTest(changes=changes):
                self.assertEqual(
                    self.invoke(plan=self.plan() | changes),
                    Advisory(Outcome.REFUSED, {}),
                )
                self.assertEqual(self.calls.read_text(encoding="utf-8"), "plan\n")

    def test_unbound_or_malformed_result_is_refused_without_exposing_output(
        self,
    ) -> None:
        cases: tuple[dict[str, object], ...] = (
            {"comparison": self.exact | {"head": self.base}},
            {"input_binding": {"plan_sha256": DIGEST}},
            {"coverage": {"foreign.py": "settled_no_findings"}},
            {"coverage": {FILE: "unknown"}},
            {"repository_context": {}},
            {"checks": [{"name": "project-check", "status": "passed"}]},
            {"model": "wrong-model"},
            {
                "unit_runs": [
                    {"paths": [FILE], "status": "clean", "request_sha256": "e" * 64}
                ]
            },
        )
        for changes in cases:
            with self.subTest(changes=changes):
                self.assertEqual(
                    self.invoke(report=self.report() | changes),
                    Advisory(Outcome.REFUSED, {}),
                )
        malformed = '{"output":"synthetic never return"'
        self.assertEqual(
            self.invoke(raw_report=malformed), Advisory(Outcome.REFUSED, {})
        )

    def test_missing_object_or_checked_out_files_never_reach_revkit(self) -> None:
        for comparison in (
            self.comparison._replace(head_sha="f" * 40),
            self.comparison,
        ):
            with self.subTest(comparison=comparison):
                if comparison == self.comparison:
                    (self.repository / FILE).write_bytes(b"untrusted worktree")
                self.assertEqual(
                    self.invoke(comparison=comparison), Advisory(Outcome.REFUSED, {})
                )
                self.assertFalse(self.calls.exists())

    @unittest.skipUnless(
        NATIVE_BIN, "set REVKIT_SELF_HOSTED_E2E_BIN to an absolute RevKit executable"
    )
    def test_real_revkit_and_offline_codex_fixture(self) -> None:
        assert NATIVE_BIN is not None
        harness = self.root / "offline-codex"
        fixture = (
            Path(__file__).resolve().parents[1] / "github-actions" / "fixture_codex.py"
        )
        harness.write_bytes(f"#!{sys.executable}\n".encode() + fixture.read_bytes())
        harness.chmod(0o700)
        settings = self.home / ".revkit"
        settings.mkdir(mode=0o700)
        (settings / "settings.toml").write_text(
            f'[profiles.{PROFILE}]\nadapter = "codex"\n'
            f"executable = {json.dumps(str(harness))}\nmodel = {json.dumps(MODEL)}\n",
            encoding="utf-8",
        )
        with patch.dict(os.environ, self.env | self.secrets, clear=True):
            result = run_review(
                self.comparison,
                self.repository,
                revkit=Path(NATIVE_BIN),
                profile=PROFILE,
                timeout=TIMEOUT,
            )
        self.assertEqual(
            result,
            Advisory(
                Outcome.FINDINGS,
                {
                    "selected": 1,
                    "settled": 1,
                    "findings": [
                        {
                            "path": FILE,
                            "side": "head",
                            "severity": "P2",
                            "line": 2,
                            "note": "Returning a negative value violates the nonnegative result contract.",
                        }
                    ],
                },
            ),
        )


if __name__ == "__main__":
    unittest.main()
