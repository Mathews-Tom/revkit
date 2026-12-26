#!/usr/bin/env python3
"""Prepare a RevKit GitHub Actions pilot without changing GitHub or the Git index."""

import argparse
from contextlib import ExitStack
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
from typing import cast
from urllib.parse import quote


REPOSITORY = re.compile(
    r"[A-Za-z0-9][A-Za-z0-9-]{0,38}/(?!\.{1,2}$)[A-Za-z0-9_.-]{1,100}"
)
MODEL = re.compile(r"gpt-[A-Za-z0-9][A-Za-z0-9._-]{0,95}")
GITHUB_REMOTE = re.compile(
    r"(?:https://github\.com/|git@github\.com:|ssh://git@github\.com/)([^/]+/[^/]+)"
)
DIRECTORY_FLAGS = (
    os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_NOFOLLOW", 0)
)
READ_FLAGS = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)


class SetupError(Exception):
    pass


@dataclass(frozen=True)
class File:
    path: Path
    content: bytes
    mode: int = 0o644


def command(cwd: Path, description: str, *args: str) -> str:
    # Use the operator's existing gh session, but never print command output or
    # diagnostics on failure. Ignore Git overrides that can select another checkout.
    env = {
        key: os.environ[key]
        for key in os.environ
        if not key.startswith("GIT_")
        and key
        not in {
            "GH_DEBUG",
            "OPENAI_API_KEY",
            "OPENROUTER_API_KEY",
            "OPENROUTER_REVIEW_API_KEY",
            "REVKIT_TARGET_TOKEN",
        }
    }
    env.update(
        GIT_OPTIONAL_LOCKS="0",
        GIT_TERMINAL_PROMPT="0",
        GH_PROMPT_DISABLED="1",
        GH_NO_UPDATE_NOTIFIER="1",
        GH_NO_EXTENSION_UPDATE_NOTIFIER="1",
    )
    try:
        result = subprocess.run(
            args,
            cwd=cwd,
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=25,
            check=True,
        )
        return result.stdout.decode()
    except (OSError, subprocess.SubprocessError, UnicodeError):
        raise SetupError(
            f"Could not {description}. Check local access and your authenticated GitHub CLI session."
        ) from None


def github(cwd: Path, endpoint: str, description: str) -> dict[str, object]:
    try:
        result = json.loads(
            command(
                cwd,
                description,
                "gh",
                "api",
                "--hostname",
                "github.com",
                "--method",
                "GET",
                endpoint,
            )
        )
    except ValueError:
        raise SetupError(
            f"GitHub returned invalid data while trying to {description}."
        ) from None
    if not isinstance(result, dict):
        raise SetupError(f"GitHub returned invalid data while trying to {description}.")
    return cast("dict[str, object]", result)


def repository_name(value: object) -> str:
    if (
        not isinstance(value, str)
        or not REPOSITORY.fullmatch(value)
        or value.split("/")[1] in {".", ".."}
    ):
        raise SetupError("Enter a repository as OWNER/NAME, not a URL.")
    return value


def repository(cwd: Path, name: str, role: str) -> dict[str, object]:
    data = github(cwd, f"repos/{name}", f"inspect the {role} repository")
    full_name = repository_name(data.get("full_name"))
    if full_name.casefold() != name.casefold():
        raise SetupError(
            f"The {role} repository has moved. Select its canonical GitHub name and retry."
        )
    if (
        data.get("private") is not True
        or data.get("visibility") != "private"
        or data.get("archived") is not False
        or data.get("disabled") is not False
    ):
        raise SetupError(
            f"The {role} repository must be private, active, and not archived."
        )
    return data


def origin_name(cwd: Path, *args: str) -> str:
    urls = command(cwd, "read the checkout's origin", "git", *args).splitlines()
    match = GITHUB_REMOTE.fullmatch(urls[0]) if len(urls) == 1 else None
    if match is None:
        raise SetupError(
            "Origin must use one canonical github.com HTTPS or SSH URL without embedded credentials."
        )
    return repository_name(match[1].removesuffix(".git"))


def verify_control(cwd: Path) -> tuple[str, str]:
    root = command(
        cwd, "inspect the checkout root", "git", "rev-parse", "--show-toplevel"
    ).removesuffix("\n")
    if Path(root) != cwd:
        raise SetupError(
            "Specify the root of the control checkout, not a subdirectory."
        )
    name = origin_name(cwd, "config", "--get-all", "remote.origin.url")
    for flags in ((), ("--push",)):
        effective = origin_name(cwd, "remote", "get-url", "--all", *flags, "origin")
        if effective.casefold() != name.casefold():
            raise SetupError(
                "Origin fetch and push must both resolve to the same control repository."
            )
    data = repository(cwd, name, "control")
    permissions = data.get("permissions")
    if not isinstance(permissions, dict) or permissions.get("admin") is not True:
        raise SetupError(
            "The authenticated GitHub account must administer the control repository."
        )
    name = repository_name(data["full_name"])
    default = verify_branch(cwd, name, data.get("default_branch"), "control default")
    settings = github(
        cwd,
        f"repos/{name}/actions/permissions",
        "read the control repository's Actions settings",
    )
    if settings.get("enabled") is not True:
        raise SetupError("GitHub Actions must be enabled in the control repository.")
    return name, default


def verify_branch(cwd: Path, repo: str, branch: object, role: str) -> str:
    if not isinstance(branch, str) or not branch:
        raise SetupError(f"No {role} branch was provided.")
    command(
        cwd,
        f"validate the {role} branch name",
        "git",
        "check-ref-format",
        f"refs/heads/{branch}",
    )
    data = github(
        cwd,
        f"repos/{repo}/branches/{quote(branch, safe='')}",
        f"verify the {role} branch exists",
    )
    if data.get("name") != branch:
        raise SetupError(f"GitHub did not confirm the exact {role} branch.")
    return branch


def files(control: str, target: str, branch: str, model: str) -> list[File]:
    config = (
        json.dumps(
            {
                "control_repository": control,
                "target_repository": target,
                "base_branch": branch,
                "model": model,
                "enabled": False,
            },
            indent=2,
        )
        + "\n"
    )
    bundle = Path(__file__).resolve().parent
    outputs = []
    for name, destination in (
        ("workflow.yml", ".github/workflows/revkit-pr-review.yml"),
        ("review.py", ".revkit-actions/review.py"),
        ("fixture_codex.py", ".revkit-actions/fixture_codex.py"),
        ("openrouter_smoke.py", ".revkit-actions/openrouter_smoke.py"),
        ("openrouter_review.py", ".revkit-actions/openrouter_review.py"),
    ):
        try:
            with os.fdopen(os.open(bundle / name, READ_FLAGS), "rb") as source:
                mode = os.fstat(source.fileno()).st_mode
                if not stat.S_ISREG(mode) or (
                    name == "fixture_codex.py" and not mode & stat.S_IXUSR
                ):
                    raise SetupError(
                        f"Invalid bundle file: {name} must be a regular file (executable for the fixture)."
                    )
                outputs.append(
                    File(
                        Path(destination),
                        source.read(),
                        mode & 0o777 if name == "fixture_codex.py" else 0o644,
                    )
                )
        except OSError:
            raise SetupError(
                f"Could not read bundle file {name}; keep the integration templates beside setup.py."
            ) from None
    outputs.append(File(Path(".revkit-actions/config.json"), config.encode()))
    return outputs


def open_directory(path: str, fds: ExitStack, parent: int | None = None) -> int:
    fd = os.open(path, DIRECTORY_FLAGS, dir_fd=parent)
    fds.callback(os.close, fd)
    return fd


def open_checkout(cwd: Path, fds: ExitStack) -> int:
    if ".." in cwd.parts:
        raise SetupError("Use the physical checkout path without '..' components.")
    try:
        fd = open_directory(cwd.anchor, fds)
        for part in cwd.parts[1:]:
            fd = open_directory(part, fds, fd)
        return fd
    except OSError:
        raise SetupError(
            "Use an existing physical checkout path with no symlink components (see pwd -P)."
        ) from None


def remove_created(
    parent: int, name: str, inode: os.stat_result, directory: bool
) -> None:
    try:
        current = os.stat(name, dir_fd=parent, follow_symlinks=False)
        if os.path.samestat(inode, current):
            (os.rmdir if directory else os.unlink)(name, dir_fd=parent)
    except FileNotFoundError:
        pass
    except OSError:
        print(
            "Could not roll back every local addition; inspect all listed paths before retrying.",
            file=sys.stderr,
        )


def open_parent(
    root: int, path: Path, fds: ExitStack, rollback: ExitStack | None = None
) -> int:
    fd = root
    for part in path.parent.parts:
        try:
            fd = open_directory(part, fds, fd)
        except FileNotFoundError:
            if rollback is None:
                raise
            os.mkdir(part, dir_fd=fd)
            inode = os.stat(part, dir_fd=fd, follow_symlinks=False)
            rollback.callback(remove_created, fd, part, inode, True)
            fd = open_directory(part, fds, fd)
    return fd


def missing_files(root: int, outputs: list[File]) -> list[File]:
    missing = []
    conflicts = []
    for output in outputs:
        with ExitStack() as fds:
            try:
                parent = open_parent(root, output.path, fds)
                fd = os.open(output.path.name, READ_FLAGS, dir_fd=parent)
                with os.fdopen(fd, "rb") as existing:
                    mode = os.fstat(existing.fileno()).st_mode
                    if (
                        not stat.S_ISREG(mode)
                        or mode & 0o111 != output.mode & 0o111
                        or existing.read(len(output.content) + 1) != output.content
                    ):
                        conflicts.append(str(output.path))
            except FileNotFoundError:
                missing.append(output)
            except OSError:
                conflicts.append(str(output.path))
    if conflicts:
        raise SetupError(
            "Refusing to overwrite or traverse a conflicting path: "
            + ", ".join(conflicts)
            + ". No installation files were written; inspect the paths and merge changes manually."
        )
    return missing


def install(root: int, outputs: list[File]) -> int:
    missing = missing_files(root, outputs)
    with ExitStack() as fds, ExitStack() as rollback:
        for output in missing:
            try:
                parent = open_parent(root, output.path, fds, rollback)
                fd = os.open(
                    output.path.name,
                    os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                    0o600,
                    dir_fd=parent,
                )
                with os.fdopen(fd, "wb") as created:
                    rollback.callback(
                        remove_created,
                        parent,
                        output.path.name,
                        os.fstat(created.fileno()),
                        False,
                    )
                    created.write(output.content)
                    os.fchmod(created.fileno(), output.mode)
            except OSError:
                raise SetupError(
                    f"Could not create {output.path}; check for a concurrent change or local write error."
                ) from None
        rollback.pop_all()
    return len(missing)


def wizard(cwd: Path) -> None:
    with ExitStack() as fds:
        root = open_checkout(cwd, fds)
        print("1/4 Verify the control checkout (read-only)")
        control, default = verify_control(cwd)
        print(
            f"Control: {control}; default branch: {default!r}; private, Actions enabled, administrator access confirmed."
        )

        print(
            "\n2/4 Choose one private target, allowed base, and approved Codex model (no secrets)"
        )
        target = repository_name(input("Target repository (OWNER/NAME): ").strip())
        if target.casefold() == control.casefold():
            raise SetupError("The target must be separate from the control repository.")
        data = repository(cwd, target, "target")
        target = repository_name(data["full_name"])
        suggested = data.get("default_branch")
        if not isinstance(suggested, str) or not suggested:
            raise SetupError("GitHub did not report a target default branch.")
        branch = verify_branch(
            cwd,
            target,
            input(f"Allowed target base [{suggested!r}]: ").strip() or suggested,
            "target base",
        )
        model = input("Approved Codex model ID (one gpt-* ID): ").strip()
        if not MODEL.fullmatch(model):
            raise SetupError(
                "Enter one approved gpt-* model ID, not a profile or model list."
            )

        print("\n3/4 Preview and authorize local changes")
        outputs = files(control, target, branch, model)
        print(f"Checkout: {str(cwd)!r}")
        print(
            f"Target: {target}; allowed base: {branch!r}; model: {model}; live review: disabled."
        )
        print("Paths (relative to checkout):")
        missing = missing_files(root, outputs)
        for output in outputs:
            print(f"  {output.path} ({'add' if output in missing else 'identical'})")
        print(
            f"Actions runner usage belongs to {control.split('/')[0]}. The approved company OpenAI API project "
            "pays for model usage in api-smoke and review; fixture calls no API. Confirm project ownership, quota "
            "and budget yourself. A job deadline does not cap API spend."
        )
        print(
            "openrouter-smoke uses a fixed synthetic question; openrouter-pr-smoke exercises RevKit on "
            "synthetic Git commits. openrouter-review is separately disabled until approved."
        )
        print(
            "Only synthetic input goes to the model during api-smoke; review sends the selected PR diff context. "
            "Findings and coverage stay in a private control-repo run summary. Confirm provider and Actions retention."
        )
        print(
            "Control-repo Actions repository secrets (enter in GitHub only):\n"
            "  OPENAI_API_KEY: approved company API project key for the selected Codex model.\n"
            "  OPENROUTER_API_KEY: optional, dedicated capped key for the approved synthetic OpenRouter smoke only.\n"
            "  OPENROUTER_REVIEW_API_KEY: optional, separate capped key for the approved Terra review route.\n"
            "  REVKIT_TARGET_TOKEN: short-lived fine-grained token for only the target repo; "
            "Contents: read and Pull requests: read (GitHub also requires Metadata: read)."
        )
        print(
            "GitHub Free has no usable environment secrets or protected environments in private repositories. "
            "Confirm every control-repo writer is trusted with secrets and everyone who can read its Actions "
            "summaries is cleared for the target code."
        )
        if input("Generate these local files? [y/N]: ").strip().casefold() not in {
            "y",
            "yes",
        }:
            raise SetupError("Cancelled; nothing was written.")
        count = install(root, outputs)

    print("\n4/4 Finish in GitHub (manual; this wizard does not change GitHub)")
    print(
        f"Added {count} file(s). Inspect the listed paths, including any untracked files, then land them on {default!r}. "
        "The Git index was not changed."
    )
    print(
        f"Run fixture from the control repo's Actions tab with pr_number blank. Do not add secrets for fixture.\n"
        f"After approval, enter OPENAI_API_KEY at https://github.com/{control}/settings/secrets/actions "
        "(New repository secret). Run api-smoke with pr_number blank and verify the approved billing project.\n"
        "For OpenRouter only, follow the separate synthetic-smoke approval and key-cap steps in the integration README.\n"
        "After smoke and employer-code approval, add REVKIT_TARGET_TOKEN on the same page, review and land "
        "enabled: true, then dispatch review with one positive PR number. See the integration README for scope "
        "and rollback. Never paste a secret into this wizard, chat, or a shell argument."
    )


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog=(
            "Requires Python 3.11+ on macOS or Linux, Git, and an authenticated GitHub CLI with control-repo admin access. "
            "Keep workflow.yml, review.py, openrouter_smoke.py, openrouter_review.py, and executable fixture_codex.py beside this script. "
            "Use the checkout's physical root (pwd -P). This script never asks for credentials or enables live review."
        ),
    )
    parser.add_argument(
        "control_checkout", type=Path, help="root of a private GitHub control checkout"
    )
    args = parser.parse_args()
    try:
        if (
            sys.version_info < (3, 11)
            or not DIRECTORY_FLAGS & getattr(os, "O_DIRECTORY", 0)
            or not READ_FLAGS & getattr(os, "O_NOFOLLOW", 0)
            or os.open not in os.supports_dir_fd
        ):
            raise SetupError(
                "Use Python 3.11+ with symlink-safe directory operations (macOS or Linux)."
            )
        wizard(args.control_checkout.absolute())
    except (EOFError, KeyboardInterrupt):
        print("\nCancelled.", file=sys.stderr)
        return 1
    except SetupError as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
