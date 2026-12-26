"""Stage administrator-owned service definitions without installing or starting them."""

from __future__ import annotations

import argparse
import os
import plistlib
import pwd
import re
import shlex
import stat
import subprocess
import sys
import tempfile
from dataclasses import dataclass, replace
from pathlib import Path

from intake import Refused, positive_id

ACCOUNT = re.compile(r"[A-Za-z_][A-Za-z0-9_-]*")
ABSOLUTE_PATH = re.compile(r"(?:/[A-Za-z0-9_.-]+)+")
PLATFORM = {"darwin": "macOS (launchd)", "linux": "Linux (systemd)"}
MODULES = (
    "controller.py",
    "github_app.py",
    "handoff.py",
    "intake.py",
    "receiver.py",
    "review_helper.py",
    "reviewer.py",
    "worker.py",
    "worker_service.py",
)


def account(name: str) -> pwd.struct_passwd:
    if not ACCOUNT.fullmatch(name):
        raise Refused(
            "Use a local account name containing only letters, digits, underscores or hyphens."
        )
    try:
        entry = pwd.getpwnam(name)
    except KeyError:
        raise Refused(
            f"Create the dedicated local account {name!r} before continuing."
        ) from None
    if entry.pw_name != name or entry.pw_uid == 0:
        raise Refused("Use separate non-root local accounts.")
    return entry


def service_path(value: str) -> Path:
    path = Path(value)
    if (
        not ABSOLUTE_PATH.fullmatch(value)
        or path.as_posix() != value
        or ".." in path.parts
    ):
        raise Refused(
            "Use a canonical absolute service path without spaces or shell metacharacters."
        )
    return path


def path_arg(value: str) -> Path:
    try:
        return service_path(value)
    except Refused as error:
        raise argparse.ArgumentTypeError(str(error)) from None


@dataclass(frozen=True)
class ServicePlan:
    runtime: Path
    python: Path
    git: Path
    bundle: Path
    app_key: Path
    app_id: int
    port: int
    controller: pwd.struct_passwd
    reviewer: pwd.struct_passwd

    def __post_init__(self) -> None:
        for path in (self.runtime, self.python, self.git, self.bundle, self.app_key):
            service_path(str(path))
        service_path(self.controller.pw_dir)
        if (
            not ACCOUNT.fullmatch(self.controller.pw_name)
            or self.controller.pw_uid <= 0
            or self.reviewer.pw_uid <= 0
            or self.controller.pw_uid == self.reviewer.pw_uid
        ):
            raise Refused("Use different non-root controller and reviewer accounts.")
        positive_id(self.app_id)
        if not 1024 <= self.port <= 65535:
            raise Refused("Use an unprivileged loopback port from 1024 through 65535.")

    def installer_command(self) -> str:
        return shlex.join(
            [
                "sudo",
                str(self.python),
                "-EsB",
                str(self.runtime / "worker_service.py"),
                "--controller",
                self.controller.pw_name,
                "--reviewer",
                self.reviewer.pw_name,
                "--bundle",
                str(self.bundle),
                "--app-key-file",
                str(self.app_key),
                "--app-id",
                str(self.app_id),
                "--port",
                str(self.port),
                "--git",
                str(self.git),
            ]
        )

    def commands(self) -> dict[str, list[str]]:
        shared = [
            "--state-dir",
            str(self.bundle / "queue"),
            "--config",
            str(self.bundle / "allowlist.json"),
        ]
        python = [str(self.python), "-EsuB"]
        return {
            "receiver": [
                *python,
                str(self.runtime / "receiver.py"),
                *shared,
                "--port",
                str(self.port),
                "--secret-file",
                str(self.bundle / "webhook-secret"),
            ],
            "controller": [
                *python,
                str(self.runtime / "controller.py"),
                "--watch",
                *shared,
                "--app-id",
                str(self.app_id),
                "--app-key-file",
                str(self.app_key),
                "--git",
                str(self.git),
                "--reviewer-helper",
                str(self.runtime / "review"),
                "--reviewer-uid",
                str(self.reviewer.pw_uid),
            ],
        }


def service_files(plan: ServicePlan, platform: str) -> dict[str, bytes]:
    files = {}
    for role, argv in plan.commands().items():
        if platform == "darwin":
            label = f"org.revkit.worker.{role}"
            files[f"{label}.plist"] = plistlib.dumps(
                {
                    "Label": label,
                    "UserName": plan.controller.pw_name,
                    "ProgramArguments": [
                        # launchd must not open paths in a lower-privilege user's directory.
                        # Redirect after the service runs as UserName; no config is shell-sourced.
                        "/bin/sh",
                        "-c",
                        'exec "$@" >> "$0" 2>&1',
                        str(plan.bundle / f"{role}.log"),
                        *argv,
                    ],
                    "WorkingDirectory": "/",
                    "EnvironmentVariables": {
                        "HOME": plan.controller.pw_dir,
                        "PATH": os.defpath,
                    },
                    "Umask": 0o077,
                    "Disabled": True,
                    "RunAtLoad": True,
                    "KeepAlive": False,
                }
            )
        elif platform == "linux":
            # The constructor restricts all configurable ExecStart tokens to safe characters.
            # NoNewPrivileges would prevent the controller's existing narrow sudo handoff.
            network = (
                "Wants=network-online.target\nAfter=network-online.target\n"
                if role == "controller"
                else ""
            )
            files[f"revkit-worker-{role}.service"] = (
                f"[Unit]\nDescription=RevKit worker {role}\n{network}\n"
                f"[Service]\nType=simple\nUser={plan.controller.pw_uid}\n"
                f"WorkingDirectory=/\nEnvironment=HOME={plan.controller.pw_dir}\n"
                f"UMask=0077\nRestart=no\nKillMode=mixed\nExecStart={' '.join(argv)}\n\n"
                "[Install]\nWantedBy=multi-user.target\n"
            ).encode()
        else:
            raise Refused("Service staging supports macOS launchd and Linux systemd.")
    return files


def refuse_macos_acl_grants(paths: list[Path]) -> None:
    if sys.platform != "darwin":
        return
    try:
        acl = subprocess.run(
            ["/bin/ls", "-lde", *map(str, paths)],
            env={"LC_ALL": "C"},
            check=True,
            capture_output=True,
            timeout=5,
        ).stdout
    except (OSError, subprocess.SubprocessError):
        raise Refused(
            "Could not verify macOS ACLs on the selected files and directories."
        ) from None
    if re.search(rb"(?m)^[ \t]+\d+:[ \t]+[^\r\n]*[ \t]allow[ \t]", acl):
        raise Refused("Use worker paths with no macOS ACL allow entries.")


def _admin_directories(path: Path) -> None:
    for directory in (path, *path.parents):
        info = directory.stat()
        if (
            info.st_uid != 0
            or info.st_mode & 0o022
            or not stat.S_ISDIR(info.st_mode)
            or (os.geteuid() != 0 and os.access(directory, os.W_OK))
        ):
            raise Refused(
                "The installed files and their parent directories must be administrator-controlled."
            )


def _admin_file(path: Path) -> os.stat_result:
    info = path.lstat()
    if (
        info.st_uid != 0
        or info.st_mode & 0o022
        or not stat.S_ISREG(info.st_mode)
        or (os.geteuid() != 0 and os.access(path, os.W_OK))
    ):
        raise Refused(
            "Use administrator-owned regular files that the controller cannot modify."
        )
    return info


def admin_program(path: Path) -> Path:
    if not path.is_absolute():
        raise Refused(
            "Use absolute paths to administrator-installed Python, Git and RevKit binaries."
        )
    resolved = service_path(str(path.resolve(strict=True)))
    _admin_directories(resolved.parent)
    if not _admin_file(resolved).st_mode & 0o111 or not os.access(resolved, os.X_OK):
        raise Refused(
            "Use executable, administrator-installed Python, Git and RevKit binaries."
        )
    refuse_macos_acl_grants([resolved, *resolved.parents])
    return resolved


def check_runtime(runtime: Path) -> None:
    if runtime.resolve(strict=True) != runtime:
        raise Refused("Use the non-symlink location of the installed worker runtime.")
    _admin_directories(runtime)
    files = [runtime / name for name in (*MODULES, "review")]
    for path in files:
        _admin_file(path)
    refuse_macos_acl_grants([*files, runtime, *runtime.parents])


def stage_services(plan: ServicePlan, platform: str) -> Path:
    if os.getuid() != 0 or os.geteuid() != 0:
        raise Refused("Run the installed service staging command as an administrator.")
    runtime = plan.runtime
    check_runtime(runtime)
    stage = runtime / "services"
    if os.path.lexists(stage):
        raise Refused(
            "Archive the prior administrator-owned services directory before restaging."
        )
    plan = replace(plan, python=admin_program(plan.python), git=admin_program(plan.git))
    files = service_files(plan, platform)
    with tempfile.TemporaryDirectory(prefix=".services-", dir=runtime) as pending:
        directory = Path(pending)
        for name, data in files.items():
            fd = os.open(directory / name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644)
            with os.fdopen(fd, "wb") as stream:
                stream.write(data)
        directory.chmod(0o755)
        # A complete pair becomes visible together. Another staged pair is nonempty
        # and cannot be replaced by this rename.
        directory.rename(stage)
    return stage


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--controller", required=True)
    parser.add_argument("--reviewer", required=True)
    parser.add_argument("--bundle", required=True, type=path_arg)
    parser.add_argument("--app-key-file", required=True, type=path_arg)
    parser.add_argument("--app-id", required=True, type=int)
    parser.add_argument("--port", required=True, type=int)
    parser.add_argument("--git", required=True, type=path_arg)
    args = parser.parse_args()
    try:
        plan = ServicePlan(
            Path(__file__).absolute().parent,
            Path(sys.executable),
            args.git,
            args.bundle,
            args.app_key_file,
            args.app_id,
            args.port,
            account(args.controller),
            account(args.reviewer),
        )
        stage = stage_services(plan, sys.platform)
    except Refused as error:
        print(f"Service staging refused: {error}", file=sys.stderr)
        return 1
    except OSError:
        print(
            "Could not stage services. Check the root-owned runtime and whether its services directory already exists.",
            file=sys.stderr,
        )
        return 1
    print(
        f"Staged inactive service definitions in {stage}. No service manager was changed."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
