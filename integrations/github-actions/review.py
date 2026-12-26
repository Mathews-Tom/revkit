#!/usr/bin/env python3
"""Run an adopter-owned, diff-only review of one pinned GitHub PR."""

from __future__ import annotations

import base64
import hashlib
import html
import json
import os
import re
import subprocess
import sys
import unicodedata
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import cast
from urllib.error import URLError
from urllib.parse import quote
from urllib.request import HTTPRedirectHandler, Request, build_opener

HERE = Path(__file__).resolve().parent
REPOSITORY = re.compile(
    r"[A-Za-z0-9][A-Za-z0-9-]{0,38}/(?!\.{1,2}$)[A-Za-z0-9_.-]{1,100}"
)
MODEL = re.compile(r"gpt-[A-Za-z0-9][A-Za-z0-9._-]{0,95}")
OID = re.compile(r"[0-9a-f]{40}")
PR_NUMBER = re.compile(r"[1-9][0-9]{0,9}")
SETTLED = {"settled_no_findings", "settled_with_findings"}
SEVERITIES = {"P0", "P1", "P2", "P3"}
REVIEW_SECONDS = 180
OPENROUTER_MODES = {"openrouter-pr-smoke", "openrouter-review"}
LIVE_MODES = {"review", "openrouter-review"}
MODES = {"fixture", "api-smoke"} | OPENROUTER_MODES | LIVE_MODES


class Refused(ValueError):
    """Configuration or review inputs did not satisfy policy."""


class Unavailable(ValueError):
    """A required external dependency did not respond successfully."""


class Stale(Refused):
    """The selected PR comparison is no longer current."""


@dataclass(frozen=True)
class Config:
    control_repository: str
    target_repository: str
    base_branch: str
    model: str
    enabled: bool


@dataclass(frozen=True)
class Pull:
    base: str
    head: str
    number: int


def obj(value: object) -> dict[str, object]:
    if not isinstance(value, dict):
        raise Refused("Expected a JSON object.")
    return cast("dict[str, object]", value)


def sha(value: object) -> str:
    if not isinstance(value, str) or not OID.fullmatch(value) or value == "0" * 40:
        raise Refused("Expected a full Git commit SHA.")
    return value


def load_config(path: Path) -> Config:
    data = obj(json.loads(path.read_bytes()))
    if data.keys() != Config.__dataclass_fields__.keys():
        raise Refused("Expected the exact RevKit Actions configuration fields.")
    control, target, branch, model, enabled = (
        data[name] for name in Config.__dataclass_fields__
    )
    if (
        not isinstance(control, str)
        or not REPOSITORY.fullmatch(control)
        or not isinstance(target, str)
        or not REPOSITORY.fullmatch(target)
        or control.lower() == target.lower()
    ):
        raise Refused("Specify distinct control and target GitHub repositories.")
    if (
        not isinstance(branch, str)
        or not branch
        or len(branch) > 240
        or "\x00" in branch
    ):
        raise Refused("Specify one allowed target base branch.")
    if (
        not isinstance(model, str)
        or not MODEL.fullmatch(model)
        or not isinstance(enabled, bool)
    ):
        raise Refused("Specify one explicit Codex model and a boolean enabled flag.")
    return Config(control, target, branch, model, enabled)


def parse_pull(document: object, config: Config, number: int) -> Pull:
    pr = obj(document)
    if (
        pr.get("number") != number
        or pr.get("state") != "open"
        or pr.get("draft") is not False
    ):
        raise Refused("The requested PR must be open and ready for review.")
    base, head = obj(pr.get("base")), obj(pr.get("head"))
    base_repo, head_repo = obj(base.get("repo")), obj(head.get("repo"))
    name = base_repo.get("full_name")
    if (
        not isinstance(name, str)
        or name.lower() != config.target_repository.lower()
        or base_repo.get("private") is not True
        or base.get("ref") != config.base_branch
    ):
        raise Refused(
            "The PR does not target the configured private repo and base branch."
        )
    repo_id = base_repo.get("id")
    head_name = head_repo.get("full_name")
    if (
        type(repo_id) is not int
        or head_repo.get("id") != repo_id
        or not isinstance(head_name, str)
        or head_name.lower() != name.lower()
    ):
        raise Refused("Fork and unavailable-head PRs are out of scope.")
    return Pull(sha(base.get("sha")), sha(head.get("sha")), number)


class NoRedirect(HTTPRedirectHandler):
    # Don't forward Authorization to a redirected origin or renamed repository.
    def redirect_request(self, *_args: object, **_kwargs: object) -> None:
        return None


def github_json(endpoint: str, token: str) -> dict[str, object]:
    request = Request(
        f"https://api.github.com/{endpoint}",
        headers={
            "Authorization": f"Bearer {token}",
            "Accept": "application/vnd.github+json",
        },
    )
    try:
        with build_opener(NoRedirect()).open(request, timeout=15) as response:
            payload = response.read(2 * 1024 * 1024 + 1)
    except (URLError, TimeoutError, OSError) as error:
        raise Unavailable(
            "GitHub lookup failed; check access and availability."
        ) from error
    if len(payload) > 2 * 1024 * 1024:
        raise Refused("GitHub metadata exceeds the supported size.")
    return obj(json.loads(payload))


def private_repository(name: str, token: str) -> dict[str, object]:
    repo = github_json(f"repos/{name}", token)
    canonical = repo.get("full_name")
    if (
        not isinstance(canonical, str)
        or canonical.lower() != name.lower()
        or repo.get("visibility") != "private"
        or repo.get("private") is not True
        or repo.get("archived") is not False
        or repo.get("disabled") is not False
    ):
        raise Refused(
            "The configured GitHub repository must still be active and private."
        )
    return repo


def lookup(config: Config, number: int, token: str) -> Pull:
    repo = private_repository(config.target_repository, token)
    pr = github_json(f"repos/{config.target_repository}/pulls/{number}", token)
    repo_id = repo.get("id")
    if (
        type(repo_id) is not int
        or obj(obj(pr.get("base")).get("repo")).get("id") != repo_id
    ):
        raise Refused("The PR does not belong to the currently authorized repository.")
    return parse_pull(pr, config, number)


def verify_control(repository: str) -> None:
    if os.environ.get("GITHUB_RUN_ATTEMPT") != "1":
        raise Refused(
            "Dispatch a fresh run rather than rerunning a previous API review."
        )
    token = credential("REVKIT_CONTROL_TOKEN")
    repo = private_repository(repository, token)
    branch = repo.get("default_branch")
    if (
        not isinstance(branch, str)
        or os.environ.get("GITHUB_REF") != f"refs/heads/{branch}"
    ):
        raise Stale(
            "The configured workflow is not on the current control default branch."
        )
    ref = github_json(
        f"repos/{repository}/git/ref/heads/{quote(branch, safe='/')}",
        token,
    )
    if sha(obj(ref.get("object")).get("sha")) != sha(
        os.environ.get("GITHUB_WORKFLOW_SHA")
    ):
        raise Stale(
            "Control repo changed; dispatch again from its current default branch."
        )


def runtime_env(home: Path) -> dict[str, str]:
    # Never inherit GitHub credentials, ambient OAuth, runners' auth hooks, or
    # configuration from the adopter's shell. RevKit and Codex use a fresh home.
    return {
        "PATH": os.environ.get("PATH", os.defpath),
        "HOME": str(home),
        "TMPDIR": str(home.parent),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_TERMINAL_PROMPT": "0",
        "LC_ALL": "C.UTF-8",
    }


def run(
    args: list[str],
    cwd: Path,
    env: dict[str, str],
    timeout: int = 30,
    stdin: bytes | None = None,
) -> subprocess.CompletedProcess[bytes]:
    try:
        return subprocess.run(
            args,
            cwd=cwd,
            env=env,
            stdin=subprocess.DEVNULL if stdin is None else None,
            input=stdin,
            capture_output=True,
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        raise Unavailable(
            f"{Path(args[0]).name} could not finish within its execution window."
        ) from error


def git(repo: Path, *args: str, token: str | None = None) -> str:
    env = runtime_env(repo.parent / "home")
    if token is not None:
        header = base64.b64encode(f"x-access-token:{token}".encode()).decode()
        env.update(
            {
                "GIT_CONFIG_COUNT": "1",
                "GIT_CONFIG_KEY_0": "http.https://github.com/.extraheader",
                "GIT_CONFIG_VALUE_0": f"Authorization: Basic {header}",
            }
        )
    result = run(
        [
            "git",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "credential.helper=",
            "-c",
            "http.followRedirects=false",
            *args,
        ],
        repo,
        env,
        timeout=90,
    )
    if result.returncode:
        raise Unavailable(f"Git {args[0]} failed; check access and pinned objects.")
    return result.stdout.decode().strip()


def fetch_pull(repo: Path, config: Config, pull: Pull, token: str) -> None:
    git(repo, "init", "--quiet", "--template=")
    git(
        repo,
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-recurse-submodules",
        f"https://github.com/{config.target_repository}.git",
        pull.base,
        pull.head,
        token=token,
    )
    for pinned in (pull.base, pull.head):
        if git(repo, "rev-parse", "--verify", f"{pinned}^{{commit}}") != pinned:
            raise Refused("Fetched object did not match the pinned commit.")


def synthetic(repo: Path, *, require_nonnegative: bool = False) -> Pull:
    git(repo, "init", "--quiet", "--template=")
    for key, value in (
        ("user.name", "RevKit fixture"),
        ("user.email", "fixture@example.invalid"),
    ):
        git(repo, "config", key, value)
    example = repo / "example.py"
    prefix = "def days_in_trial():\n"
    if require_nonnegative:
        prefix += '    """Return the remaining trial days; never negative."""\n'
    example.write_text(prefix + "    return 1\n", encoding="utf-8")
    git(repo, "add", "example.py")
    git(repo, "commit", "--quiet", "-m", "Synthetic base")
    base = git(repo, "rev-parse", "HEAD")
    example.write_text(prefix + "    return -1\n", encoding="utf-8")
    git(repo, "commit", "--quiet", "-am", "Synthetic change")
    example.unlink()
    return Pull(sha(base), sha(git(repo, "rev-parse", "HEAD")), 0)


def store(path: Path, data: object) -> None:
    path.write_text(json.dumps(data), encoding="utf-8")


def identity(root: Path) -> Pull:
    data = obj(json.loads((root / "input.json").read_bytes()))
    number = data.get("number")
    if type(number) is not int or number < 0:
        raise Refused("Invalid saved PR identity.")
    return Pull(sha(data.get("base")), sha(data.get("head")), number)


def credential(name: str) -> str:
    secret = os.environ.get(name, "")
    if (
        not secret
        or not secret.isascii()
        or not secret.isprintable()
        or any(ch.isspace() for ch in secret)
    ):
        raise Unavailable(f"Set the approved {name} secret in the control repo.")
    return secret


def authorize_openrouter(mode: str) -> None:
    if (
        mode in OPENROUTER_MODES
        and os.environ.get("OPENROUTER_REVIEW_APPROVED") != "true"
    ):
        raise Refused(
            "Explicitly approve this OpenRouter review request and workspace."
        )
    if (
        mode == "openrouter-review"
        and os.environ.get("OPENROUTER_LIVE_ENABLED") != "true"
    ):
        raise Refused(
            "Enable the approved OpenRouter live route in the control repository first."
        )


def prepare(root: Path, config: Config, mode: str, number_input: str) -> None:
    authorize_openrouter(mode)
    repo = root / "repository"
    repo.mkdir(mode=0o700)
    (root / "home").mkdir(mode=0o700)
    git(repo, "check-ref-format", f"refs/heads/{config.base_branch}")
    if mode != "fixture":
        verify_control(config.control_repository)
    if mode in LIVE_MODES:
        if not config.enabled or not PR_NUMBER.fullmatch(number_input):
            raise Refused(
                "Live PR review requires an enabled config and a positive PR number."
            )
        token = credential("REVKIT_TARGET_TOKEN")
        pull = lookup(config, int(number_input), token)
        if mode == "openrouter-review" and pull.head != sha(
            os.environ.get("OPENROUTER_APPROVED_HEAD")
        ):
            raise Stale("The PR head no longer matches the explicitly approved commit.")
        fetch_pull(repo, config, pull, token)
        if lookup(config, pull.number, token) != pull:
            raise Stale(
                "PR commits changed while fetching; dispatch again for the new revision."
            )
    elif mode in {"fixture", "api-smoke", "openrouter-pr-smoke"} and not number_input:
        if mode == "openrouter-pr-smoke" and os.environ.get("OPENROUTER_APPROVED_HEAD"):
            raise Refused(
                "Leave the approved head blank for the synthetic Terra smoke."
            )
        pull = synthetic(repo, require_nonnegative=mode == "openrouter-pr-smoke")
    else:
        raise Refused("Supply a PR number only for a live review.")
    git(repo, "merge-base", pull.base, pull.head)
    store(root / "input.json", asdict(pull))


def plan_bound(plan: dict[str, object], pull: Pull, merge_base: str) -> None:
    if (
        plan.get("kind") != "plan"
        or plan.get("schema_version") != 1
        or plan.get("comparison")
        != {"requested_base": pull.base, "base": merge_base, "head": pull.head}
        or plan.get("trusted_base") != pull.base
    ):
        raise Refused("The plan did not bind the approved base, merge base and head.")
    if plan.get("checks") != []:
        raise Refused(
            "The trusted base requires project checks; this workflow does not run them."
        )
    paths = plan.get("unit")
    capacity = obj(plan.get("capacity"))
    units = capacity.get("units")
    admission = obj(plan.get("admission"))
    if (
        not isinstance(paths, list)
        or not 1 <= len(paths) <= 25
        or plan.get("tier") == "checks_only"
        or admission.get("status") != "admitted"
        or capacity.get("unassigned_selected_paths") != []
        or not isinstance(units, list)
        or len(units) != 1
        or obj(units[0]).get("paths") != paths
    ):
        raise Refused(
            "PR does not fit one nonempty review request without dropping selected paths."
        )
    bounds = obj(obj(units[0]).get("admission"))
    for field, limit in (("changed_lines", 3500), ("prompt_bytes", 160 * 1024)):
        count = bounds.get(field)
        if type(count) is not int or not 0 <= count <= limit:
            raise Refused(
                "Review request exceeds the pilot's line or prompt byte limit."
            )


def review_outcome(
    returncode: int, document: object, plan: dict[str, object]
) -> dict[str, object]:
    report = obj(document)
    if (
        report.get("kind") != "review"
        or report.get("schema_version") != 1
        or report.get("comparison") != plan.get("comparison")
        or report.get("trusted_base") != plan.get("trusted_base")
        or "repository_context" in report
    ):
        raise Refused("Review result did not match the pinned diff-only plan.")
    unit = plan.get("unit")
    coverage = obj(report.get("coverage"))
    if not isinstance(unit, list) or not unit or set(unit) != coverage.keys():
        raise Refused("Review coverage did not match the selected paths.")
    if any(
        not isinstance(value, str) or value not in SETTLED | {"unsettled"}
        for value in coverage.values()
    ):
        raise Refused("Review used unknown coverage states.")
    settled = sum(
        value in SETTLED for value in coverage.values() if isinstance(value, str)
    )
    status = report.get("status")
    findings = report.get("findings")
    if not isinstance(findings, list):
        raise Refused("Review did not return a findings list.")
    comparison = obj(plan.get("comparison"))
    safe_findings = []
    for finding in map(obj, findings):
        path, side, severity, line, note = (
            finding.get(k) for k in ("path", "side", "severity", "line", "note")
        )
        if (
            not isinstance(path, str)
            or path not in coverage
            or side not in ("base", "head")
            or finding.get("commit") != comparison[str(side)]
            or not isinstance(severity, str)
            or severity not in SEVERITIES
            or type(line) is not int
            or line < 1
            or not isinstance(note, str)
        ):
            raise Refused("Review returned a finding without a pinned file and line.")
        safe_findings.append(
            {
                "path": path,
                "side": side,
                "severity": severity,
                "line": line,
                "note": note,
            }
        )
    total = len(unit)
    if not (
        (
            status == "clean"
            and returncode == 0
            and settled == total
            and not findings
            and all(value == "settled_no_findings" for value in coverage.values())
        )
        or (
            status == "findings"
            and settled == total
            and findings
            and returncode
            == (2 if any(f["severity"] != "P3" for f in safe_findings) else 0)
            and {
                path
                for path, value in coverage.items()
                if value == "settled_with_findings"
            }
            == {f["path"] for f in safe_findings}
        )
        or (status == "incomplete" and returncode == 3)
        or (
            status == "unavailable"
            and returncode == 6
            and not findings
            and settled == 0
        )
    ):
        raise Refused("Review verdict, findings, coverage, and exit status disagree.")
    return {
        "status": status,
        "selected": total,
        "settled": settled,
        "findings": safe_findings,
    }


def recheck_comparison(config: Config, pull: Pull) -> None:
    verify_control(config.control_repository)
    if pull.number:
        try:
            current = lookup(config, pull.number, credential("REVKIT_TARGET_TOKEN"))
        except Refused as error:
            raise Stale(
                "PR became ineligible before inference; review not sent."
            ) from error
        if current != pull:
            raise Stale("PR commits changed before inference; review not sent.")


def run_review(root: Path, config: Config, mode: str) -> None:
    authorize_openrouter(mode)
    pull = identity(root)
    live = mode in LIVE_MODES
    if mode not in MODES or live != (pull.number > 0) or (live and not config.enabled):
        raise Refused("Prepared input is not authorized for this review mode.")
    repo, home = root / "repository", root / "home"
    merge_base = sha(git(repo, "merge-base", pull.base, pull.head))
    revkit = os.environ["REVKIT_BIN"]
    env = runtime_env(home)
    if mode in OPENROUTER_MODES:
        from openrouter_review import SELECTOR

        executable, adapter, model = os.environ["OMP_BIN"], "omp", SELECTOR
    else:
        executable = (
            str(HERE / "fixture_codex.py")
            if mode == "fixture"
            else os.environ["CODEX_BIN"]
        )
        adapter, model = "codex", config.model
    if not Path(executable).is_absolute():
        raise Refused("Use the absolute reviewer executable from the workflow.")
    settings = home / ".revkit"
    settings.mkdir(mode=0o700)
    (settings / "settings.toml").write_text(
        f'[profiles.actions]\nadapter = "{adapter}"\n'
        f"executable = {json.dumps(executable)}\nmodel = {json.dumps(model)}\n",
        encoding="utf-8",
    )
    common = [
        "--repo",
        str(repo),
        "--base",
        pull.base,
        "--head",
        pull.head,
        "--profile",
        "actions",
        "--format",
        "json",
    ]
    preview = run([revkit, "plan", *common], root, env, timeout=60)
    if preview.returncode:
        raise Refused("RevKit could not plan the pinned comparison.")
    plan = obj(json.loads(preview.stdout))
    plan_bound(plan, pull, merge_base)
    args = [
        revkit,
        "review",
        *common,
        "--trusted-local",
        "--context",
        "diff",
        "--no-metrics",
        "--timeout-seconds",
        str(REVIEW_SECONDS),
    ]
    if mode in OPENROUTER_MODES:
        from openrouter_review import COST_LIMIT, PROMPT_LIMIT, OpenRouterReview
        from openrouter_smoke import SmokeError, check_key

        unit = obj(cast("list[object]", obj(plan["capacity"])["units"])[0])
        digest = unit.get("prompt_sha256")
        if (
            not isinstance(digest, str)
            or not re.fullmatch(r"[0-9a-f]{64}", digest)
            or cast("int", obj(unit["admission"])["prompt_bytes"]) > PROMPT_LIMIT
        ):
            raise Refused(
                "The admitted prompt does not fit the OpenRouter review policy."
            )
        key = credential("OPENROUTER_REVIEW_API_KEY")
        try:
            check_key(key, COST_LIMIT)
        except SmokeError as error:
            raise Unavailable(str(error)) from None
        bridge = OpenRouterReview(key, digest)
        agent_dir = home / "omp"
        env["PI_CODING_AGENT_DIR"] = str(agent_dir)
        try:
            with bridge.serve(agent_dir):
                recheck_comparison(config, pull)
                review = run(args, root, env, timeout=REVIEW_SECONDS + 45)
        finally:
            if bridge.accounting is not None:
                (root / "accounting.txt").write_text(
                    bridge.accounting, encoding="utf-8"
                )
        if bridge.failure or bridge.accounting is None:
            raise Unavailable(
                bridge.failure or "OpenRouter did not return verified accounting."
            )
    else:
        if mode != "fixture":
            key = credential("OPENAI_API_KEY")
            login = run(
                [executable, "login", "--with-api-key"],
                home,
                env,
                stdin=f"{key}\n".encode(),
            )
            if login.returncode:
                raise Unavailable(
                    "Codex API login failed; check the approved key and provider account."
                )
            recheck_comparison(config, pull)
        review = run(args, root, env, timeout=REVIEW_SECONDS + 45)
    if review.returncode == 1:
        raise Refused("RevKit rejected the review request.")
    outcome = review_outcome(review.returncode, json.loads(review.stdout), plan)
    outcome.update({"base": pull.base, "head": pull.head, "merge_base": merge_base})
    if mode == "openrouter-pr-smoke":
        findings = outcome.get("findings")
        if (
            outcome["status"] != "findings"
            or outcome.get("settled") != 1
            or not isinstance(findings, list)
            or not any(
                obj(finding).get("path") == "example.py"
                and obj(finding).get("side") == "head"
                and obj(finding).get("line") == 3
                for finding in findings
            )
        ):
            outcome.update(
                {
                    "status": "incomplete",
                    "message": "Terra did not settle the synthetic comparison with the expected finding at example.py:3.",
                }
            )
    store(root / "outcome.json", outcome)


def escape(text: object, limit: int = 450) -> str:
    visible = "".join(
        c if unicodedata.category(c) not in {"Cc", "Cf"} else " "
        for c in str(text)[:limit]
    )
    return html.escape(visible)


def display_path(path: str) -> str:
    quoted = json.dumps(path, ensure_ascii=True)
    if len(quoted) > 512:
        digest = hashlib.sha256(path.encode()).hexdigest()
        quoted = f"{quoted[:448]}… [path SHA-256 {digest}]"
    return html.escape(quoted)


def make_summary(
    status: str, message: str, data: dict[str, object] | None = None
) -> str:
    lines = [f"## RevKit advisory review: {escape(status)}", "", escape(message), ""]
    if data is not None:
        if "accounting" in data:
            lines += [escape(data["accounting"]), ""]
        if "selected" in data:
            lines += [
                f"Coverage: **{data['settled']} / {data['selected']} selected paths settled**.",
                "",
            ]
        for label in ("base", "head", "merge_base"):
            if label in data:
                lines.append(
                    f"- {label.replace('_', ' ').capitalize()}: `{sha(data[label])}`"
                )
        findings = data.get("findings")
        if isinstance(findings, list) and findings:
            lines += ["", "<pre>"]
            for finding in map(obj, findings[:15]):
                lines.append(
                    f"{escape(finding['severity'])} {escape(finding['side'])} "
                    f"{display_path(str(finding['path']))}:{escape(finding['line'])} — {escape(finding['note'])}"
                )
            lines += ["</pre>", ""]
            if len(findings) > 15:
                lines.append(f"Showing 15 of {len(findings)} findings.")
    return "\n".join(lines) + "\n"


def publish(root: Path, config: Config, mode: str) -> int:
    result = root / "outcome.json"
    data: dict[str, object] = (
        obj(json.loads(result.read_bytes()))
        if result.is_file()
        else {
            "status": "unavailable",
            "message": "Preparation or execution stopped before returning a result.",
        }
    )
    status, message = (
        str(data["status"]),
        str(data.get("message", "Advisory only; not a merge decision.")),
    )
    if mode == "fixture":
        message = f"Scripted synthetic fixture; no model was called. {message}"
    else:
        if mode == "api-smoke":
            message = f"Synthetic API smoke; confirm billing in the approved provider project. {message}"
        elif mode == "openrouter-pr-smoke":
            message = (
                f"Synthetic committed comparison; no target PR was read. {message}"
            )
        if "head" in data:
            try:
                authorize_openrouter(mode)
                verify_control(config.control_repository)
                if mode in LIVE_MODES:
                    pull = identity(root)
                    if (
                        lookup(config, pull.number, credential("REVKIT_TARGET_TOKEN"))
                        != pull
                    ):
                        raise Stale("PR moved.")
            except Refused:
                status, message, data = (
                    "stale",
                    "Control authorization or PR eligibility changed; results withheld.",
                    {},
                )
            except (OSError, ValueError):
                status, message, data = (
                    "unavailable",
                    "Current control or PR identity could not be verified; results withheld.",
                    {},
                )
    accounting = root / "accounting.txt"
    if mode in OPENROUTER_MODES and accounting.is_file():
        data["accounting"] = accounting.read_text(encoding="utf-8")
    with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a", encoding="utf-8") as stream:
        stream.write(make_summary(status, message, data))
    return 0 if status in {"clean", "findings"} else 1


def main() -> int:
    root = Path(os.environ["RUNNER_TEMP"]) / "revkit-pr-review"
    stage = sys.argv[1] if len(sys.argv) == 2 else ""
    mode = os.environ.get("REVIEW_MODE", "")
    try:
        config = load_config(HERE / "config.json")
        if (
            stage not in {"prepare", "review", "publish"}
            or mode not in MODES
            or os.environ.get("GITHUB_EVENT_NAME") != "workflow_dispatch"
            or os.environ.get("GITHUB_REPOSITORY", "").lower()
            != config.control_repository.lower()
            or not os.environ.get("CONTROL_DEFAULT_BRANCH")
            or os.environ.get("GITHUB_REF")
            != f"refs/heads/{os.environ['CONTROL_DEFAULT_BRANCH']}"
        ):
            raise Refused(
                "Use the configured control repo's default-branch manual workflow."
            )
        if stage == "prepare":
            root.mkdir(mode=0o700)
            prepare(root, config, mode, os.environ.get("PR_NUMBER", ""))
        elif stage == "review":
            run_review(root, config, mode)
        else:
            return publish(root, config, mode)
        return 0
    except (OSError, ValueError, KeyError, TypeError) as error:
        status = "refused"
        if isinstance(error, Unavailable):
            status = "unavailable"
        elif isinstance(error, Stale):
            status = "stale"
        # Never relay subprocess stderr, HTTP responses or raw malformed data.
        message = (
            str(error)
            if isinstance(error, (Unavailable, Refused))
            else "Invalid integration configuration or execution data."
        )
        print(f"RevKit {status}: {message}", file=sys.stderr)
        if stage != "publish" and root.is_dir():
            store(root / "outcome.json", {"status": status, "message": message})
        elif stage == "publish":
            with Path(os.environ["GITHUB_STEP_SUMMARY"]).open(
                "a", encoding="utf-8"
            ) as stream:
                stream.write(make_summary(status, message))
        return 1


if __name__ == "__main__":
    sys.exit(main())
