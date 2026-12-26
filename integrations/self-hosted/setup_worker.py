"""Guide self-hosted reviewer account setup without making privileged changes."""

from __future__ import annotations

import argparse
import os
import pwd
import re
import shlex
import subprocess
import sys
from pathlib import Path

from handoff import probe_reviewer
from intake import Refused
from reviewer import MAX_TIMEOUT_SECONDS, PROFILE

ACCOUNT = re.compile(r"[A-Za-z_][A-Za-z0-9_-]*")
INSTALL_PATH = re.compile(r"(?:/[A-Za-z0-9_.-]+)+")
PLATFORM = {"darwin": "macOS (launchd)", "linux": "Linux (systemd)"}
MODULES = ("handoff.py", "intake.py", "review_helper.py", "reviewer.py", "worker.py")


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


def install_dir(value: str) -> Path:
    path = Path(value)
    if (
        not INSTALL_PATH.fullmatch(value)
        or path.as_posix() != value
        or ".." in path.parts
    ):
        raise argparse.ArgumentTypeError(
            "use a canonical absolute install directory without spaces or sudoers metacharacters"
        )
    return path


def guide(
    directory: Path,
    controller: pwd.struct_passwd,
    reviewer: pwd.struct_passwd,
    *,
    python: Path,
    git: Path,
    revkit: Path,
    profile: str,
    timeout: int,
) -> None:
    if not all(path.is_absolute() for path in (python, git, revkit)):
        raise Refused("Use absolute paths for the Python, Git and RevKit executables.")
    if not PROFILE.fullmatch(profile) or not 1 <= timeout <= MAX_TIMEOUT_SECONDS:
        raise Refused("Use a valid RevKit profile and a timeout from 1 to 900 seconds.")
    helper = directory / "review"
    wrapper = shlex.join(
        [
            str(python),
            "-EsB",
            str(directory / "review_helper.py"),
            "--reviewer-uid",
            str(reviewer.pw_uid),
            "--git",
            str(git),
            "--revkit",
            str(revkit),
            "--profile",
            profile,
            "--timeout",
            str(timeout),
        ]
    )
    print("\n2/3 Install the reviewed helper and sudo policy (administrator)")
    print(
        f"Place these source files in {directory} as root-owned mode 0644:\n  "
        + ", ".join(MODULES)
    )
    print(
        "Keep the directory and all ancestors root-owned and not group/other-writable. Use administrator-controlled Python 3.11+, Git and RevKit executables."
    )
    print(
        "Use dedicated non-admin accounts. Keep the reviewer home owned by the reviewer and mode 0700. Configure the chosen harness profile only in that account."
    )
    print(
        f"Install this wrapper as {helper} (root-owned, mode 0755):\n\n#!/bin/sh\nexec {wrapper}\n"
    )
    print(
        "Install the following rule with visudo. Do not grant the controller any other sudo access:\n"
    )
    print(f"# Controller {controller.pw_name}; reviewer {reviewer.pw_name}")
    print(f"Defaults:#{controller.pw_uid} env_reset,!setenv")
    print(f'#{controller.pw_uid} ALL=(#{reviewer.pw_uid}) NOPASSWD: {helper} ""')
    print(
        "\nAs administrator, inspect the controller's effective privileges with "
        f"sudo -l -U {controller.pw_name}. The probe does not audit other grants. "
        "Remove this rule before either account is retired or its UID is reassigned."
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--reviewer", help="name of an existing non-root reviewer account"
    )
    parser.add_argument("--install-dir", type=install_dir, default="/opt/revkit-worker")
    parser.add_argument("--python", type=Path, default=Path("/usr/bin/python3"))
    parser.add_argument("--git", type=Path, default=Path("/usr/bin/git"))
    parser.add_argument(
        "--revkit",
        type=Path,
        help="absolute RevKit executable for the installed wrapper",
    )
    parser.add_argument(
        "--profile", help="reviewer account's explicit RevKit profile name"
    )
    parser.add_argument(
        "--timeout", type=int, default=120, help="review timeout in seconds"
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="only test the installed sudo helper; no Git, harness or network access",
    )
    args = parser.parse_args()
    if args.check and not args.reviewer:
        parser.error("--check requires --reviewer")
    if not args.check and (args.revkit is None or args.profile is None):
        parser.error("guided setup requires --revkit and --profile")
    try:
        platform = PLATFORM.get(sys.platform)
        if platform is None or os.geteuid() == 0 or os.geteuid() != os.getuid():
            raise Refused(
                "Run as the dedicated non-root controller account on macOS or Linux."
            )
        controller = account(pwd.getpwuid(os.geteuid()).pw_name)
        if not args.check:
            print(
                f"1/3 Choose the reviewer account · {platform}\nController: {controller.pw_name} (UID {controller.pw_uid})"
            )
        reviewer = account(
            args.reviewer or input("Existing dedicated reviewer account: ").strip()
        )
        if reviewer.pw_uid == controller.pw_uid:
            raise Refused("Use a reviewer UID different from the controller UID.")
        if not args.check:
            guide(
                args.install_dir,
                controller,
                reviewer,
                python=args.python,
                git=args.git,
                revkit=args.revkit,
                profile=args.profile,
                timeout=args.timeout,
            )
            input(
                "\n3/3 Press Enter when the helper and policy are installed, or Ctrl-C to stop. "
            )
        probe_reviewer(args.install_dir / "review", reviewer.pw_uid)
    except (EOFError, KeyboardInterrupt):
        print("Setup cancelled; no worker service was changed.", file=sys.stderr)
        return 1
    except (Refused, KeyError) as error:
        print(f"Setup refused: {error}", file=sys.stderr)
        return 1
    except (OSError, subprocess.TimeoutExpired):
        print(
            "The sudo probe failed. Check the installed helper path, sudo policy, and private reviewer home.",
            file=sys.stderr,
        )
        return 1
    print(
        f"Confirmed non-interactive sudo to {reviewer.pw_name} (UID {reviewer.pw_uid}). No source was sent or review started."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
