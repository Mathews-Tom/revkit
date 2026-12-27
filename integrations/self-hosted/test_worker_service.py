from __future__ import annotations

import io
import plistlib
import shlex
import stat
import subprocess
import tempfile
import unittest
from contextlib import redirect_stdout
from dataclasses import replace
from pathlib import Path
from typing import TYPE_CHECKING
from unittest.mock import patch

from intake import Refused, load_allowlist, queue_path, read_webhook_secret
from setup_worker import _check_output_directory, configure_service
from test_setup_worker import account
from worker_service import (
    ServicePlan,
    refuse_macos_acl_grants,
    service_files,
    stage_services,
)

if TYPE_CHECKING:
    import pwd


class WorkerServiceTest(unittest.TestCase):
    def setUp(self) -> None:
        self.directory = Path(
            self.enterContext(tempfile.TemporaryDirectory(dir=Path.home()))
        ).resolve()
        self.bundle = self.directory / "worker"
        self.controller: pwd.struct_passwd = account("controller", 29000)
        self.reviewer: pwd.struct_passwd = account("reviewer", 29001)
        self.plan = ServicePlan(
            Path("/opt/revkit-worker"),
            Path("/usr/bin/python3"),
            Path("/usr/bin/git"),
            self.bundle,
            self.directory / "app.pem",
            123,
            18766,
            self.controller,
            self.reviewer,
        )
        self.plan.app_key.touch(mode=0o600)

    def test_launchd_uses_controller_identity_and_separates_credential_paths(
        self,
    ) -> None:
        files = service_files(self.plan, "darwin")
        self.assertEqual(
            set(files),
            {"org.revkit.worker.receiver.plist", "org.revkit.worker.controller.plist"},
        )
        for role, argv in self.plan.commands().items():
            with self.subTest(role=role):
                plist = plistlib.loads(files[f"org.revkit.worker.{role}.plist"])
                self.assertEqual(plist["UserName"], self.controller.pw_name)
                self.assertTrue(plist["Disabled"])
                self.assertFalse(plist["KeepAlive"])
                self.assertEqual(plist["Umask"], 0o077)
                self.assertEqual(
                    plist["ProgramArguments"][3:],
                    [str(self.bundle / f"{role}.log"), *argv],
                )
        receiver = files["org.revkit.worker.receiver.plist"]
        controller = files["org.revkit.worker.controller.plist"]
        self.assertNotIn(str(self.plan.app_key).encode(), receiver)
        self.assertNotIn(b"webhook-secret", controller)
        self.assertIn(b"<string>29001</string>", controller)

    def test_systemd_units_use_non_root_uid_and_the_same_queue(self) -> None:
        files = service_files(self.plan, "linux")
        self.assertEqual(
            set(files),
            {"revkit-worker-receiver.service", "revkit-worker-controller.service"},
        )
        for role, argv in self.plan.commands().items():
            with self.subTest(role=role):
                lines = files[f"revkit-worker-{role}.service"].decode().splitlines()
                self.assertIn("User=29000", lines)
                self.assertIn("UMask=0077", lines)
                self.assertIn("Restart=no", lines)
                (exec_line,) = (
                    line.removeprefix("ExecStart=")
                    for line in lines
                    if line.startswith("ExecStart=")
                )
                args = shlex.split(exec_line)
                self.assertEqual(args, argv)
                self.assertEqual(
                    args[args.index("--state-dir") + 1], str(self.bundle / "queue")
                )
                self.assertEqual(
                    args[args.index("--config") + 1],
                    str(self.bundle / "allowlist.json"),
                )
        controller = files["revkit-worker-controller.service"]
        self.assertIn(b"After=network-online.target", controller)
        self.assertIn(b"KillMode=mixed", controller)
        self.assertNotIn(b"NoNewPrivileges=yes", controller)
        self.assertNotIn(b"--secret-file", controller)

    def test_stager_rejects_unprivileged_or_non_admin_runtime(self) -> None:
        with (
            patch("worker_service.os.geteuid", return_value=29000),
            self.assertRaisesRegex(Refused, "as an administrator"),
        ):
            stage_services(self.plan, "linux")

        self.directory.chmod(0o777)
        with (
            patch("worker_service.os.geteuid", return_value=0),
            patch("worker_service.os.getuid", return_value=0),
            self.assertRaisesRegex(Refused, "administrator-controlled"),
        ):
            stage_services(replace(self.plan, runtime=self.directory), "linux")
        self.assertFalse((self.directory / "services").exists())

    def test_staging_publishes_a_pair_and_does_not_replace_it(self) -> None:
        runtime = self.directory
        plan = replace(self.plan, runtime=runtime)
        resolved = [Path("/usr/bin/python3.13"), Path("/usr/bin/git-real")]
        with (
            patch("worker_service.os.geteuid", return_value=0),
            patch("worker_service.os.getuid", return_value=0),
            patch("worker_service.check_runtime"),
            patch("worker_service.admin_program", side_effect=resolved),
        ):
            stage = stage_services(plan, "linux")
            self.assertEqual(stage, runtime / "services")
            self.assertEqual(
                {path.name for path in stage.iterdir()},
                set(service_files(plan, "linux")),
            )
            controller = stage / "revkit-worker-controller.service"
            unit = controller.read_text()
            self.assertIn("ExecStart=/usr/bin/python3.13 ", unit)
            self.assertIn("--git /usr/bin/git-real ", unit)
            self.assertFalse(list(runtime.glob(".services-*")))
            with self.assertRaisesRegex(Refused, "Archive the prior"):
                stage_services(plan, "linux")
            self.assertEqual(controller.read_text(), unit)

    def test_macos_acl_allows_denials_but_refuses_grants(self) -> None:
        diagnostic = b" 0: group:everyone deny delete\n"
        with (
            patch("worker_service.sys.platform", "darwin"),
            patch("worker_service.subprocess.run") as ls,
        ):
            ls.return_value.stdout = diagnostic
            refuse_macos_acl_grants([self.directory])
            ls.return_value.stdout = diagnostic + b" 1: user:other allow read,write\n"
            with self.assertRaisesRegex(Refused, "no macOS ACL allow entries"):
                refuse_macos_acl_grants([self.directory])

    def test_service_setup_only_writes_private_state_after_confirmation(self) -> None:
        output = io.StringIO()
        for answer in ("n", "y"):
            with (
                self.subTest(answer=answer),
                patch(
                    "builtins.input",
                    side_effect=[
                        "123",
                        str(self.plan.app_key),
                        "111 222 main",
                        "111 222 release",
                        "",
                        "https://review.example.invalid/github",
                        answer,
                    ],
                ),
                patch("setup_worker.GitHubApp.check_key") as key_check,
                patch("setup_worker._rehearse") as rehearsal,
                redirect_stdout(output),
            ):
                args = (
                    self.bundle,
                    self.plan.runtime,
                    self.plan.python,
                    self.plan.git,
                    Path("/opt/revkit"),
                    self.plan.port,
                    self.controller,
                    self.reviewer,
                )
                if answer == "n":
                    with self.assertRaisesRegex(Refused, "No bundle was created"):
                        configure_service(*args)
                    self.assertFalse(self.bundle.exists())
                    continue
                configure_service(*args)
                key_check.assert_called_once()
                rehearsal.assert_called_once_with(
                    Path("/opt/revkit"), self.plan.git, self.plan.python
                )

        self.assertEqual(
            {path.name for path in self.bundle.iterdir()},
            {"allowlist.json", "queue", "webhook-secret"},
        )
        self.assertEqual(stat.S_IMODE(self.bundle.stat().st_mode), 0o700)
        self.assertEqual(
            queue_path(self.bundle / "queue"), self.bundle / "queue" / "queue.sqlite3"
        )
        self.assertEqual(
            load_allowlist(self.bundle / "allowlist.json"),
            {(111, 222): {"main", "release"}},
        )
        secret = read_webhook_secret(self.bundle / "webhook-secret")
        self.assertEqual(len(secret), 64)
        self.assertNotIn(secret.decode("ascii"), output.getvalue())
        self.assertIn("No service was installed or started", output.getvalue())
        setup, _, activation = output.getvalue().partition("Start only the receiver")
        self.assertNotIn("select Pull request", setup)
        self.assertRegex(
            activation,
            r"activate the webhook.*select Pull request.*signed ping received HTTP 204"
            r".*new comparison received HTTP 202 before starting the controller",
        )

    def test_failed_rehearsal_produces_no_bundle(self) -> None:
        with (
            patch(
                "builtins.input",
                side_effect=[
                    "123",
                    str(self.plan.app_key),
                    "111 222 main",
                    "",
                    "https://review.example.invalid/github",
                ],
            ),
            patch("setup_worker.GitHubApp.check_key"),
            patch(
                "setup_worker._rehearse",
                side_effect=subprocess.CalledProcessError(1, "fixture"),
            ),
            redirect_stdout(io.StringIO()),
            self.assertRaises(subprocess.CalledProcessError),
        ):
            configure_service(
                self.bundle,
                self.plan.runtime,
                self.plan.python,
                self.plan.git,
                Path("/opt/revkit"),
                self.plan.port,
                self.controller,
                self.reviewer,
            )
        self.assertFalse(self.bundle.exists())

    def test_output_refuses_world_writable_parent_without_creating_state(self) -> None:
        unsafe = self.directory / "controller-files"
        unsafe.mkdir()
        unsafe.chmod(0o777)
        with self.assertRaises(Refused):
            _check_output_directory(unsafe / "bundle")
        self.assertFalse((unsafe / "bundle").exists())

    def test_scope_rejects_duplicate_rows_before_writing(self) -> None:
        with (
            patch(
                "builtins.input",
                side_effect=[
                    "123",
                    str(self.plan.app_key),
                    "111 222 main",
                    "111 222 main",
                ],
            ),
            patch("setup_worker.GitHubApp.check_key"),
            redirect_stdout(io.StringIO()),
            self.assertRaisesRegex(Refused, "Duplicate"),
        ):
            configure_service(
                self.bundle,
                self.plan.runtime,
                self.plan.python,
                self.plan.git,
                Path("/opt/revkit"),
                self.plan.port,
                self.controller,
                self.reviewer,
            )
        self.assertFalse(self.bundle.exists())


if __name__ == "__main__":
    unittest.main()
