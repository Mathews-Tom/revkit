"""Guide GitHub App and self-hosted advisory worker setup without enabling live traffic."""

from __future__ import annotations

import argparse
import json
import os
import pwd
import secrets
import shlex
import stat
import subprocess
import sys
from pathlib import Path
from urllib.parse import urlsplit

from github_app import GitHubApp, GitHubUnavailable
from handoff import probe_reviewer
from intake import MAX_CONFIG_BYTES, Refused, branch, positive_id
from reviewer import MAX_TIMEOUT_SECONDS, PROFILE
from worker_service import (
    MODULES,
    PLATFORM,
    ServicePlan,
    account,
    admin_program,
    check_runtime,
    path_arg,
    refuse_macos_acl_grants,
    service_path,
)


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
        "Before granting sudo access, independently verify that the installed files, "
        "Python 3.11+, Git and RevKit executables, and their parent directories are "
        "administrator-controlled and not writable by either service account. "
        "On macOS use ls -lde to check for ACLs; use locations without ACL allow entries."
    )
    print(
        "Use dedicated non-admin accounts. Keep the reviewer home owned by the reviewer and mode 0700. "
        "In that account, sign into the approved harness and configure the selected RevKit profile. "
        "This account's subscription or API account pays for reviews; the GitHub App is not a model account."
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


def _check_private_parent(path: Path) -> None:
    parent = path.parent
    if parent.resolve(strict=True) != parent:
        raise Refused(
            "Use trusted, non-symlink parent directories for private worker files."
        )
    for directory in (parent, *parent.parents):
        info = directory.stat()
        if (
            not stat.S_ISDIR(info.st_mode)
            or info.st_uid not in (0, os.geteuid())
            or info.st_mode & 0o022
        ):
            raise Refused("Use parent directories not writable by other accounts.")
    refuse_macos_acl_grants([parent, *parent.parents])


def _check_output_directory(bundle: Path) -> None:
    _check_private_parent(bundle)
    if os.path.lexists(bundle):
        raise Refused(
            "Choose a new service bundle directory; existing files will not be replaced."
        )


def _number(value: str) -> int:
    if not value.isascii() or not value.isdecimal() or len(value) > 19:
        raise Refused(
            "Enter a positive numeric GitHub ID, not a client ID or repository name."
        )
    return positive_id(int(value))


def _allowlist() -> bytes:
    print(
        "Get the installation ID from the App's installation settings URL "
        "(/settings/installations/ID). Get the numeric repository ID with "
        "gh api repos/OWNER/REPO --jq .id."
    )
    entries = []
    seen = set()
    while row := input(
        "Installation ID, repository ID, base branch (blank to finish): "
    ).split():
        if len(row) != 3:
            raise Refused(
                "Enter exactly three values: installation ID, repository ID and base branch."
            )
        scope = (_number(row[0]), _number(row[1]), branch(row[2]))
        if scope in seen:
            raise Refused("Duplicate installation, repository and base branch.")
        seen.add(scope)
        entries.append(
            {
                "installation_id": scope[0],
                "repository_id": scope[1],
                "base_ref": scope[2],
            }
        )
    if not entries:
        raise Refused(
            "Configure at least one installation, repository and base branch."
        )
    config = (json.dumps({"repositories": entries}, indent=2) + "\n").encode("utf-8")
    if len(config) > MAX_CONFIG_BYTES:
        raise Refused("The repository allowlist exceeds its size limit.")
    return config


def _webhook_url(value: str) -> str:
    message = "Use a public HTTPS webhook URL ending in /github, without credentials, query or fragment."
    if any(not char.isascii() or char.isspace() or ord(char) < 32 for char in value):
        raise Refused(message)
    try:
        url = urlsplit(value)
        if (
            url.scheme != "https"
            or not url.hostname
            or url.username is not None
            or url.path != "/github"
            or "?" in value
            or "#" in value
            or "\\" in value
            or url.port == 0
        ):
            raise Refused(message)
    except ValueError:
        raise Refused(message) from None
    return value


def _rehearse(revkit: Path, git: Path, python: Path) -> None:
    subprocess.run(
        [
            str(python),
            "-EsB",
            "-m",
            "unittest",
            "-v",
            "test_handoff.HandoffTest.test_pinned_pack_reaches_real_revkit_without_the_sender_workspace",
            "test_controller.ControllerTest.test_signed_delivery_reaches_advisory_check_via_controller",
        ],
        cwd=Path(__file__).resolve().parent,
        env={
            "PATH": os.defpath,
            "LC_ALL": "C",
            "REVKIT_SELF_HOSTED_E2E_BIN": str(revkit),
            "REVKIT_SELF_HOSTED_E2E_GIT": str(git),
        },
        check=True,
        timeout=45,
    )


def _write_bundle(bundle: Path, allowlist: bytes) -> None:
    bundle.mkdir(mode=0o700)
    (bundle / "queue").mkdir(mode=0o700)
    for name, data in (
        ("allowlist.json", allowlist),
        ("webhook-secret", (secrets.token_hex(32) + "\n").encode("ascii")),
    ):
        fd = os.open(bundle / name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "wb") as stream:
            stream.write(data)


def configure_service(
    bundle: Path,
    runtime: Path,
    python: Path,
    git: Path,
    revkit: Path,
    port: int,
    controller: pwd.struct_passwd,
    reviewer: pwd.struct_passwd,
) -> None:
    print(
        "\nApp/service 1/4 · Create a separate GitHub App with its webhook inactive\n"
        "Open https://github.com/settings/apps/new for a personal App, or go to "
        "organization Settings → Developer settings → GitHub Apps → New GitHub App.\n"
        "Give it a unique name and homepage. Leave user OAuth and device flow off, "
        "uncheck Webhook Active, and select Only on this account.\n"
        "Repository permissions: Contents read, Pull requests read, Checks read/write. "
        "Leave the other permissions unchanged. Use Install App → Only select repositories.\n"
        "In the App settings, Credentials → Key pairs → New key. Store the downloaded "
        "PEM under the controller's private home as an owner-only file (chmod 600). "
        "Do not paste its contents. Do not reuse an existing read-only intake App."
    )
    app_id = _number(input("Numeric App ID from the App settings: ").strip())
    key = service_path(input("Absolute path to the private App PEM: ").strip())
    _check_private_parent(key)
    refuse_macos_acl_grants([key])
    plan = ServicePlan(
        runtime, python, git, bundle, key, app_id, port, controller, reviewer
    )
    GitHubApp(app_id, key).check_key()

    print("\nApp/service 2/4 · Scope repositories and select the HTTPS endpoint")
    allowlist = _allowlist()
    url = _webhook_url(input("HTTPS webhook URL (leave inactive on GitHub): ").strip())
    print(
        f"Configure your HTTPS proxy to send {url} to http://127.0.0.1:{port}/github. "
        "Buffer requests; preserve the original JSON bytes, Content-Length, X-GitHub-Event "
        "and X-Hub-Signature-256; reject bodies larger than 256 KiB."
    )

    print(
        "\nApp/service 3/4 · Run an offline synthetic review and webhook rehearsal\n"
        "This uses disposable Git objects and the bundled Codex fixture. It does not "
        "contact GitHub or a model provider, use the App key, or check live account entitlement.",
        flush=True,
    )
    _rehearse(revkit, git, python)

    print(
        f"\nApp/service 4/4 · Prepare inactive service setup\n"
        f"Will create a private allowlist, random webhook secret and empty queue directory under {bundle}."
    )
    if input("Write these local files? [y/N] ").strip().lower() != "y":
        raise Refused("No bundle was created.")
    _write_bundle(bundle, allowlist)
    print(
        f"\nAdministrator: run the following using the trusted installed worker files. "
        f"It stages definitions under {runtime / 'services'} without changing the service manager.\n"
        f"  {plan.installer_command()}\n"
        "Review the staged definitions and follow the activation and removal commands "
        "in docs/user-guide.md#install-and-activate-the-worker-services.\n"
        f"Start only the receiver and proxy. In the App's webhook settings, set URL {url}, "
        f"copy the value from {bundle / 'webhook-secret'} privately into Webhook secret, "
        "leave TLS verification enabled, and activate the webhook. "
        "Then go to Permissions & events → Subscribe to events, select Pull request, and save. "
        "Under Advanced → Recent Deliveries, confirm the signed ping received HTTP 204. "
        "Open or update a non-draft PR from the same repository against an allowlisted base "
        "and confirm its new comparison received HTTP 202 before starting the controller. "
        "No service was installed or started and no GitHub settings were changed by this wizard."
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--reviewer", help="name of an existing non-root reviewer account"
    )
    parser.add_argument("--install-dir", type=path_arg, default="/opt/revkit-worker")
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
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--check",
        action="store_true",
        help="only test the installed sudo helper; no Git, harness or network access",
    )
    mode.add_argument(
        "--service-dir",
        type=path_arg,
        metavar="NEW_PRIVATE_DIR",
        help="also guide GitHub App setup and prepare a new private service bundle",
    )
    parser.add_argument(
        "--port",
        type=int,
        default=18766,
        help="loopback webhook port for service setup",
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
        if args.service_dir is not None:
            _check_output_directory(args.service_dir)
            if not 1024 <= args.port <= 65535:
                raise Refused(
                    "Use an unprivileged loopback port from 1024 through 65535."
                )
            args.python = admin_program(args.python)
            args.git = admin_program(args.git)
            args.revkit = admin_program(args.revkit)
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
        if args.service_dir is not None:
            check_runtime(args.install_dir)
        try:
            probe_reviewer(args.install_dir / "review", reviewer.pw_uid)
        except (OSError, subprocess.TimeoutExpired):
            raise Refused(
                "The sudo probe failed. Check the installed helper path, sudo policy and private reviewer home."
            ) from None
        print(
            f"Confirmed non-interactive sudo to {reviewer.pw_name} (UID {reviewer.pw_uid}). "
            "The probe sent no source and did not start a review."
        )
        if args.service_dir is not None:
            assert args.revkit is not None
            configure_service(
                args.service_dir,
                args.install_dir,
                args.python,
                args.git,
                args.revkit,
                args.port,
                controller,
                reviewer,
            )
    except (EOFError, KeyboardInterrupt):
        print("Setup cancelled; no worker service was changed.", file=sys.stderr)
        return 1
    except (Refused, GitHubUnavailable, KeyError) as error:
        print(f"Setup refused: {error}", file=sys.stderr)
        return 1
    except subprocess.SubprocessError:
        print(
            "Offline rehearsal failed; no worker service was changed.", file=sys.stderr
        )
        return 1
    except OSError:
        print(
            "Could not access setup files or safely create the private bundle.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
