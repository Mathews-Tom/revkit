"""Offline contract tests for the GitHub Actions review integration."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import review


FIXTURE = Path(__file__).with_name("fixture_codex.py").resolve()
CONTROL = "control-owner/private-control"
TARGET = "target-owner/private-target"
BASE = "1" * 40
HEAD = "2" * 40
NUMBER = 47


def config_data():
    return {
        "control_repository": CONTROL,
        "target_repository": TARGET,
        "base_branch": "main",
        "model": "gpt-5.4",
        "enabled": True,
    }


def pull_data(base=BASE, head=HEAD):
    return {
        "number": NUMBER,
        "state": "open",
        "draft": False,
        "base": {
            "repo": {"id": 73, "full_name": TARGET, "private": True},
            "ref": "main",
            "sha": base,
        },
        "head": {"repo": {"id": 73, "full_name": TARGET}, "ref": "topic", "sha": head},
    }


class CodexFixtureTest(unittest.TestCase):
    def invoke(self, *args, prompt=None):
        return subprocess.run(
            [str(FIXTURE), *args],
            input=prompt,
            text=True,
            capture_output=True,
            timeout=5,
            check=False,
        )

    def test_version(self):
        result = self.invoke("--version")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "codex-cli 0.177.4\n")

    def test_only_added_line_anchors_finding(self):
        projection = {
            "assigned_paths": ["example.py"],
            "patches": [
                {
                    "path": "example.py",
                    "context_only": False,
                    "patch": "@@ -1,2 +1,2 @@\na8  def value():\na9 -    return 1\na10 +    return -1\n",
                }
            ],
        }
        prompt = "Review the assigned files for material defects.\n" + json.dumps(
            projection
        )
        result = self.invoke("exec", "--json", "-", prompt=prompt)
        self.assertEqual(result.returncode, 0, result.stderr)
        events = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual(
            [event["type"] for event in events],
            [
                "thread.started",
                "turn.started",
                "item.completed",
                "turn.completed",
            ],
        )
        self.assertIn('event.name="codex.conversation_starts"', result.stderr)
        self.assertIn(f"conversation.id={events[0]['thread_id']}", result.stderr)
        verdict = json.loads(events[2]["item"]["text"])
        self.assertIs(verdict["complete"], True)
        (row,) = verdict["verdicts"]
        self.assertEqual((row["path"], row["verdict"]), ("example.py", "finding"))
        (finding,) = row["findings"]
        self.assertEqual((finding["severity"], finding["anchor_id"]), ("P2", "a10"))

        multiple = self.invoke("exec", "--json", "-", prompt=f"{prompt}\n{prompt}")
        self.assertNotEqual(multiple.returncode, 0)
        self.assertEqual(multiple.stdout, "")

        projection["patches"][0]["patch"] = "a10 -    return -1\na11 +    return 1\n"
        prompt = "Review the assigned files for material defects.\n" + json.dumps(
            projection
        )
        result = self.invoke("exec", "--json", "-", prompt=prompt)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        self.assertNotIn("return -1", result.stderr)

    def test_unsupported_command_cannot_emit_a_verdict(self):
        result = self.invoke("app-server")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")


class PullScopeTest(unittest.TestCase):
    def setUp(self):
        with tempfile.TemporaryDirectory() as tmp:
            config = Path(tmp) / "config.json"
            config.write_text(json.dumps(config_data()), encoding="utf-8")
            self.config = review.load_config(config)

    def test_same_repo_open_pull_binds_both_shas(self):
        pull = review.parse_pull(pull_data(), self.config, NUMBER)
        self.assertEqual((pull.base, pull.head, pull.number), (BASE, HEAD, NUMBER))

    def test_refuses_fork_closed_draft_and_wrong_base(self):
        alternatives = [
            (
                "fork",
                lambda doc: doc["head"]["repo"].update(
                    id=74, full_name="external/fork"
                ),
            ),
            ("public target", lambda doc: doc["base"]["repo"].update(private=False)),
            ("closed", lambda doc: doc.update(state="closed")),
            ("draft", lambda doc: doc.update(draft=True)),
            ("wrong base", lambda doc: doc["base"].update(ref="other")),
            ("malformed SHA", lambda doc: doc["head"].update(sha="topic")),
            ("wrong number", lambda doc: doc.update(number=NUMBER + 1)),
        ]
        for case, alter in alternatives:
            with self.subTest(case=case):
                doc = pull_data()
                alter(doc)
                with self.assertRaises(ValueError):
                    review.parse_pull(doc, self.config, NUMBER)


class ControlBoundaryTest(unittest.TestCase):
    def test_internal_repo_cannot_authorize_private_inputs(self):
        config = review.Config(CONTROL, TARGET, "main", "gpt-5.4", True)
        repo = {
            "id": 73,
            "full_name": TARGET,
            "visibility": "internal",
            "private": True,
            "archived": False,
            "disabled": False,
        }
        with patch.object(review, "github_json", return_value=repo) as api:
            with self.assertRaisesRegex(review.Refused, "active and private"):
                review.lookup(config, NUMBER, "test-key")
        api.assert_called_once_with(f"repos/{TARGET}", "test-key")

    def test_paid_rerun_or_superseded_control_commit_is_refused(self):
        config = review.Config(CONTROL, TARGET, "main", "gpt-5.4", True)
        with (
            patch.dict(os.environ, {"GITHUB_RUN_ATTEMPT": "2"}),
            patch.object(review, "github_json") as api,
        ):
            with self.assertRaisesRegex(review.Refused, "fresh run"):
                review.verify_control(config)
            api.assert_not_called()
        repo = {
            "full_name": CONTROL,
            "visibility": "private",
            "private": True,
            "archived": False,
            "disabled": False,
            "default_branch": "main",
        }
        with (
            patch.dict(
                os.environ,
                {
                    "GITHUB_RUN_ATTEMPT": "1",
                    "GITHUB_REF": "refs/heads/main",
                    "GITHUB_WORKFLOW_SHA": BASE,
                    "REVKIT_CONTROL_TOKEN": "test-key",
                },
            ),
            patch.object(
                review, "github_json", side_effect=[repo, {"object": {"sha": HEAD}}]
            ),
        ):
            with self.assertRaises(review.Stale):
                review.verify_control(config)


class ReviewReportTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.git_env = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.root),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_AUTHOR_NAME": "Synthetic",
            "GIT_AUTHOR_EMAIL": "synthetic@example.invalid",
            "GIT_COMMITTER_NAME": "Synthetic",
            "GIT_COMMITTER_EMAIL": "synthetic@example.invalid",
        }
        self.git("init", "-q", "--initial-branch=main", "--template=")
        source = self.root / "example.py"
        source.write_text("def example():\n    return 1\n", encoding="utf-8")
        self.git("add", "example.py")
        self.git("commit", "-qm", "synthetic base")
        self.base = self.git("rev-parse", "HEAD")
        source.write_text("def example():\n    return -1\n", encoding="utf-8")
        self.git("add", "example.py")
        self.git("commit", "-qm", "synthetic head")
        self.head = self.git("rev-parse", "HEAD")
        self.plan = {
            "kind": "plan",
            "schema_version": 1,
            "trusted_base": self.base,
            "comparison": {
                "base": self.base,
                "requested_base": self.base,
                "head": self.head,
            },
            "unit": ["example.py"],
        }
        config = self.root / "config.json"
        config.write_text(json.dumps(config_data()), encoding="utf-8")
        self.config = review.load_config(config)

    def git(self, *args):
        return subprocess.check_output(
            ["git", *args],
            cwd=self.root,
            env=self.git_env,
            text=True,
            timeout=5,
        ).strip()

    def clean_report(self):
        return {
            **self.plan,
            "kind": "review",
            "status": "clean",
            "coverage": {"example.py": "settled_no_findings"},
            "findings": [],
        }

    def test_bound_clean_report_requires_all_selected_files_settled(self):
        report = self.clean_report()
        outcome = review.review_outcome(0, report, self.plan)
        self.assertEqual(
            (outcome["status"], outcome["selected"], outcome["settled"]),
            ("clean", 1, 1),
        )
        report["coverage"] = {"example.py": "unsettled"}
        with self.assertRaises(review.Refused):
            review.review_outcome(0, report, self.plan)

    def test_unreadable_or_foreign_report_cannot_be_clean(self):
        documents = [
            None,
            self.clean_report() | {"kind": "plan"},
            self.clean_report() | {"status": "foreign"},
            self.clean_report()
            | {
                "comparison": dict(self.plan["comparison"], head=self.base),
            },
        ]
        for document in documents:
            with self.subTest(document=document):
                with self.assertRaises(review.Refused):
                    review.review_outcome(0, document, self.plan)

    def test_partial_and_quota_outcomes_do_not_become_clean(self):
        report = self.clean_report() | {"coverage": {"example.py": "unsettled"}}
        for status, exit_code in (("incomplete", 3), ("unavailable", 6)):
            with self.subTest(status=status):
                outcome = review.review_outcome(
                    exit_code, report | {"status": status}, self.plan
                )
                self.assertEqual(outcome["status"], status)
                self.assertEqual(outcome["settled"], 0)
                self.assertNotIn(
                    "review: clean", review.make_summary(status, "", outcome)
                )

    def test_trusted_base_checks_refuse_before_review(self):
        pull = review.Pull(self.base, self.head, NUMBER)
        configured = self.plan | {"checks": [{"name": "requires_project_execution"}]}
        with self.assertRaisesRegex(review.Refused, "does not run them"):
            review.plan_bound(configured, pull, self.base)

    def test_summary_escapes_reviewer_controlled_text(self):
        note = "<img src=x> [link](https://example.invalid) & `inline`\n# injected"
        finding = {
            "path": "example.py",
            "side": "head",
            "commit": self.head,
            "line": 2,
            "severity": "P2",
            "note": note,
        }
        report = self.clean_report() | {
            "status": "findings",
            "coverage": {"example.py": "settled_with_findings"},
            "findings": [finding],
        }
        outcome = review.review_outcome(2, report, self.plan)
        self.assertEqual(outcome["status"], "findings")
        summary = review.make_summary("findings", "Completed", outcome)
        self.assertIn("example.py", summary)
        self.assertIn("P2", summary)
        self.assertNotIn("<img src=x>", summary)
        self.assertNotIn("\n# injected", summary)
        preformatted = summary.split("<pre>\n", 1)[1].split("\n</pre>", 1)[0]
        self.assertIn("&lt;img src=x&gt;", preformatted)
        self.assertIn(
            "[link](https://example.invalid) &amp; `inline` # injected", preformatted
        )

    def test_prepared_local_comparison_plans_runs_and_publishes(self):
        scratch = self.root / "scratch"
        scratch.mkdir()
        summary = self.root / "summary.md"
        pull = review.parse_pull(pull_data(self.base, self.head), self.config, NUMBER)
        revkit = self.root / "revkit"
        admission = {"status": "admitted", "changed_lines": 2, "prompt_bytes": 800}
        plan = self.plan | {
            "admission": admission,
            "checks": [],
            "capacity": {
                "units": [{"paths": ["example.py"], "admission": admission}],
                "unassigned_selected_paths": [],
            },
            "files": [{"path": "example.py", "scope": {"status": "selected"}}],
        }
        codex = self.root / "codex"
        codex.write_text(
            "#!/usr/bin/env python3\n"
            "import os, sys\n"
            "assert sys.argv[1:] == ['login', '--with-api-key']\n"
            "assert not {'REVKIT_TARGET_TOKEN', 'REVKIT_CONTROL_TOKEN', 'GH_TOKEN', 'GITHUB_TOKEN', 'OPENAI_API_KEY'} & os.environ.keys()\n"
            "assert sys.stdin.read() == 'synthetic-key\\n'\n",
            encoding="utf-8",
        )
        codex.chmod(0o700)
        # Use a real child to check captured stdout, argument binding, working
        # tree isolation and environment handoff, without involving a model.
        revkit.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, subprocess, sys\n"
            "from pathlib import Path\n"
            f"base, head = {self.base!r}, {self.head!r}\n"
            "args = sys.argv[1:]\n"
            "assert not {'REVKIT_TARGET_TOKEN', 'REVKIT_CONTROL_TOKEN', 'GH_TOKEN', 'GITHUB_TOKEN', 'OPENAI_API_KEY'} & os.environ.keys()\n"
            "repo = args[args.index('--repo') + 1]\n"
            "assert not (Path(repo) / 'example.py').exists()\n"
            "assert subprocess.check_output(['git', '-C', repo, 'merge-base', base, head], text=True).strip() == base\n"
            "assert args[args.index('--base') + 1] == base and args[args.index('--head') + 1] == head\n"
            f"plan, report = {plan!r}, {self.clean_report()!r}\n"
            "assert args[0] in {'plan', 'review'}\n"
            "if args[0] == 'review':\n"
            "    assert args[args.index('--context') + 1] == 'diff' and '--run-checks' not in args\n"
            "print(json.dumps(plan if args[0] == 'plan' else report))\n",
            encoding="utf-8",
        )
        revkit.chmod(0o700)

        def fetch_local(repo, config, pinned, token):
            self.assertEqual(pinned, pull)
            subprocess.run(
                ["git", "clone", "--quiet", "--no-checkout", str(self.root), str(repo)],
                check=True,
                env=self.git_env,
                timeout=5,
            )

        with (
            patch.dict(
                os.environ,
                {
                    "REVKIT_BIN": str(revkit),
                    "CODEX_BIN": str(codex),
                    "GITHUB_STEP_SUMMARY": str(summary),
                    "REVKIT_TARGET_TOKEN": "synthetic-token",
                    "OPENAI_API_KEY": "synthetic-key",
                    "REVKIT_CONTROL_TOKEN": "synthetic-control-key",
                    "GH_TOKEN": "synthetic-gh-token",
                    "GITHUB_TOKEN": "synthetic-job-token",
                },
            ),
            patch.object(review, "lookup", return_value=pull),
            patch.object(review, "verify_control"),
            patch.object(
                review,
                "fetch_pull",
                side_effect=fetch_local,
            ),
        ):
            review.prepare(scratch, self.config, "review", str(NUMBER))
            review.run_review(scratch, self.config, "review")
            self.assertEqual(review.publish(scratch, self.config, "review"), 0)
        self.assertIn("clean", summary.read_text(encoding="utf-8").lower())

    def test_movement_during_fetch_cannot_authorize_a_review(self):
        scratch = self.root / "scratch"
        scratch.mkdir()
        self.git("commit", "--allow-empty", "-qm", "synthetic movement")
        moved = self.git("rev-parse", "HEAD")
        before = review.parse_pull(pull_data(self.base, self.head), self.config, NUMBER)
        after = review.parse_pull(pull_data(self.base, moved), self.config, NUMBER)
        with (
            patch.dict(
                os.environ,
                {
                    "REVKIT_TARGET_TOKEN": "synthetic-token",
                },
            ),
            patch.object(review, "lookup", side_effect=[before, after]),
            patch.object(review, "verify_control"),
            patch.object(
                review,
                "fetch_pull",
            ),
        ):
            with self.assertRaises(review.Refused):
                review.prepare(scratch, self.config, "review", str(NUMBER))
        self.assertFalse((scratch / "input.json").exists())

    def test_changed_pr_after_planning_is_not_sent_to_the_model(self):
        scratch = self.root / "scratch"
        scratch.mkdir()
        (scratch / "home").mkdir()
        (scratch / "input.json").write_text(
            json.dumps({"base": self.base, "head": self.head, "number": NUMBER}),
            encoding="utf-8",
        )
        admission = {"status": "admitted", "changed_lines": 2, "prompt_bytes": 800}
        plan = self.plan | {
            "admission": admission,
            "checks": [],
            "capacity": {
                "units": [{"paths": ["example.py"], "admission": admission}],
                "unassigned_selected_paths": [],
            },
        }
        with (
            patch.dict(
                os.environ,
                {
                    "REVKIT_BIN": "/synthetic/revkit",
                    "CODEX_BIN": "/synthetic/codex",
                    "REVKIT_TARGET_TOKEN": "test-token",
                    "OPENAI_API_KEY": "test-key",
                },
            ),
            patch.object(review, "git", return_value=self.base),
            patch.object(review, "verify_control"),
            patch.object(
                review, "lookup", return_value=review.Pull(self.base, BASE, NUMBER)
            ),
            patch.object(
                review,
                "run",
                side_effect=[
                    subprocess.CompletedProcess([], 0, json.dumps(plan).encode(), b""),
                    subprocess.CompletedProcess([], 0, b"", b""),
                ],
            ) as run,
        ):
            with self.assertRaisesRegex(review.Stale, "before inference"):
                review.run_review(scratch, self.config, "review")
        self.assertEqual(run.call_count, 2)
        self.assertFalse((scratch / "outcome.json").exists())

    def test_path_display_distinguishes_truncated_and_control_character_paths(self):
        prefix = "p" * 520
        self.assertNotEqual(
            review.display_path(prefix + "1"), review.display_path(prefix + "2")
        )
        self.assertIn("path SHA-256", review.display_path(prefix + "1"))
        self.assertNotEqual(review.display_path("a\nb"), review.display_path("a b"))
        self.assertIn(r"\nb", review.display_path("a\nb"))

    def test_publish_withholds_completed_report_when_either_ref_moves(self):
        scratch = self.root / "scratch"
        scratch.mkdir()
        summary = self.root / "summary.md"
        pinned = pull_data(self.base, self.head)
        pull = review.parse_pull(pinned, self.config, NUMBER)
        self.git("commit", "--allow-empty", "-qm", "synthetic movement")
        moved = self.git("rev-parse", "HEAD")
        (scratch / "input.json").write_text(
            json.dumps({"base": self.base, "head": self.head, "number": NUMBER}),
            encoding="utf-8",
        )
        note = "sentinel-reviewer-text"
        (scratch / "outcome.json").write_text(
            json.dumps(
                {
                    "status": "findings",
                    "selected": 1,
                    "settled": 1,
                    "base": self.base,
                    "head": self.head,
                    "merge_base": self.base,
                    "findings": [
                        {
                            "path": "example.py",
                            "line": 2,
                            "side": "head",
                            "commit": self.head,
                            "severity": "P2",
                            "note": note,
                        }
                    ],
                }
            ),
            encoding="utf-8",
        )
        with (
            patch.dict(
                os.environ,
                {
                    "GITHUB_STEP_SUMMARY": str(summary),
                    "REVKIT_TARGET_TOKEN": "synthetic-token",
                },
            ),
            patch.object(review, "lookup", return_value=pull),
            patch.object(review, "verify_control"),
        ):
            self.assertEqual(review.publish(scratch, self.config, "review"), 0)
        self.assertIn(note, summary.read_text(encoding="utf-8"))

        for case, metadata in [
            ("base", pull_data(moved, self.head)),
            ("head", pull_data(self.base, moved)),
        ]:
            with self.subTest(case=case):
                summary.unlink()
                latest = review.parse_pull(metadata, self.config, NUMBER)
                with (
                    patch.dict(
                        os.environ,
                        {
                            "GITHUB_STEP_SUMMARY": str(summary),
                            "REVKIT_TARGET_TOKEN": "synthetic-token",
                        },
                    ),
                    patch.object(review, "lookup", return_value=latest),
                    patch.object(review, "verify_control"),
                ):
                    self.assertEqual(review.publish(scratch, self.config, "review"), 1)
                content = summary.read_text(encoding="utf-8")
                self.assertIn("stale", content.lower())
                self.assertNotIn(note, content)
