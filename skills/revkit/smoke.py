#!/usr/bin/env python3
"""Local integration smoke, not an LLM behavior evaluation.

Run: python3 smoke.py /path/to/claude /path/to/released/revkit /path/to/setup-enabled/revkit
Uses actual CLI commands with scripted author and reviewer protocol responses only.
No inherited environment, user account, real project, or external provider.
Requires macOS sandbox-exec to restrict Claude and its children to the fixture port.
"""
import json
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


SKILL = "revkit"
MARKER = "Remaining arguments supply inputs for that operation"
REQ = "Names should be title-cased without altering existing acronyms."
MODEL = "fixture/model"


def blocks(request, role, kind):
    return [b for m in request["messages"] if m["role"] == role
            for b in m["content"] if isinstance(b, dict) and b["type"] == kind]


def result_json(request):
    content = blocks(request, "user", "tool_result")[-1]["content"]
    candidates = [content] if isinstance(content, str) else [b.get("text", "") for b in content]
    for value in candidates:
        for offset, char in enumerate(value):
            if char != "{":
                continue
            try:
                obj = json.JSONDecoder().raw_decode(value[offset:])[0]
            except json.JSONDecodeError:
                continue
            if isinstance(obj, dict) and "kind" in obj:
                return obj
    raise AssertionError(f"Missing CLI JSON in tool result: {str(content)[:300]}")


class LocalProvider:
    def __init__(self):
        self.steps = []
        self.requests = []
        self.errors = []
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if self.path.split("?")[0].endswith("/count_tokens"):
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.end_headers()
                    self.wfile.write(b'{"input_tokens":100}')
                    return
                owner.requests.append(request)
                try:
                    if not request.get("tools"):
                        answer = "Local fixture."
                    else:
                        answer = owner.steps.pop(0)(request)
                except (AssertionError, IndexError, KeyError, TypeError) as exc:
                    owner.errors.append(repr(exc))
                    answer = "Scripted fixture stopped."
                i = len(owner.requests)
                if isinstance(answer, str):
                    content = {"type": "text", "text": ""}
                    delta = {"type": "text_delta", "text": answer}
                    stop = "end_turn"
                else:
                    tool, args = answer
                    content = {"type": "tool_use", "id": f"toolu_{i}", "name": tool, "input": {}}
                    delta = {"type": "input_json_delta", "partial_json": json.dumps(args)}
                    stop = "tool_use"
                events = [
                    {"type": "message_start", "message": {"id": f"msg_{i}", "type": "message",
                     "role": "assistant", "model": "claude-haiku-4-5", "content": [],
                     "stop_reason": None, "stop_sequence": None,
                     "usage": {"input_tokens": 100, "output_tokens": 0}}},
                    {"type": "content_block_start", "index": 0, "content_block": content},
                    {"type": "content_block_delta", "index": 0, "delta": delta},
                    {"type": "content_block_stop", "index": 0},
                    {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None},
                     "usage": {"output_tokens": 10}},
                    {"type": "message_stop"},
                ]
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                for event in events:
                    self.wfile.write(f'event: {event["type"]}\ndata: {json.dumps(event)}\n\n'.encode())

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()


def bash_step(command):
    return lambda _: ("Bash", {"command": command, "description": "Run the exact local fixture command"})


def exercise(claude, released, preview, root, provider):
    home = root / "home"
    home.mkdir()
    install = home / ".claude" / "skills" / SKILL
    install.mkdir(parents=True)
    shutil.copyfile(Path(__file__).with_name("SKILL.md"), install / "SKILL.md")
    repo = root / "repo"
    repo.mkdir()
    env = {"HOME": str(home), "CLAUDE_CONFIG_DIR": str(home / ".claude"),
           "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "TERM": "dumb",
           "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{provider.server.server_port}",
           "ANTHROPIC_AUTH_TOKEN": "stub", "DISABLE_AUTOUPDATER": "1",
           "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "NO_PROXY": "127.0.0.1",
           "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1",
           "GIT_AUTHOR_NAME": "Fixture", "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
           "GIT_COMMITTER_NAME": "Fixture", "GIT_COMMITTER_EMAIL": "fixture@example.invalid"}

    def local(*args):
        return subprocess.check_output(args, cwd=repo, env=env, text=True).strip()

    local("git", "init", "-qb", "main")
    local(released, "init")
    (repo / "title.py").write_text("def title(name):\n    return name\n")
    local("git", "add", ".")
    local("git", "commit", "-qm", "base")
    base = local("git", "rev-parse", "HEAD")
    (repo / "base-only.txt").write_text("Trusted branch advanced.\n")
    local("git", "add", "base-only.txt")
    local("git", "commit", "-qm", "advance trusted base")
    trusted_base = local("git", "rev-parse", "HEAD")
    local("git", "remote", "add", "origin", "https://example.invalid/fixture")
    local("git", "update-ref", "refs/remotes/origin/main", trusted_base)
    local("git", "symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main")
    local("git", "checkout", "-qb", "feature", base)
    (repo / "title.py").write_text("def title(name):\n    return name.strip().title()\n")
    local("git", "commit", "-qam", "ordinary change")
    head = local("git", "rev-parse", "HEAD")
    for i in range(26):
        (repo / f"extra-{i:02}.py").write_text(f"value = {i}\n")
    (repo / "oversized.py").write_text("value = 123\n" * 6000)
    local("git", "add", ".")
    local("git", "commit", "-qm", "large ordinary change")
    refused_head = local("git", "rev-parse", "HEAD")

    for complete in (True, False):
        marker = root / ("complete" if complete else "incomplete")
        harness = root / f"reviewer-{complete}"
        completion = {"complete": complete, "verdicts": [{"path": "title.py", "verdict": "finding",
                      "findings": [{"severity": "P2", "anchor_id": "a3",
                                    "note": "Title case transforms existing acronyms."}]}]}
        events = [{"type": "message_end", "message": {"role": "assistant", "stopReason": "stop",
                   "model": "fixture-model", "provider": "fixture-observed",
                   "content": [{"type": "text", "text": json.dumps(completion)}]}},
                  {"type": "agent_end", "isTerminal": complete, "yielded": True}]
        harness.write_text("#!/bin/sh\ncase \" $* \" in\n"
                           "  *' --no-session '*' --no-tools '*' --model fixture/model '*) ;;\n"
                           "  *) exit 61 ;;\nesac\n"
                           f"printf '1\\n' >> {shlex.quote(str(marker))}\n"
                           "printf '%s\\n' " + " ".join(shlex.quote(json.dumps(e)) for e in events) + "\n")
        harness.chmod(0o700)

    settings = home / ".revkit" / "settings.toml"
    settings.parent.mkdir(mode=0o700)
    settings.write_text(
        f'[profiles.fixture]\nadapter="omp"\nexecutable="{root / "reviewer-False"}"\nmodel="{MODEL}"\n'
        f'[profiles.complete]\nadapter="omp"\nexecutable="{root / "reviewer-True"}"\nmodel="{MODEL}"\n'
    )
    released_profiles = "--profile" in local(released, "review", "--help")

    def session(prompt, steps, commands, resume=None):
        provider.steps = list(steps)
        provider.errors.clear()
        args = [claude, "-p", prompt, "--model", "claude-haiku-4-5", "--setting-sources", "user",
                "--strict-mcp-config", "--tools", "Skill,Bash", "--output-format", "stream-json", "--verbose"]
        if resume:
            args += ["--resume", resume]
        args += ["--allowedTools", "Skill"] + [f"Bash({c})" for c in commands]
        sandbox = shutil.which("sandbox-exec")
        if sandbox is None:
            raise RuntimeError("This smoke requires macOS sandbox-exec for loopback-only execution")
        policy = (
            '(version 1) (allow default) (deny network*) '
            f'(allow network-outbound (remote ip "localhost:{provider.server.server_port}"))'
        )
        args = [sandbox, "-p", policy, *args]
        run = subprocess.run(args, cwd=repo, env=env, text=True, capture_output=True, timeout=25)
        assert run.returncode == 0, run.stderr
        stream = [json.loads(l) for l in run.stdout.splitlines()]
        init = next(e for e in stream if e.get("subtype") == "init")
        assert SKILL in init["skills"] and SKILL in init["slash_commands"] and not init["mcp_servers"], init
        assert init["permissionMode"] == "default", init
        final = next(e for e in stream if e.get("type") == "result")
        assert not final["is_error"] and not final["permission_denials"] and not provider.steps and not provider.errors, (final.get("result"), final["permission_denials"], provider.errors, len(provider.steps))
        return init["session_id"], final["result"]

    saved_runs = {}

    for label, binary, natural, refused, approve, complete in (
        ("released-approved", released, True, False, True, True),
        ("released-refused", released, False, True, False, True),
        ("preview-approved", preview, False, False, True, True),
        ("preview-declined", preview, True, False, False, False),
        ("preview-incomplete", preview, False, False, True, False),
        ("preview-refused", preview, False, True, False, False),
    ):
        target = refused_head if refused else head
        local("git", "checkout", "-qB", "feature", target)
        harness = root / f"reviewer-{complete}"
        marker = root / ("complete" if complete else "incomplete")
        previous = marker.read_text() if marker.exists() else ""
        current = binary == preview
        profile = "complete" if complete else "fixture"
        if current:
            local(preview, "setup", "--profile", profile)
        route = ["--profile", profile] if current else ["--harness", str(harness), "--model", MODEL]
        common = [binary, "--repo", str(repo)]
        requirements = "" if label == "preview-approved" else REQ
        exact = ["--base", trusted_base, "--head", target, "--requirements", requirements]
        version, top, plan_help, doctor_help, review_help = [shlex.join(common + c) for c in (
            ["--version"], ["--help"], ["plan", "--help"], ["doctor", "--help"], ["review", "--help"])]
        default_inputs = ["--requirements", requirements] if requirements else []
        plan = shlex.join(common + ["plan"] + (default_inputs if current else exact) + ["--format", "json"])
        doctor = shlex.join(common + ["doctor", "--base", trusted_base] + route + ["--format", "json"])
        trust = [] if current else ["--trusted-local"]
        review = shlex.join(common + ["review"] + exact + route + trust + ["--timeout-seconds", "10", "--no-metrics", "--format", "json"])
        inspections = [version, top, plan_help, doctor_help, review_help]

        def discover(request):
            assert SKILL in json.dumps(request)
            return "Skill", {"skill": SKILL, "args": "review"}

        def start(request):
            assert MARKER in json.dumps(request), "Skill workflow did not reach the model"
            assert "Invocation arguments: `review" in json.dumps(request)
            return bash_step(version)(request)

        def after_plan(request):
            plan_result = result_json(request)
            assert plan_result["comparison"]["head"] == target
            assert plan_result["comparison"]["base"] == base
            assert plan_result["comparison"]["requested_base"] == trusted_base
            assert plan_result["admission"]["status"] == ("over_limit" if refused else "admitted"), plan_result["admission"]
            if current:
                assert plan_result["runtime"]["trusted"] is True
                selected = plan_result["runtime"]["selected"]
                assert selected["profile"] == profile and selected["adapter"] == "omp"
            if refused:
                return f"Plan refused: {plan_result['admission']['reasons']}; no review dispatched."
            return bash_step(doctor)(request)

        def consent(request):
            readiness = result_json(request)
            assert readiness["ready"] and readiness["executable"] == str(harness)
            return f"Approve disclosure of the exact plan for trusted base {trusted_base}, merge base {base}, head {target}, {requirements}, {MODEL}, local fixture only, 10 seconds, no checks?"

        prompt = ("Use Revkit to review committed changes" if natural else f"/{SKILL} review")
        prompt += f" Fixture repository {repo}. Use {binary}, local fixture only, 10 seconds. Prepare only."
        if not current:
            prompt += f" Trusted base {trusted_base}, head {target}, requirements: {REQ}, use {harness}, model {MODEL}."
        elif requirements:
            prompt += f" Requirements: {requirements}."
        first_steps = ([discover] if natural else []) + [start] + [bash_step(c) for c in inspections[1:]] + [bash_step(plan), after_plan]
        if not refused:
            first_steps += [consent]
        session_id, summary = session(prompt, first_steps, inspections + [plan, doctor])
        assert (marker.read_text() if marker.exists() else "") == previous
        assert ("Plan refused" if refused else "Approve disclosure") in summary
        if not refused:
            if not approve:
                _, summary = session("I decline the exact disclosure. Do not dispatch.", [lambda _: "Declined; no review dispatched."], [], session_id)
                assert "Declined" in summary
            else:
                if label == "preview-approved":
                    # The branch moves after preparation. The approved request
                    # still targets the pinned commit, not the new HEAD.
                    local("git", "checkout", "-qB", "feature", refused_head)
                expected = "findings" if complete else "incomplete"

                def findings(request):
                    report = result_json(request)
                    assert report["status"] == expected and report["comparison"]["head"] == target, report
                    assert report["comparison"]["requested_base"] == trusted_base
                    assert report["comparison"]["base"] == base
                    assert report["findings"][0]["severity"] == "P2" and report["checks"] == []
                    return bash_step(shlex.join(common + ["findings", "--run", report["run_id"], "--format", "json"]))(request)

                def finish(request):
                    saved = result_json(request)
                    assert saved["status"] == expected and saved["findings"][0]["severity"] == "P2", saved
                    saved_runs[binary] = saved
                    return f"{expected}; run {saved['run_id']}; actual coverage {saved['coverage']}; no push."

                _, summary = session("I explicitly approve that exact fixture plan and destination, route, limits and single review; no checks or changes.",
                                     [bash_step(review), findings, finish],
                                     [review, shlex.join(common + ["findings", "--run"]) + " *"], session_id)
                assert expected in summary and "actual coverage" in summary
        assert (marker.read_text() if marker.exists() else "") == previous + ("1\n" if approve else "")
        print(f"PASS {label}: {summary}")

    def operation_start(operation, first_command=None):
        def check(request):
            payload = json.dumps(request)
            assert MARKER in payload
            if operation:
                assert f"Invocation arguments: `{operation}" in payload
            if first_command:
                return bash_step(first_command)(request)
            return "Operations: doctor, plan, review, findings, disposition, rounds, receipt, verify."
        return check

    for operation in ("", "unknown-operation"):
        _, summary = session(f"/{SKILL} {operation}".rstrip(), [operation_start(operation)], [])
        assert "Operations:" in summary
        print(f"PASS menu ({operation or 'no arguments'}): {summary}")

    # Individually selected operations must not need a new review. The model
    # is scripted; confirm argument delivery and actual offline CLI results.
    saved = saved_runs[preview]
    run_id = saved["run_id"]
    finding_id = saved["findings"][0]["id"]
    preview_common = [preview, "--repo", str(repo)]
    comparison = ["--base", trusted_base, "--head", head, "--requirements", REQ]
    receipt_file = root / "receipt.json"

    def offline(operation, common, args, expected_kind, check, prompt_args=""):
        command = shlex.join(common + args + (["--format", "json"] if operation != "receipt" else []))
        def finish_operation(request):
            result = result_json(request)
            assert result["kind"] == expected_kind, result
            check(result)
            return f"{operation}: {expected_kind}; no reviewer dispatched."
        _, text = session(f"/{SKILL} {operation} {prompt_args}", [operation_start(operation, command), finish_operation], [command])
        assert expected_kind in text
        print(f"PASS offline {text}")

    def check_doctor(result):
        assert result["ready"] and result["executable"] == str(root / "reviewer-False"), result

    def check_plan(result):
        assert result["admission"]["status"] == "admitted" and result["comparison"]["head"] == head, result

    def check_findings(result):
        assert result["run_id"] == run_id and result["status"] == "incomplete", result

    def check_disposition(result):
        assert not result["changes_review_verdict"] and not result["observations"], result

    def check_rounds(result):
        assert result["followups_remaining"] == 3 and not result["changes_review_verdict"], result

    def check_receipt(result):
        assert result["evidence"]["status"] == "incomplete", result
        receipt_file.write_text(json.dumps(result))

    def check_verify(result):
        assert result["exit_code"] == 3 and not result["authenticated"] and result["head"] == head, result

    offline("doctor", preview_common, ["doctor", "--base", trusted_base, "--profile", "fixture"], "doctor", check_doctor, "profile fixture")
    offline("plan", preview_common, ["plan"] + comparison, "plan", check_plan, f"base {trusted_base} head {head}")
    offline("findings", preview_common, ["findings", "--run", run_id], "findings", check_findings, run_id)
    offline("disposition", preview_common, ["disposition", "show"] + comparison + ["--run", run_id, "--finding", finding_id], "dispositions", check_disposition, f"show {run_id} {finding_id}")
    offline("rounds", preview_common, ["rounds", "--run", run_id, "--requirements", REQ], "review_rounds", check_rounds, run_id)
    offline("receipt", preview_common, ["receipt", "export", "--run", run_id], "receipt", check_receipt, f"export {run_id}")
    offline("verify", preview_common, ["verify"] + comparison + ["--receipt", str(receipt_file)], "verification", check_verify, str(receipt_file))

    # A named profile is not evidence of native adapter support. The pinned
    # preview must report an unsupported configuration, not select OMP.
    settings.write_text(f'[profiles.native]\nadapter="claude_code"\nexecutable="{claude}"\nmodel="{MODEL}"\n')
    for binary in (released, preview):
        usage = shlex.join([binary, "review", "--help"])
        native = shlex.join([binary, "--repo", str(repo), "plan", "--base", trusted_base, "--head", head,
                            "--requirements", REQ, "--profile", "native", "--format", "json"])

        def native_start(request):
            assert MARKER in json.dumps(request)
            return bash_step(usage)(request)

        def native_gate(request):
            has_profile = binary == preview or released_profiles
            assert ("--profile" in json.dumps(blocks(request, "user", "tool_result")[-1])) == has_profile
            if not has_profile:
                return "Native route unsupported; no fallback or dispatch."
            return bash_step(native)(request)

        def native_refused(request):
            assert result_json(request)["kind"] == "error"
            return "Native route unsupported; no fallback or dispatch."

        has_profile = binary == preview or released_profiles
        steps = [native_start, native_gate] + ([native_refused] if has_profile else [])
        _, summary = session(f"/{SKILL} review Use native Claude Code with {binary}, profile native, no fallback.",
                             steps, [usage] + ([native] if has_profile else []))
        assert "Native route unsupported" in summary
        print(f"PASS native-unavailable ({Path(binary).parent}): {summary}")

    # A valid native profile still cannot start a child reviewer inside the
    # actual Claude author session. Exercise the adapter guard with synthetic
    # source and the same loopback-only network policy.
    settings.write_text(f'[profiles.native]\nadapter="claude_code"\nexecutable="{claude}"\nmodel="claude-sonnet-5-5"\n')
    local("git", "checkout", "-qB", "feature", head)
    local(preview, "setup", "--profile", "native")
    nested = shlex.join(preview_common + ["review", "--format", "json"])

    def nested_refused(request):
        report = result_json(request)
        assert report["status"] == "unavailable", report
        assert any("independent invocation" in reason for reason in report["reasons"]), report
        return "Native nested invocation unavailable; no fallback."

    _, summary = session("Run the local synthetic native-route guard fixture from this author session.",
                         [bash_step(nested), nested_refused], [nested])
    assert "Native nested invocation unavailable" in summary
    print(f"PASS native-nested-guard: {summary}")
    assert (root / "complete").read_text() == "1\n1\n"
    assert (root / "incomplete").read_text() == "1\n"


if __name__ == "__main__":
    if len(sys.argv) != 4:
        raise SystemExit(__doc__)
    paths = [str(Path(p).resolve(strict=True)) for p in sys.argv[1:]]
    with tempfile.TemporaryDirectory(prefix="revkit-claude-skill-") as temporary:
        provider = LocalProvider()
        try:
            exercise(*paths, Path(temporary), provider)
        finally:
            provider.close()
