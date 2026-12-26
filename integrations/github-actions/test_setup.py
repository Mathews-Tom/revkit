import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest


# Use real Git in a disposable checkout. The fake gh serves only the expected
# read requests, and deliberately has no access to the operator's credentials.
GH = """#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys

args = sys.argv[1:]
if len(args) != 6 or args[:5] != ['api', '--hostname', 'github.com', '--method', 'GET']:
    sys.exit('only github.com GET requests are allowed')
responses = json.loads(Path(os.environ['MOCK_GITHUB']).read_text())
if args[5] not in responses:
    sys.exit('unexpected GitHub endpoint')
print(json.dumps(responses[args[5]]))
"""

BUNDLE = {
    "workflow.yml": (
        ".github/workflows/revkit-pr-review.yml",
        b"name: RevKit fixture\n",
        0o644,
    ),
    "review.py": (".revkit-actions/review.py", b"# review runtime fixture\n", 0o644),
    "openrouter_smoke.py": (
        ".revkit-actions/openrouter_smoke.py",
        b"# synthetic OpenRouter smoke fixture\n",
        0o644,
    ),
    "openrouter_review.py": (
        ".revkit-actions/openrouter_review.py",
        b"# OpenRouter review route fixture\n",
        0o644,
    ),
    "fixture_codex.py": (
        ".revkit-actions/fixture_codex.py",
        b"#!/usr/bin/env python3\n",
        0o755,
    ),
}
CONFIG = ".revkit-actions/config.json"
APPROVE = "another-org/TARGET\nrelease/allowed\ngpt-5.4\ny\n"
EXPECTED_CONFIG = {
    "control_repository": "Control-Org/Review-Control",
    "target_repository": "Another-Org/Target",
    "base_branch": "release/allowed",
    "model": "gpt-5.4",
    "enabled": False,
}


class SetupWizardTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.checkout = self.root / "control checkout"
        self.checkout.mkdir()
        self.bundle = self.root / "bundle"
        self.bundle.mkdir()
        shutil.copyfile(Path(__file__).with_name("setup.py"), self.bundle / "setup.py")
        for source, (_, content, mode) in BUNDLE.items():
            path = self.bundle / source
            path.write_bytes(content)
            path.chmod(mode)
        mock_gh = self.root / "gh"
        mock_gh.write_text(GH)
        mock_gh.chmod(0o755)
        self.mock_responses = self.root / "responses.json"
        self.responses = {
            "repos/control-org/review-control": {
                "full_name": "Control-Org/Review-Control",
                "private": True,
                "visibility": "private",
                "archived": False,
                "disabled": False,
                "default_branch": "production",
                "permissions": {"admin": True},
            },
            "repos/Control-Org/Review-Control/branches/production": {
                "name": "production"
            },
            "repos/Control-Org/Review-Control/actions/permissions": {"enabled": True},
            "repos/another-org/TARGET": {
                "full_name": "Another-Org/Target",
                "private": True,
                "visibility": "private",
                "archived": False,
                "disabled": False,
                "default_branch": "development",
            },
            "repos/Another-Org/Target/branches/release%2Fallowed": {
                "name": "release/allowed"
            },
        }
        home = self.root / "home"
        home.mkdir()
        self.env = {
            "PATH": os.pathsep.join(
                (str(self.root), str(Path(sys.executable).parent), os.defpath)
            ),
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home),
            "MOCK_GITHUB": str(self.mock_responses),
        }
        self.git("init", "--quiet")
        self.git(
            "remote",
            "add",
            "origin",
            "https://github.com/control-org/review-control.git",
        )

    def git(self, *args):
        return subprocess.run(
            ["git", *args],
            cwd=self.checkout,
            env=self.env,
            capture_output=True,
            check=True,
            timeout=5,
        )

    def run_wizard(self, reply=APPROVE, checkout=None):
        self.mock_responses.write_text(json.dumps(self.responses))
        return subprocess.run(
            [
                sys.executable,
                str(self.bundle / "setup.py"),
                str(checkout or self.checkout),
            ],
            input=reply,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=15,
        )

    def working_paths(self):
        return {
            str(path.relative_to(self.checkout))
            for path in self.checkout.rglob("*")
            if path.relative_to(self.checkout).parts[0] != ".git"
        }

    def test_decline_blank_or_eof_leaves_checkout_untouched(self):
        for confirmation in ("no\n", "\n", ""):
            with self.subTest(confirmation=confirmation):
                result = self.run_wizard(APPROVE.removesuffix("y\n") + confirmation)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Cancelled", result.stderr)
                self.assertFalse(self.working_paths())
                self.assertFalse((self.checkout / ".git/index").exists())

    def test_install_and_rerun_preserve_contents_mode_and_index(self):
        first = self.run_wizard()
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertIn("Added 6 file(s)", first.stdout)
        self.assertIn("REVKIT_TARGET_TOKEN", first.stdout)
        self.assertIn("OPENAI_API_KEY", first.stdout)
        self.assertIn("OPENROUTER_API_KEY", first.stdout)
        self.assertIn("OPENROUTER_REVIEW_API_KEY", first.stdout)
        self.assertEqual(
            self.working_paths(),
            {
                ".github",
                ".github/workflows",
                ".revkit-actions",
                CONFIG,
                *(destination for destination, _, _ in BUNDLE.values()),
            },
        )
        config_path = self.checkout / CONFIG
        self.assertEqual(json.loads(config_path.read_bytes()), EXPECTED_CONFIG)
        for destination, content, mode in BUNDLE.values():
            installed = self.checkout / destination
            self.assertEqual(installed.read_bytes(), content)
            self.assertEqual(stat.S_IMODE(installed.stat().st_mode), mode)

        date = (1_600_000_000_000_000_000,) * 2
        paths = [
            config_path,
            *(self.checkout / destination for destination, _, _ in BUNDLE.values()),
        ]
        for path in paths:
            os.utime(path, ns=date)
        second = self.run_wizard()
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertIn("Added 0 file(s)", second.stdout)
        self.assertTrue(all(path.stat().st_mtime_ns == date[0] for path in paths))
        self.assertFalse((self.checkout / ".git/index").exists())

    def test_enabled_config_conflict_refuses_all_additions(self):
        config_path = self.checkout / CONFIG
        config_path.parent.mkdir()
        original = (
            json.dumps({**EXPECTED_CONFIG, "enabled": True}, indent=2).encode() + b"\n"
        )
        config_path.write_bytes(original)
        result = self.run_wizard()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(CONFIG, result.stderr)
        self.assertEqual(config_path.read_bytes(), original)
        self.assertEqual(self.working_paths(), {".revkit-actions", CONFIG})

    def test_changed_model_cannot_regenerate_existing_config(self):
        first = self.run_wizard()
        self.assertEqual(first.returncode, 0, first.stderr)
        config_path = self.checkout / CONFIG
        original = config_path.read_bytes()
        result = self.run_wizard(APPROVE.replace("gpt-5.4", "gpt-5.3-codex"))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(CONFIG, result.stderr)
        self.assertEqual(config_path.read_bytes(), original)

    def test_symlink_ancestor_refused_without_partial_install(self):
        external = self.root / "external"
        external.mkdir()
        link = self.checkout / ".revkit-actions"
        link.symlink_to(external, target_is_directory=True)
        result = self.run_wizard()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(".revkit-actions/review.py", result.stderr)
        self.assertEqual(self.working_paths(), {".revkit-actions"})
        self.assertEqual(list(external.iterdir()), [])

    def test_symlink_target_refused_even_with_identical_contents(self):
        _, content, _ = BUNDLE["review.py"]
        external = self.root / "outside.py"
        external.write_bytes(content)
        link = self.checkout / ".revkit-actions/review.py"
        link.parent.mkdir()
        link.symlink_to(external)
        result = self.run_wizard()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(".revkit-actions/review.py", result.stderr)
        self.assertEqual(
            self.working_paths(), {".revkit-actions", ".revkit-actions/review.py"}
        )
        self.assertTrue(link.is_symlink())
        self.assertEqual(external.read_bytes(), content)

    def test_symlink_checkout_refused(self):
        link = self.root / "link"
        link.symlink_to(self.checkout, target_is_directory=True)
        result = self.run_wizard(checkout=link)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("physical checkout", result.stderr)
        self.assertFalse(self.working_paths())

    def test_different_origin_push_repository_refused(self):
        self.git(
            "remote",
            "set-url",
            "--push",
            "origin",
            "git@github.com:control-org/different.git",
        )
        result = self.run_wizard()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Origin fetch and push", result.stderr)
        self.assertFalse(self.working_paths())

    def test_insufficient_control_and_target_access_refused(self):
        for endpoint, field, invalid, expected in (
            (
                "repos/control-org/review-control",
                "permissions",
                {"admin": False},
                "must administer",
            ),
            (
                "repos/Control-Org/Review-Control/actions/permissions",
                "enabled",
                False,
                "must be enabled",
            ),
            ("repos/another-org/TARGET", "visibility", "internal", "must be private"),
            (
                "repos/Another-Org/Target/branches/release%2Fallowed",
                "name",
                "another-branch",
                "exact target base",
            ),
        ):
            with self.subTest(endpoint=endpoint, field=field):
                response = self.responses[endpoint]
                before = response[field]
                response[field] = invalid
                try:
                    result = self.run_wizard()
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(expected, result.stderr)
                    self.assertFalse(self.working_paths())
                finally:
                    response[field] = before


if __name__ == "__main__":
    unittest.main()
