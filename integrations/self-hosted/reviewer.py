"""Run one pinned advisory review inside the dedicated review account."""

from __future__ import annotations

import json
import os
import re
import selectors
import signal
import subprocess
import time
from pathlib import Path
from typing import NamedTuple, cast

from intake import Comparison, Refused, commit_sha
from worker import Advisory, Outcome

MAX_PATHS = 25
MAX_PATH_BYTES = 4096
MAX_FINDINGS_PER_PATH = 8
MAX_NOTE_BYTES = 2048
MAX_REPORT_BYTES = 4 * 1024 * 1024
MAX_TIMEOUT_SECONDS = 900
DIGEST = re.compile(r"[0-9a-f]{64}")
PROFILE = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_-]{0,63}")
ADAPTERS = {"omp", "claude_code", "codex", "antigravity"}
SEVERITIES = {"P0", "P1", "P2", "P3"}
SETTLED = {"settled_no_findings", "settled_with_findings"}


class _Plan(NamedTuple):
    comparison: dict[str, str]
    paths: list[str]
    base_paths: dict[str, str]
    input_binding: dict[str, object]
    request_digest: str
    profile: str
    adapter: str
    model: str


def _environment(repository: Path) -> dict[str, str]:
    home = Path(os.environ.get("HOME", ""))
    if not home.is_absolute() or home.resolve().is_relative_to(repository):
        raise Refused(
            "Use the isolated review account's home outside the prepared repository."
        )
    # Keep the dedicated account's login and executable discovery, not the
    # launcher's secrets, provider overrides, Git config or active session IDs.
    paths = os.get_exec_path()
    if any(
        not Path(path).is_absolute() or Path(path).resolve().is_relative_to(repository)
        for path in paths
    ):
        raise Refused(
            "Use an absolute review account PATH outside the prepared repository."
        )
    return {
        "HOME": str(home),
        "PATH": os.pathsep.join(paths),
        "LC_ALL": "C.UTF-8",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_ALLOW_PROTOCOL": "",
        "GIT_NO_LAZY_FETCH": "1",
    }


def _capture(
    argv: list[str],
    cwd: Path,
    env: dict[str, str],
    *,
    timeout: int,
    limit: int,
) -> tuple[int, bytearray]:
    deadline = time.monotonic() + timeout
    with subprocess.Popen(
        argv,
        cwd=cwd,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    ) as process:
        assert process.stdout is not None
        stdout = process.stdout
        captured = bytearray()
        complete = False
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(stdout, selectors.EVENT_READ)
                while True:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0 or not selector.select(remaining):
                        raise TimeoutError
                    block = os.read(
                        stdout.fileno(), min(65536, limit + 1 - len(captured))
                    )
                    if not block:
                        break
                    captured.extend(block)
                    if len(captured) > limit:
                        raise Refused("Reviewer subprocess exceeded its output limit.")
            status = process.wait(timeout=max(0, deadline - time.monotonic()))
            complete = True
        finally:
            if not complete:
                # RevKit handles TERM and stops its separately supervised harness.
                # Kill the original process group if graceful exit fails.
                for sig, grace in ((signal.SIGTERM, 1), (signal.SIGKILL, 0)):
                    try:
                        os.killpg(process.pid, sig)
                    except ProcessLookupError:
                        break
                    if grace:
                        try:
                            process.wait(timeout=grace)
                        except subprocess.TimeoutExpired:
                            pass
    return status, captured


def _git(repository: Path, env: dict[str, str], *args: str) -> str:
    status, result = _capture(
        ["git", "--no-replace-objects", "--no-optional-locks", *args],
        repository,
        env,
        timeout=10,
        limit=1024,
    )
    if status:
        raise Refused("The prepared Git objects do not resolve the pinned comparison.")
    return result.decode("ascii").removesuffix("\n")


def _object(value: object) -> dict[str, object]:
    if not isinstance(value, dict):
        raise Refused("RevKit did not return a JSON object.")
    return cast("dict[str, object]", value)


def _unique_object(pairs: list[tuple[str, object]]) -> dict[str, object]:
    result = dict(pairs)
    if len(result) != len(pairs):
        raise Refused("RevKit returned ambiguous JSON fields.")
    return result


def _document(data: bytearray) -> dict[str, object]:
    return _object(json.loads(data.decode("utf-8"), object_pairs_hook=_unique_object))


def _text(value: object, maximum: int) -> str:
    if (
        not isinstance(value, str)
        or not value.strip()
        or len(value.encode("utf-8")) > maximum
    ):
        raise Refused("RevKit returned missing or oversized text.")
    return value


def _path(value: object) -> str:
    path = _text(value, MAX_PATH_BYTES)
    if "\0" in path or any(part in {"", ".", ".."} for part in path.split("/")):
        raise Refused("RevKit returned a path outside the reviewed tree.")
    return path


def _digest(value: object) -> str:
    if not isinstance(value, str) or not DIGEST.fullmatch(value):
        raise Refused("RevKit did not bind the review input.")
    return value


def _schema(document: dict[str, object], kind: str) -> bool:
    version = document.get("schema_version")
    return document.get("kind") == kind and type(version) is int and version == 1


def _plan(
    document: dict[str, object],
    exact: dict[str, str],
    profile: str,
) -> _Plan:
    if (
        not _schema(document, "plan")
        or document.get("comparison") != exact
        or document.get("trusted_base") != exact["requested_base"]
        or document.get("checks") != []
        or document.get("tier") not in ("standard", "high")
        or _object(document.get("admission")).get("status") != "admitted"
    ):
        raise Refused(
            "Only an admitted, pinned trusted-base plan without project checks can run."
        )
    unit = document.get("unit")
    if not isinstance(unit, list) or not 1 <= len(unit) <= MAX_PATHS:
        raise Refused("The plan does not select a bounded, nonempty scope.")
    paths = [_path(path) for path in unit]
    capacity = _object(document.get("capacity"))
    units = capacity.get("units")
    if (
        len(set(paths)) != len(paths)
        or capacity.get("unassigned_selected_paths") != []
        or not isinstance(units, list)
        or len(units) != 1
    ):
        raise Refused("The comparison does not fit one fully assigned review request.")
    request = _object(units[0])
    bounds = _object(request.get("admission"))
    if request.get("paths") != paths or bounds.get("status") != "admitted":
        raise Refused("The admitted request does not match the selected paths.")
    for field, minimum, maximum in (
        ("changed_lines", 0, 3500),
        ("prompt_bytes", 1, 160 * 1024),
    ):
        value = bounds.get(field)
        if type(value) is not int or not minimum <= value <= maximum:
            raise Refused("The review request exceeds the worker's input limits.")
    files = document.get("files")
    if not isinstance(files, list):
        raise Refused("The plan did not classify the changed files.")
    selected: set[str] = set()
    base_paths: dict[str, str] = {}
    for row in map(_object, files):
        if _object(row.get("scope")).get("status") != "selected":
            continue
        path = _path(row.get("path"))
        old_path = _path(row.get("old_path", path))
        if path in selected or old_path in base_paths:
            raise Refused("The selected file paths are ambiguous.")
        selected.add(path)
        base_paths[old_path] = path
    if selected != set(paths):
        raise Refused("The review scope omits or adds classified files.")
    runtime = _object(_object(document.get("runtime")).get("selected"))
    adapter = runtime.get("adapter")
    if (
        runtime.get("profile") != profile
        or runtime.get("source") != "cli_profile"
        or not isinstance(adapter, str)
        or adapter not in ADAPTERS
    ):
        raise Refused("RevKit did not select the requested review profile.")
    model = _text(runtime.get("model"), 256)
    if adapter == "omp":
        provider, _, identifier = model.partition("/")
        if not provider or not identifier:
            raise Refused("The OMP profile must pin its provider and model.")
    binding = _object(document.get("input_binding"))
    for field in ("plan_sha256", "requirements_sha256"):
        _digest(binding.get(field))
    return _Plan(
        exact,
        paths,
        base_paths,
        binding,
        _digest(request.get("prompt_sha256")),
        profile,
        adapter,
        model,
    )


def _report(document: dict[str, object], status: int, plan: _Plan) -> Advisory:
    if status == 6 and _schema(document, "review_unconfigured"):
        return Advisory(Outcome.UNAVAILABLE, {})
    runtime = _object(document.get("runtime"))
    if (
        not _schema(document, "review")
        or document.get("comparison") != plan.comparison
        or document.get("trusted_base") != plan.comparison["requested_base"]
        or document.get("input_binding") != plan.input_binding
        or document.get("trust_mode") != "trusted_local"
        or document.get("checks") != []
        or "repository_context" in document
        or runtime.get("source") != "cli_profile"
        or runtime.get("profile") != plan.profile
        or runtime.get("adapter") != plan.adapter
        or runtime.get("requested_model") != plan.model
    ):
        raise Refused(
            "The result does not match the pinned diff-only plan and profile."
        )
    coverage = _object(document.get("coverage"))
    if coverage.keys() != set(plan.paths) or any(
        not isinstance(state, str) or state not in SETTLED | {"unsettled"}
        for state in coverage.values()
    ):
        raise Refused("RevKit coverage does not match the selected scope.")
    settled = sum(state != "unsettled" for state in coverage.values())
    findings = document.get("findings")
    if not isinstance(findings, list) or len(findings) > MAX_FINDINGS_PER_PATH * len(
        coverage
    ):
        raise Refused("RevKit did not return a bounded findings list.")
    location_counts: dict[str, int] = {}
    safe_findings: list[dict[str, object]] = []
    for finding in map(_object, findings):
        path = _path(finding.get("path"))
        side = finding.get("side")
        severity = finding.get("severity")
        line = finding.get("line")
        selected = plan.base_paths.get(path) if side == "base" else path
        if (
            selected not in coverage
            or side not in ("base", "head")
            or finding.get("commit") != plan.comparison[str(side)]
            or not isinstance(severity, str)
            or severity not in SEVERITIES
            or type(line) is not int
            or not 1 <= line <= 2**31 - 1
        ):
            raise Refused("RevKit returned a finding without a pinned path and line.")
        assert selected is not None
        count = location_counts.get(selected, 0) + 1
        if count > MAX_FINDINGS_PER_PATH or coverage[selected] == "settled_no_findings":
            raise Refused(
                "RevKit findings contradict the path coverage or exceed its limit."
            )
        location_counts[selected] = count
        safe_findings.append(
            {
                "path": path,
                "side": side,
                "severity": severity,
                "line": line,
                "note": _text(finding.get("note"), MAX_NOTE_BYTES),
            }
        )
    if any(
        state == "settled_with_findings" and path not in location_counts
        for path, state in coverage.items()
    ):
        raise Refused("RevKit marked a path as having findings without reporting any.")
    verdict = document.get("status")
    if verdict in ("clean", "findings"):
        units = document.get("unit_runs")
        if not isinstance(units, list) or len(units) != 1:
            raise Refused("RevKit did not complete the one admitted review request.")
        run = _object(units[0])
        observed_model = document.get("model")
        if plan.adapter == "omp":
            provider, _, model = plan.model.partition("/")
            observed_route = (
                document.get("provider") == provider and observed_model == model
            )
        elif plan.adapter == "claude_code":
            observed_route = observed_model == plan.model
        else:
            # Native Codex and Antigravity may not expose an observed model.
            observed_route = observed_model in (None, plan.model)
        findings_exit = (
            2 if any(finding["severity"] != "P3" for finding in safe_findings) else 0
        )
        if (
            not observed_route
            or document.get("reasons") != []
            or run.get("paths") != plan.paths
            or run.get("status") != verdict
            or run.get("request_sha256") != plan.request_digest
            or settled != len(coverage)
            or bool(safe_findings) != (verdict == "findings")
            or status != findings_exit
        ):
            raise Refused(
                "RevKit's verdict, coverage, request, route or exit status disagree."
            )
        outcome = Outcome.CLEAN if verdict == "clean" else Outcome.FINDINGS
    elif verdict == "incomplete" and status == 3:
        outcome = Outcome.INCOMPLETE
    elif verdict == "unavailable" and status == 6 and settled == 0 and not findings:
        outcome = Outcome.UNAVAILABLE
    else:
        raise Refused("RevKit's verdict and exit status disagree.")
    return Advisory(
        outcome,
        {
            "selected": len(coverage),
            "settled": settled,
            "findings": safe_findings,
        },
    )


def run_review(
    comparison: Comparison,
    repository: Path,
    *,
    revkit: Path,
    profile: str,
    timeout: int,
) -> Advisory:
    """Review a prepared object repository, under the already isolated non-root UID.

    The caller must provide an operator-owned executable and profile. No
    controller credentials or GitHub operations belong in this process.
    """
    try:
        if (
            os.geteuid() == 0
            or not revkit.is_absolute()
            or not PROFILE.fullmatch(profile)
            or type(timeout) is not int
            or not 1 <= timeout <= MAX_TIMEOUT_SECONDS
        ):
            raise Refused(
                "Use a non-root reviewer, an absolute RevKit path, a profile and a bounded timeout."
            )
        repository = repository.resolve(strict=True)
        revkit = revkit.resolve(strict=True)
        git_dir = repository / ".git"
        if (
            revkit.is_relative_to(repository)
            or git_dir.is_symlink()
            or not git_dir.is_dir()
            or any(entry.name != ".git" for entry in repository.iterdir())
        ):
            raise Refused("Use the prepared Git object repository without a checkout.")
        env = _environment(repository)
        base, head = commit_sha(comparison.base_sha), commit_sha(comparison.head_sha)
        for oid in (base, head):
            if (
                _git(repository, env, "rev-parse", "--verify", f"{oid}^{{commit}}")
                != oid
            ):
                raise Refused("A pinned Git object is not the requested commit.")
        merge_base = commit_sha(
            _git(repository, env, "merge-base", "--all", base, head)
        )
        exact = {"requested_base": base, "base": merge_base, "head": head}
        common = [
            "--repo",
            str(repository),
            "--base",
            base,
            "--head",
            head,
            "--profile",
            profile,
            "--format",
            "json",
        ]
        executable = str(revkit)
        status, data = _capture(
            [executable, "plan", *common],
            repository,
            env,
            timeout=30,
            limit=MAX_REPORT_BYTES,
        )
        if status != 0:
            return Advisory(Outcome.REFUSED if status == 1 else Outcome.UNAVAILABLE, {})
        plan = _plan(_document(data), exact, profile)
        status, data = _capture(
            [
                executable,
                "review",
                *common,
                "--trusted-local",
                "--context",
                "diff",
                "--no-metrics",
                "--timeout-seconds",
                str(timeout),
            ],
            repository,
            env,
            timeout=timeout + 5,
            limit=MAX_REPORT_BYTES,
        )
        if status not in (0, 2, 3, 6):
            return Advisory(Outcome.REFUSED if status == 1 else Outcome.UNAVAILABLE, {})
        return _report(_document(data), status, plan)
    except (Refused, UnicodeError, json.JSONDecodeError, RecursionError):
        return Advisory(Outcome.REFUSED, {})
    except (OSError, subprocess.TimeoutExpired):
        return Advisory(Outcome.UNAVAILABLE, {})
