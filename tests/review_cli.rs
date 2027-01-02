#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

fn isolated_command(program: &str) -> Command {
    let mut command = Command::new(program);
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(key);
        }
    }
    command
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

struct Repo(tempfile::TempDir);

impl Repo {
    fn new() -> Self {
        let repo = Self(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "-b", "main"]);
        repo
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn git(&self, args: &[&str]) -> String {
        let output = isolated_command("git")
            .args(["-c", "core.excludesFile=/dev/null"])
            .args(args)
            .current_dir(self.root())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {:?}", output);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn write(&self, path: &str, contents: &str) {
        let path = self.root().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn checkpoint(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn cli(&self, code: i32, args: &[&str]) -> Value {
        serde_json::from_slice(&self.cli_stdout(code, args)).unwrap()
    }

    fn cli_stdout(&self, code: i32, args: &[&str]) -> Vec<u8> {
        let output = isolated_command(env!("CARGO_BIN_EXE_revkit"))
            .args(args)
            .current_dir(self.root())
            .env("HOME", self.root().join(".git"))
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}: {}: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn runner(&self, name: &str, script: &str) -> PathBuf {
        let path = format!(".git/{name}");
        self.write(&path, &format!("#!/bin/sh\n{script}\n"));
        let path = self.root().join(path);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn stub(&self, completion: Value, terminal: bool) -> PathBuf {
        let messages = json!({"type":"message_end", "message":{
            "role":"assistant", "stopReason":"stop", "model":"scripted-model",
            "provider":"fixture-observed",
            "usage":{"input":420,"output":25}, "content":[{"type":"text", "text":completion.to_string()}]}});
        self.runner(
            "offline-reviewer",
            &format!(
                r#"
case " $* " in
  *' --no-session '*' --no-tools '*' --model fixture/model '*) ;;
  *) exit 61 ;;
esac
[ ! -e .git ] || exit 62
cat <<'EVENTS'
{messages}
{{"type":"agent_end","isTerminal":{terminal},"yielded":true}}
EVENTS
"#
            ),
        )
    }

    fn review(&self, code: i32, stub: &Path, extra: &[&str]) -> Value {
        let mut args = vec![
            "review",
            "--base",
            "main",
            "--trusted-local",
            "--harness",
            stub.to_str().unwrap(),
            "--model",
            "fixture/model",
            "--format",
            "json",
        ];
        args.extend(extra);
        self.cli(code, &args)
    }
}

fn guided_setup(repo: &Repo, home: &Path, answers: &str) -> (i32, String) {
    let mut child = isolated_command(env!("CARGO_BIN_EXE_revkit"))
        .current_dir(repo.root())
        .env("HOME", home)
        // Keep PATH discovery deterministic; an absolute fixture path is still allowed.
        .env("PATH", "/usr/bin:/bin")
        .args(["setup", "--guided"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(answers.as_bytes())
        .unwrap();
    let Output {
        status,
        stdout,
        stderr,
    } = child.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap()
    );
    (status.code().unwrap(), text)
}

#[test]
fn guided_setup_omp_reviews_pinned_source_and_preserves_incomplete_coverage() {
    let repo = Repo::new();
    repo.write("preview.txt", "disabled\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("preview.txt", "live\n");
    let head = repo.checkpoint("head");
    repo.write("preview.txt", "uncommitted\n");
    let home = tempfile::tempdir().unwrap();
    let capture = repo.root().join(".git/guided-prompt");
    let payload = verdicts(&[finding("preview.txt", "a2")]);
    repo.stub(payload.clone(), true);
    let runner = repo.runner(
        "guided-omp",
        "dir=$(dirname -- \"$0\")\ncat > \"$dir/guided-prompt\"\nexec \"$dir/offline-reviewer\" \"$@\" < \"$dir/guided-prompt\"",
    );
    let (code, preview) = guided_setup(
        &repo,
        home.path(),
        &format!("my-omp\n1\n{}\nfixture/model\nyes\n", runner.display()),
    );
    assert_eq!(code, 0, "{preview}");
    assert!(preview.contains("route: omp"));
    assert!(preview.contains("Default review context: diff"));
    assert!(
        preview.find("Model selector: \"fixture/model\"").unwrap()
            < preview.find("Type yes").unwrap()
    );

    let invoke = |expected, args: &[&str]| {
        let out = isolated_command(env!("CARGO_BIN_EXE_revkit"))
            .current_dir(repo.root())
            .env("HOME", home.path())
            .args(args)
            .args(["--base", "main", "--format", "json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(expected), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let doctor = invoke(0, &["doctor"]);
    let plan = invoke(0, &["plan"]);
    assert_eq!(doctor["account_access"], "unverified");
    assert_eq!(doctor["runtime"]["selected"]["profile"], "my-omp");
    assert_eq!(doctor["default_review_context"], "diff");
    assert_eq!(
        plan["runtime"]["selected"]["source"],
        "trusted_repository_profile"
    );
    assert_eq!(plan["runtime"]["selected"]["model"], "fixture/model");
    assert_eq!(plan["default_review_context"], "diff");

    let other = Repo::new();
    let out = isolated_command(env!("CARGO_BIN_EXE_revkit"))
        .current_dir(other.root())
        .env("HOME", home.path())
        .args(["doctor", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(6), "{out:?}");
    let elsewhere: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(elsewhere["runtime"]["selected"].is_null(), "{elsewhere}");

    assert!(
        !capture.exists(),
        "setup, doctor and plan must not dispatch"
    );

    let report = invoke(2, &["review"]);
    assert_eq!(report["runtime"]["profile"], "my-omp");
    assert_eq!(report["findings"][0]["line"], 1);
    assert_eq!(report["findings"][0]["excerpt"], "live");
    assert_eq!(report["findings"][0]["commit"], head);
    assert_eq!(
        report["coverage"],
        json!({"preview.txt":"settled_with_findings"})
    );
    let request = fs::read_to_string(&capture).unwrap();
    assert!(request.contains("+live") && !request.contains("uncommitted"));
    repo.stub(payload, false);
    let incomplete = invoke(3, &["review"]);
    assert_eq!(incomplete["status"], "incomplete");
    assert_eq!(incomplete["coverage"]["preview.txt"], "unsettled");
}

#[test]
fn guided_setup_cancellation_and_invalid_choices_leave_settings_intact() {
    let repo = Repo::new();
    repo.write("preview.txt", "base\n");
    repo.checkpoint("base");
    let runner = repo.runner("guided-not-launched", "touch \"$HOME/started\"; exit 88");
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join(".revkit");
    let missing = home.path().join("missing-codex");
    for (answers, expected) in [
        (
            format!("work\n3\n{}\n", missing.display()),
            "not found or is not executable",
        ),
        (
            format!("work\n2\n{}\nsonnet\nyes\n", runner.display()),
            "Invalid model selector",
        ),
        (
            format!("work\n3\n{}\nauto\nyes\n", runner.display()),
            "Invalid model selector",
        ),
        (
            format!("work\n4\n{}\nlatest\nyes\n", runner.display()),
            "Invalid model selector",
        ),
    ] {
        let (code, text) = guided_setup(&repo, home.path(), &answers);
        assert_eq!(code, 1, "{text}");
        assert!(text.contains(expected), "{text}");
        assert!(!text.contains("Type yes"), "{text}");
        assert!(!settings.exists(), "{text}");
    }
    for answer in ["no\n", ""] {
        let (code, text) = guided_setup(
            &repo,
            home.path(),
            &format!("work\n1\n{}\n\n{answer}", runner.display()),
        );
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("OMP's configured default (not inspected)"),
            "{text}"
        );
        assert!(text.contains("Setup cancelled"), "{text}");
        assert!(!settings.exists());
    }
    fs::create_dir(&settings).unwrap();
    let path = settings.join("settings.toml");
    let initial = format!(
        "[runtime]\ndefault='keep'\ncontext='repository'\n[metrics]\nenabled=false\n[profiles.keep]\nadapter='omp'\nexecutable={runner:?}\nuse_default_model=true\n[profiles.work]\nadapter='antigravity'\nexecutable={runner:?}\nmodel='fixture-model'\nuse_default_model=false\n"
    );
    fs::write(&path, &initial).unwrap();
    let (code, text) = guided_setup(&repo, home.path(), "work\nno\n");
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("Default review context: diff"));
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);
    assert!(!settings.join("settings.lock").exists());
    let (code, text) = guided_setup(&repo, home.path(), "work\nyes\n");
    assert_eq!(code, 0, "{text}");
    let written: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let initial: toml::Table = toml::from_str(&initial).unwrap();
    for table in ["runtime", "metrics", "profiles"] {
        assert_eq!(written[table], initial[table]);
    }
    assert_eq!(
        written["trusted_repositories"][repo.root().canonicalize().unwrap().to_str().unwrap()]
            .as_str(),
        Some("work")
    );
    assert!(!home.path().join("started").exists());
}

fn clean(path: &str) -> Value {
    json!({"path":path,"verdict":"clean","findings":[]})
}
fn finding(path: &str, anchor_id: &str) -> Value {
    json!({"path":path,"verdict":"finding","findings":[{"severity":"P2","anchor_id":anchor_id,"note":"Preview uses the live delivery mode."}]})
}
fn verdicts(rows: &[Value]) -> Value {
    json!({"complete":true,"verdicts":rows})
}

fn assert_legacy_binding(unit: &Value, whole: &Value) {
    let legacy = &unit["full_input_binding"];
    let automatic = &whole["input_binding"];
    assert!(legacy.get("capacity_version").is_none());
    assert_eq!(automatic["capacity_version"], 1);
    assert_eq!(
        legacy["requirements_sha256"],
        automatic["requirements_sha256"]
    );
    assert_eq!(legacy["prompt_sha256"], automatic["prompt_sha256"]);
    assert_ne!(legacy["plan_sha256"], automatic["plan_sha256"]);
}

#[test]
fn one_command_review_uses_operator_trust_and_local_remote_default() {
    let repo = Repo::new();
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        isolated_command(env!("CARGO_BIN_EXE_revkit"))
            .args(args)
            .current_dir(repo.root())
            .env("HOME", home.path())
            .output()
            .unwrap()
    };
    repo.write("delivery.py", "def delivery():\n    return 'dry-run'\n");
    let base = repo.checkpoint("base");
    repo.git(&["remote", "add", "origin", "https://example.invalid/repo"]);
    repo.git(&["update-ref", "refs/remotes/origin/main\u{a0}", &base]);
    repo.git(&["checkout", "-qb", "feature"]);
    repo.write("delivery.py", "def delivery():\n    return 'live'\n");
    let head = repo.checkpoint("feature");
    repo.stub(verdicts(&[finding("delivery.py", "a3")]), true);
    let stub = repo.runner(
        "capture-review-prompt",
        "dir=$(dirname -- \"$0\")\ncat > \"$dir/captured-prompt\"\nexec \"$dir/offline-reviewer\" \"$@\" < \"$dir/captured-prompt\"",
    );
    let settings = home.path().join(".revkit/settings.toml");
    fs::create_dir(settings.parent().unwrap()).unwrap();
    fs::write(&settings, format!(
        "[runtime]\ndefault='other'\n[profiles.fixture]\nadapter='omp'\nexecutable={:?}\nmodel='fixture/model'\n[profiles.other]\nadapter='omp'\nexecutable='not-a-reviewer'\nuse_default_model=true\n",
        stub.to_str().unwrap()
    )).unwrap();
    // A checkout may reference a runtime profile but cannot grant itself trust.
    repo.write(".revkit/settings.toml", "[runtime]\nprofile='other'\n");
    let refused = run(&["review"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("revkit setup"));
    assert!(!repo.root().join(".git/revkit").exists());
    assert!(run(&["setup", "--profile", "fixture"]).status.success());
    assert!(run(&["setup"]).status.success());
    // Independent registrations share the same settings and preserve the original default.
    let second = Repo::new();
    let third = Repo::new();
    let register = |other: &Repo, profile| {
        isolated_command(env!("CARGO_BIN_EXE_revkit"))
            .args(["setup", "--profile", profile])
            .current_dir(other.root())
            .env("HOME", home.path())
            .output()
            .unwrap()
    };
    let (second_result, third_result) = std::thread::scope(|scope| {
        let left = scope.spawn(|| register(&second, "other"));
        let right = scope.spawn(|| register(&third, "fixture"));
        (left.join().unwrap(), right.join().unwrap())
    });
    assert!(second_result.status.success(), "{second_result:?}");
    assert!(third_result.status.success(), "{third_result:?}");
    let saved: toml::Value = toml::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(saved["runtime"]["default"].as_str(), Some("other"));
    let registrations = saved["trusted_repositories"].as_table().unwrap();
    for (registered, profile) in [(&repo, "fixture"), (&second, "other"), (&third, "fixture")] {
        let path = registered.root().canonicalize().unwrap();
        assert_eq!(
            registrations[path.to_str().unwrap()].as_str(),
            Some(profile)
        );
    }
    // Missing remote HEAD must not be guessed from the local branch name.
    let refused = run(&["review"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--base"));
    repo.git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main\u{a0}",
    ]);
    // Dirty bytes are not sent, even when they change the finding's line.
    let dirty_sentinel = "worktree-only-content-not-in-commit";
    repo.write("delivery.py", dirty_sentinel);
    let reviewed = run(&["review"]);
    let text = String::from_utf8(reviewed.stdout).unwrap();
    assert_eq!(
        reviewed.status.code(),
        Some(2),
        "{text}: {}",
        String::from_utf8_lossy(&reviewed.stderr)
    );
    assert!(
        text.contains(&format!("Reviewing {base}..{head}")),
        "{text}"
    );
    assert!(text.contains("Uncommitted changes are not reviewed."));
    assert!(text.contains("delivery.py:2"), "{text}");
    assert!(text.contains("Coverage: 1/1 paths settled"), "{text}");
    let prompt = fs::read_to_string(repo.root().join(".git/captured-prompt")).unwrap();
    assert!(prompt.contains("return 'live'"));
    assert!(!prompt.contains(dirty_sentinel));
    let plan = run(&["plan", "--format", "json"]);
    assert!(plan.status.success());
    let plan: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan["comparison"]["head"], head);
    assert_eq!(plan["comparison"]["base"], base);
    assert_eq!(plan["runtime"]["selected"]["profile"], "fixture");
    let explicit = run(&["plan", "--profile", "other", "--format", "json"]);
    assert!(explicit.status.success());
    let explicit: Value = serde_json::from_slice(&explicit.stdout).unwrap();
    assert_eq!(explicit["runtime"]["selected"]["profile"], "other");
}

#[test]
fn setup_plan_and_rule_provenance_use_only_pinned_git_inputs() {
    let repo = Repo::new();
    let init = repo.cli(0, &["init", "--format", "json"]);
    assert_eq!(
        init["files"],
        json!([
            {"path":".revkit/config.toml","status":"created"},
            {"path":".revkit/policy.toml","status":"created"}
        ])
    );
    assert!(repo.root().join(".revkit/config.toml").is_file());
    assert!(repo.root().join(".revkit/policy.toml").is_file());
    repo.write(
        ".revkit/config.toml",
        "version=1\n[scope]\nexclude=['skip.txt']\n[checks]\nsyntax='exit 1'\n",
    );
    repo.cli(0, &["init", "--format", "json"]);
    assert!(
        fs::read_to_string(repo.root().join(".revkit/config.toml"))
            .unwrap()
            .contains("exit 1")
    );
    repo.write("delivery.py", "def delivery():\n    return 'dry-run'\n");
    repo.write("obsolete.txt", "Deleted context.\n");
    repo.write(
        ".revkit/rules/delivery.md",
        "---\nid: delivery\npaths: ['**/*.py']\n---\nPreview must not send.\n",
    );
    let merge_base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("delivery.py", "def delivery():\n    return 'live'\n");
    repo.write(
        ".revkit/rules/delivery.md",
        "---\nid: head-only\n---\nDo not review.\n",
    );
    repo.write(".env", "fixture-secret\n");
    repo.write("skip.txt", "excluded\n");
    repo.write("binary.dat", "a\0b");
    symlink(".env", repo.root().join("link")).unwrap();
    fs::remove_file(repo.root().join("obsolete.txt")).unwrap();
    let head = repo.checkpoint("change");
    repo.git(&["checkout", "-q", "main"]);
    repo.write(
        ".revkit/rules/delivery.md",
        "---\nid: delivery\npaths: ['**/*.py']\n---\nPreview must return dry-run.\n",
    );
    let trusted = repo.checkpoint("base policy update");
    repo.git(&["checkout", "-q", "change"]);
    repo.write("delivery.py", "unstaged bytes\n");
    let plan = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    assert_eq!(plan["comparison"]["base"], merge_base);
    assert_eq!(plan["trusted_base"], trusted);
    assert_eq!(plan["comparison"]["head"], head);
    assert_eq!(plan["admission"]["status"], "admitted");
    let readiness = &plan["review_readiness"];
    assert_eq!(readiness["selected_paths"], 2);
    assert_eq!(readiness["model_admitted_paths"], 2);
    assert_eq!(readiness["selected_not_admitted"], 0);
    assert_eq!(readiness["context_only_paths"], 1);
    assert_eq!(readiness["excluded_entries"], 4);
    assert_eq!(readiness["recovery"], json!([]));
    assert_eq!(plan["checks"][0]["name"], "syntax");
    let rules = plan["rules"].as_array().unwrap();
    assert!(rules.iter().any(|rule| rule["id"] == "delivery"
        && rule["body"].as_str().unwrap().contains("return dry-run")));
    assert!(!rules.iter().any(|rule| rule["id"] == "head-only"));
    for (reason, path) in [
        ("binary", "binary.dat"),
        ("unsupported_object", "link"),
        ("deleted", "obsolete.txt"),
        ("exclude", "skip.txt"),
    ] {
        assert!(
            plan["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|file| file["scope"]["reason"] == reason && file["path"] == path)
        );
    }
    assert!(
        plan["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["scope"]["reason"] == "secret_path" && file["path"].is_null())
    );
    assert!(!repo.root().join(".git/revkit").exists());
    let root = repo.cli(0, &["plan", "--commit", &merge_base, "--format", "json"]);
    assert_eq!(root["admission"]["status"], "admitted");
    assert!(root["comparison"]["base"].is_null());
    let stub = repo.runner("doctor-runner", "exit 61");
    let doctor = repo.cli(
        0,
        &[
            "doctor",
            "--harness",
            stub.to_str().unwrap(),
            "--base",
            "main",
            "--format",
            "json",
        ],
    );
    assert_eq!(doctor["ready"], true);
    assert_eq!(doctor["profile_checked"], false);
}

#[test]
fn text_output_distinguishes_request_size_from_harness_usage() {
    let repo = Repo::new();
    repo.write("display.py", "label = 'old'\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("display.py", "label = 'new'\n");
    repo.checkpoint("change");

    let plan = String::from_utf8(repo.cli_stdout(0, &["plan", "--base", "main"])).unwrap();
    assert!(plan.lines().any(|line| {
        line.contains("changed lines 2 / 3500; request bytes")
            && line.ends_with("(before harness context; not a token budget)")
    }));

    let stub = repo.stub(verdicts(&[clean("display.py")]), true);
    let missing = repo.root().join("missing-reviewer");
    for (harness, exit, tokens) in [
        (stub, 0, "input=420 output=25"),
        (missing, 6, "not reported"),
    ] {
        let report = repo.cli_stdout(
            exit,
            &[
                "review",
                "--base",
                "main",
                "--trusted-local",
                "--harness",
                harness.to_str().unwrap(),
                "--model",
                "fixture/model",
            ],
        );
        let report = String::from_utf8(report).unwrap();
        assert!(
            report.lines().any(|line| line.ends_with(tokens)),
            "{report}"
        );
    }
}

#[test]
fn review_distinguishes_typed_completion_and_preserves_verified_findings() {
    let repo = Repo::new();
    repo.write("delivery.py", "def delivery():\n    return 'dry-run'\n");
    repo.write("display.py", "return label\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("delivery.py", "def delivery():\n    return 'live'\n");
    repo.write("display.py", "return 'Status: ' + label\n");
    let head = repo.checkpoint("change");
    repo.write("delivery.py", "false dirty anchor\n");
    let anchor = finding("delivery.py", "a3");
    let unknown = repo.root().join("missing-executable");
    assert_eq!(
        repo.cli(
            1,
            &[
                "review",
                "--base",
                "main",
                "--harness",
                unknown.to_str().unwrap(),
                "--format",
                "json"
            ]
        )["kind"],
        "error"
    );
    assert!(!repo.root().join(".git/revkit").exists());
    assert_eq!(repo.review(6, &unknown, &[])["status"], "unavailable");
    assert_eq!(
        repo.review(
            0,
            &repo.stub(verdicts(&[clean("delivery.py"), clean("display.py")]), true),
            &[]
        )["status"],
        "clean"
    );
    let missing = repo.review(
        3,
        &repo.stub(verdicts(std::slice::from_ref(&anchor)), true),
        &[],
    );
    assert_eq!(missing["coverage"]["display.py"], "unsettled");
    assert_eq!(missing["coverage"]["delivery.py"], "settled_with_findings");
    assert_eq!(missing["findings"][0]["line"], 2);
    let invalid = repo.review(
        3,
        &repo.stub(
            verdicts(&[finding("delivery.py", "a999"), clean("display.py")]),
            true,
        ),
        &[],
    );
    assert_eq!(invalid["leads"][0]["reason"], "unknown_anchor_id");
    assert_eq!(invalid["findings"], json!([]));
    assert_eq!(invalid["coverage"]["display.py"], "settled_no_findings");
    let cross_file = repo.review(
        3,
        &repo.stub(
            verdicts(&[finding("delivery.py", "a5"), clean("display.py")]),
            true,
        ),
        &[],
    );
    assert_eq!(cross_file["leads"][0]["reason"], "anchor_path_mismatch");
    assert_eq!(cross_file["coverage"]["delivery.py"], "unsettled");
    assert_eq!(cross_file["findings"], json!([]));
    let nonterminal = repo.review(
        3,
        &repo.stub(verdicts(&[anchor.clone(), clean("display.py")]), false),
        &[],
    );
    assert_eq!(nonterminal["coverage"]["delivery.py"], "unsettled");
    assert_eq!(nonterminal["findings"][0]["commit"], head);
    let positive = repo.review(
        2,
        &repo.stub(verdicts(&[anchor, finding("display.py", "a4")]), true),
        &[],
    );
    assert_eq!(positive["status"], "findings");
    assert_eq!(positive["comparison"]["head"], head);
    assert_eq!(positive["findings"][0]["line"], 2);
    assert_eq!(positive["findings"][0]["excerpt"], "    return 'live'");
    assert!(positive["findings"][0]["claimed_line"].is_null());
    assert_eq!(positive["findings"][0]["id"], missing["findings"][0]["id"]);
    assert_eq!(positive["findings"][1]["commit"], base);
    let saved = repo.cli_stdout(
        0,
        &["findings", "--run", missing["run_id"].as_str().unwrap()],
    );
    let saved = String::from_utf8(saved).unwrap();
    assert!(saved.contains(&format!("Head: {head}\n")), "{saved}");
    assert!(saved.contains("\"display.py\": unsettled"), "{saved}");
    assert!(
        saved.contains("\"delivery.py\": settled_with_findings"),
        "{saved}"
    );
    assert!(saved.contains("Missing verdict:"), "{saved}");
    assert!(
        saved.contains(missing["findings"][0]["id"].as_str().unwrap()),
        "{saved}"
    );

    let saved_json = repo.cli(
        0,
        &[
            "findings",
            "--run",
            missing["run_id"].as_str().unwrap(),
            "--format",
            "json",
        ],
    );
    assert_eq!(saved_json["status"], "incomplete");
    assert_eq!(saved_json["coverage"], missing["coverage"]);
    assert_eq!(saved_json["reasons"], missing["reasons"]);
    assert_eq!(saved_json["findings"], missing["findings"]);

    let id = positive["findings"][0]["id"].as_str().unwrap();
    let by_id = repo.cli(
        0,
        &[
            "findings",
            id,
            "--run",
            positive["run_id"].as_str().unwrap(),
            "--format",
            "json",
        ],
    );
    assert_eq!(by_id["findings"][0]["id"], id);
    let sarif = repo.cli(0, &["findings", "--format", "sarif"]);
    assert_eq!(
        sarif["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["region"]["startLine"],
        2
    );
    assert!(sarif["runs"][0]["results"][1]["locations"].is_null());
    let rules = repo.cli(0, &["rules", "explain", "delivery.py", "--format", "json"]);
    assert_eq!(rules["run_id"], positive["run_id"]);
    assert_eq!(rules["trusted_base"], base);
}

#[test]
fn checks_require_opt_in_and_each_reads_the_pinned_snapshot() {
    let repo = Repo::new();
    repo.write(".revkit/config.toml", "version=1\n[checks]\na='grep -qx pinned file.txt && echo mutated > file.txt'\nb='grep -qx pinned file.txt'\nc='exit 7'\n");
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "pinned\n");
    repo.write(".revkit/config.toml", "[checks]\nlater='exit 123'\n");
    repo.checkpoint("change");
    repo.write("file.txt", "dirty\n");
    let stub = repo.stub(
        verdicts(&[clean("file.txt"), clean(".revkit/config.toml")]),
        true,
    );
    let skipped = repo.review(5, &stub, &[]);
    assert_eq!(skipped["checks"][0]["status"], "not_authorized");
    let checked = repo.review(5, &stub, &["--run-checks"]);
    let checks = checked["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 3);
    assert_eq!(checks[0]["status"], "passed");
    assert_eq!(checks[1]["status"], "passed");
    assert_eq!(checks[2]["status"], "failed");
    assert_eq!(checks[2]["exit_code"], 7);
    assert_eq!(
        fs::read_to_string(repo.root().join("file.txt")).unwrap(),
        "dirty\n"
    );
}

#[test]
fn reviewer_reports_http_status_without_disclosing_error_text() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let error = json!({"type":"message_end","message":{
        "role":"assistant","stopReason":"error","content":[],
        "errorStatus":429,"errorMessage":"private upstream details",
        "model":"configured-but-not-observed","provider":"configured",
        "usage":{"input":0,"output":0,"totalTokens":0}
    }});
    let completion = json!({"type":"message_end","message":{
        "role":"assistant","stopReason":"stop",
        "content":[{"type":"text","text":verdicts(&[clean("file.txt")]).to_string()}]
    }});
    let terminal = json!({"type":"agent_end","isTerminal":true});
    let stub = repo.runner(
        "rate-limited-reviewer",
        &format!("cat <<'EVENTS'\n{error}\n{terminal}\nEVENTS\nexit 1"),
    );
    let report = repo.review(3, &stub, &[]);
    assert_eq!(report["status"], "incomplete");
    assert_eq!(report["coverage"]["file.txt"], "unsettled");
    assert_eq!(
        report["reasons"],
        json!([
            "OMP reported an upstream error (HTTP 429).",
            "No final reviewer verdict"
        ])
    );
    assert!(!report.to_string().contains("private upstream details"));
    assert!(report["model"].is_null() && report["provider"].is_null());
    assert!(report["usage"].is_null());

    let stub = repo.runner(
        "recovered-reviewer",
        &format!("cat <<'EVENTS'\n{error}\n{completion}\n{terminal}\nEVENTS"),
    );
    let report = repo.review(0, &stub, &[]);
    assert_eq!(report["status"], "clean");
    assert_eq!(report["coverage"]["file.txt"], "settled_no_findings");
    assert_eq!(report["reasons"], json!([]));
}

#[test]
fn reviewer_early_exit_offers_troubleshooting_without_disclosing_stderr() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let session = json!({"type":"session"});
    let hint = "OMP exited before returning a reviewer verdict. Check sign-in and access to the selected model in OMP using the same profile, then retry.";
    let completion = json!({"type":"message_end","message":{
        "role":"assistant","stopReason":"stop",
        "content":[{"type":"text","text":verdicts(&[clean("file.txt")]).to_string()}]
    }});
    let terminal = json!({"type":"agent_end","isTerminal":true});
    for (events, stderr, reason) in [
        (
            session.to_string(),
            "No API key found: private detail",
            hint,
        ),
        (session.to_string(), "private unrelated failure", hint),
        (String::new(), "private diagnostic without stdout", hint),
        (
            format!("{completion}\n{terminal}"),
            "private diagnostic after a verdict",
            "OMP exited unsuccessfully.",
        ),
        (
            format!("{session}\nmalformed"),
            "private diagnostic after invalid output",
            "OMP exited unsuccessfully.",
        ),
    ] {
        let runner = repo.runner(
            "startup-reviewer",
            &format!("cat <<'EVENTS'\n{events}\nEVENTS\nprintf '%s\\n' '{stderr}' >&2\nexit 1"),
        );
        let report = repo.review(3, &runner, &[]);
        assert_eq!(report["status"], "incomplete");
        assert_eq!(report["coverage"]["file.txt"], "unsettled");
        assert_eq!(report["reasons"][0], reason);
        assert!(!report.to_string().contains("private"));
        assert!(!report.to_string().contains("No API key found"));
    }
}

fn assert_descendant_stopped(pid_file: &Path) {
    use std::time::{Duration, Instant};

    let pid = fs::read_to_string(pid_file).unwrap();
    let pid: libc::pid_t = pid.trim().parse().unwrap();
    assert!(pid > 1);
    let start = Instant::now();
    loop {
        let output = isolated_command("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let state = std::str::from_utf8(&output.stdout).unwrap().trim();
        // A reparented, killed zombie may not yet have been reaped by init.
        if state.starts_with('Z') || (state.is_empty() && output.status.code() == Some(1)) {
            break;
        }
        assert!(output.status.success(), "{output:?}");
        if start.elapsed() > Duration::from_secs(2) {
            panic!("reviewer descendant still running after timeout: {pid} ({state})");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn timeout_remains_incomplete_with_a_descendant_holding_output_open() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let pid_file = repo.root().join(".git/descendant");
    let stub = repo.runner(
        "timed-reviewer",
        &format!("sleep 10 &\necho $! > {}\nwait", shell_quote(&pid_file)),
    );
    let start = std::time::Instant::now();
    let report = repo.review(3, &stub, &["--timeout-seconds", "1"]);
    assert!(start.elapsed() < std::time::Duration::from_secs(15));
    assert_descendant_stopped(&pid_file);
    assert_eq!(report["status"], "incomplete");
    assert!(
        report["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason.as_str().unwrap().contains("timeout"))
    );
}

#[test]
fn reviewer_receives_only_assigned_blobs_and_allowed_context() {
    let repo = Repo::new();
    repo.write("settings", "allowed context\n");
    repo.write(".env", "synthetic rename canary\n");
    repo.write("target.txt", "old\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::remove_file(repo.root().join("settings")).unwrap();
    repo.write("settings/.env", "synthetic descendant canary\n");
    fs::rename(repo.root().join(".env"), repo.root().join("example.txt")).unwrap();
    repo.write("target.txt", "changed\n");
    repo.checkpoint("head");
    let body = verdicts(&[clean("target.txt")]);
    let wire = json!({
        "type":"message_end","message":{"role":"assistant","stopReason":"stop",
        "content":[{"type":"text","text":body.to_string()}]}
    });
    let runner = repo.runner("scope-reviewer", &format!(r#"
prompt=$(cat)
case "$prompt" in *'synthetic rename canary'*|*'synthetic descendant canary'*|*'example.txt'*|*'settings/.env'*) exit 71;; esac
case "$prompt" in *'allowed context'*'changed'*) :;; *) exit 72;; esac
cat <<'EVENTS'
{wire}
{{"type":"agent_end","isTerminal":true}}
EVENTS
"#));
    let report = repo.review(0, &runner, &[]);
    assert_eq!(
        report["coverage"],
        json!({"target.txt":"settled_no_findings"})
    );
    assert!(
        report["exclusions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["change"] == "renamed"
                && file["path"].is_null()
                && file["scope"]["reason"] == "secret_path")
    );
}

#[test]
fn operator_interrupt_stops_the_active_reviewer() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let marker = repo.root().join(".git/ready");
    let runner = repo.runner(
        "waiting-reviewer",
        "echo $$ > \"$FIXTURE_MARKER\"\nsleep 30 &\nwait",
    );
    let mut child = isolated_command(env!("CARGO_BIN_EXE_revkit"))
        .current_dir(repo.root())
        .env("HOME", repo.root().join(".git"))
        .env("FIXTURE_MARKER", &marker)
        .args([
            "review",
            "--base",
            "main",
            "--trusted-local",
            "--harness",
            runner.to_str().unwrap(),
            "--format",
            "json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let reviewer_pid = loop {
        if let Ok(text) = fs::read_to_string(&marker)
            && let Ok(pid) = text.trim().parse::<libc::pid_t>()
        {
            break pid;
        }
        if start.elapsed() > Duration::from_secs(5) || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("scripted reviewer did not start");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // Signal only our owned CLI; its supervisor must reap the separate reviewer.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_ne!(unsafe { libc::kill(reviewer_pid, 0) }, 0);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    assert!(diagnostic.contains("No overall review timeout configured."));
    assert!(diagnostic.contains("Starting review unit 1/1"));
    assert!(result["reasons"].as_array().unwrap().iter().any(|reason| {
        reason
            .as_str()
            .is_some_and(|reason| reason.contains("operator interrupt"))
    }));
}

#[test]
fn review_harness_uses_the_same_relative_path_lookup_as_doctor() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    repo.stub(verdicts(&[clean("file.txt")]), true);
    let run = |args: &[&str]| {
        let output = isolated_command(env!("CARGO_BIN_EXE_revkit"))
            .current_dir(repo.root())
            .env("HOME", repo.root().join(".git"))
            .env("PATH", ".git:/usr/bin:/bin")
            .args(args)
            .args([
                "--harness",
                "offline-reviewer",
                "--model",
                "fixture/model",
                "--format",
                "json",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    assert_eq!(run(&["doctor"])["ready"], true);
    assert_eq!(
        run(&["review", "--base", "main", "--trusted-local"])["status"],
        "clean"
    );
}

#[test]
fn rename_preserves_source_and_destination_policy() {
    let repo = Repo::new();
    repo.write(
        ".revkit/config.toml",
        "version=1\n[tiers]\nhigh=['sensitive/**']\nlow=['docs/**']\n[checks]\ninspect='true'\n",
    );
    repo.write(
        ".revkit/rules/source.md",
        "---\nid: source-rule\npaths: ['sensitive/**']\n---\nPreserve the source invariant.\n",
    );
    repo.write(
        ".revkit/rules/dest.md",
        "---\nid: dest-rule\npaths: ['docs/**']\n---\nPreserve the destination invariant.\n",
    );
    repo.write("sensitive/file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::create_dir(repo.root().join("docs")).unwrap();
    fs::rename(
        repo.root().join("sensitive/file.txt"),
        repo.root().join("docs/file.txt"),
    )
    .unwrap();
    repo.checkpoint("rename");
    let plan = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    assert_eq!(plan["tier"], "high");
    assert_eq!(plan["admission"]["status"], "admitted");
    assert_eq!(
        plan["effective_rules"]["docs/file.txt"],
        json!(["dest-rule", "source-rule"])
    );
    let unit = repo.cli(
        0,
        &[
            "unit-plan",
            "--base",
            "main",
            "--path",
            "docs/file.txt",
            "--format",
            "json",
        ],
    );
    assert_eq!(unit["tier"], "high");
    assert_eq!(unit["files"], plan["files"]);
    assert_eq!(unit["effective_rules"], plan["effective_rules"]);
    assert_legacy_binding(&unit, &plan);
    let old_name = repo.cli(
        1,
        &[
            "unit-plan",
            "--base",
            "main",
            "--path",
            "sensitive/file.txt",
            "--format",
            "json",
        ],
    );
    assert_eq!(old_name["kind"], "error");
}

#[test]
fn anchors_resolve_long_lines_and_distinguish_removed_from_context() {
    let repo = Repo::new();
    repo.git(&["config", "diff.suppressBlankEmpty", "true"]);
    repo.write("file.txt", "leading\n\nunchanged\nremoved\ntrailing\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    let long_line = "x".repeat(4_097);
    repo.write(
        "file.txt",
        &format!("leading\n\nunchanged\n{long_line}\ntrailing\n"),
    );
    repo.checkpoint("head");

    let mut combined = finding("file.txt", "a5");
    let entries = combined["findings"].as_array_mut().unwrap();
    entries.push(finding("file.txt", "a4")["findings"][0].clone());
    let report = repo.review(2, &repo.stub(verdicts(&[combined]), true), &[]);
    assert_eq!(report["findings"].as_array().unwrap().len(), 2);
    assert!(
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["excerpt"] == long_line)
    );
    let context = finding("file.txt", "a3");
    let report = repo.review(2, &repo.stub(verdicts(&[context]), true), &[]);
    assert_eq!(report["findings"][0]["side"], "head");
    assert_eq!(report["findings"][0]["line"], 3);
    assert_eq!(report["findings"][0]["excerpt"], "unchanged");
}

#[test]
fn annotated_anchors_are_deterministic_and_bound_to_visible_pinned_lines() {
    let repo = Repo::new();
    repo.write("a-deleted.txt", "deleted context\n");
    repo.write("b.txt", "repeat\r\nold\r\nrepeat\r\nend");
    repo.write(
        "d-old.txt",
        &format!(
            "{}\n",
            (1..=24)
                .map(|n| format!("stable line {n}"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    );
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::remove_file(repo.root().join("a-deleted.txt")).unwrap();
    repo.write("b.txt", "repeat\r\nnew\r\nrepeat\r\nend!");
    repo.write("c.txt", "a1 + literal source\n");
    repo.git(&["mv", "d-old.txt", "d-new.txt"]);
    let renamed = fs::read_to_string(repo.root().join("d-new.txt")).unwrap();
    repo.write(
        "d-new.txt",
        &renamed
            .replace("stable line 2\n", "changed first\n")
            .replace("stable line 23\n", "changed last\n"),
    );
    let head = repo.checkpoint("head");
    let capture = repo.root().join(".git/captured-prompt");
    repo.stub(
        verdicts(&[clean("b.txt"), clean("c.txt"), clean("d-new.txt")]),
        true,
    );
    let runner = repo.runner(
        "capture-reviewer",
        "dir=$(dirname -- \"$0\")\ncat > \"$dir/captured-prompt\"\nexec \"$dir/offline-reviewer\" \"$@\" < \"$dir/captured-prompt\"",
    );
    repo.review(0, &runner, &[]);
    let first = fs::read_to_string(&capture).unwrap();
    repo.git(&["config", "diff.interHunkContext", "100"]);
    repo.review(0, &runner, &[]);
    repo.git(&["config", "--unset", "diff.interHunkContext"]);
    assert_eq!(first, fs::read_to_string(&capture).unwrap());
    let projection: Value = serde_json::from_str(first.lines().last().unwrap()).unwrap();
    let patches = projection["patches"].as_array().unwrap();
    let patch = |path: &str| {
        patches.iter().find(|row| row["path"] == path).unwrap()["patch"]
            .as_str()
            .unwrap()
    };
    assert!(!patch("a-deleted.txt").contains("a1 "));
    let b = patch("b.txt");
    assert!(b.contains("a1  repeat\r\n"));
    assert!(b.contains("a2 -old\r\n"));
    assert!(b.contains("a3 +new\r\n"));
    assert!(b.contains("a4  repeat\r\n"));
    assert!(b.contains("a5 -end\n\\ No newline at end of file\n"));
    assert!(b.contains("a6 +end!\n\\ No newline at end of file\n"));
    assert!(patch("c.txt").contains("a7 +a1 + literal source\n"));
    let anchor = |path: &str, source: &str| {
        patch(path)
            .lines()
            .find_map(|row| {
                let (id, text) = row.split_once(' ')?;
                (id.starts_with('a') && text == source).then_some(id)
            })
            .unwrap()
    };
    let mut b_findings = finding("b.txt", "a1");
    b_findings["findings"]
        .as_array_mut()
        .unwrap()
        .extend(["a4", "a5", "a6"].map(|id| finding("b.txt", id)["findings"][0].clone()));
    let mut d_findings = finding("d-new.txt", anchor("d-new.txt", "-stable line 23"));
    d_findings["findings"]
        .as_array_mut()
        .unwrap()
        .push(finding("d-new.txt", anchor("d-new.txt", "+changed last"))["findings"][0].clone());
    let report = repo.review(
        2,
        &repo.stub(
            verdicts(&[b_findings, finding("c.txt", "a7"), d_findings]),
            true,
        ),
        &[],
    );
    let rows = report["findings"].as_array().unwrap();
    assert_eq!(rows.len(), 7);
    for (path, side, commit, line, excerpt) in [
        ("b.txt", "head", &head, 1, "repeat"),
        ("b.txt", "head", &head, 3, "repeat"),
        ("b.txt", "base", &base, 4, "end"),
        ("b.txt", "head", &head, 4, "end!"),
        ("c.txt", "head", &head, 1, "a1 + literal source"),
        ("d-old.txt", "base", &base, 23, "stable line 23"),
        ("d-new.txt", "head", &head, 23, "changed last"),
    ] {
        assert!(
            rows.iter().any(|row| {
                row["path"] == path
                    && row["side"] == side
                    && row["commit"] == commit.as_str()
                    && row["line"] == line
                    && row["excerpt"] == excerpt
            }),
            "{path}:{line} {side}: {rows:?}"
        );
    }
}

#[test]
fn admission_counts_anchor_prefixes_in_prompt_budget() {
    let repo = Repo::new();
    repo.write("base.txt", "base\n");
    repo.write(".revkit/config.toml", "[limits]\nmax_prompt_bytes=49152\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("large.txt", &format!("{}\n", "x".repeat(31)).repeat(1300));
    repo.checkpoint("head");
    let plan = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    assert_eq!(plan["admission"]["status"], "over_limit");
    assert_eq!(
        plan["admission"]["reasons"],
        json!(["prompt_byte_limit", "single_path_limit"])
    );
    assert_eq!(plan["capacity"]["units"], json!([]));
    assert_eq!(
        plan["capacity"]["unassigned_selected_paths"],
        json!(["large.txt"])
    );
    let readiness = &plan["review_readiness"];
    assert_eq!(readiness["model_admitted_paths"], 0);
    assert_eq!(readiness["selected_not_admitted"], 1);
    assert!(
        readiness["recovery"][0]
            .as_str()
            .unwrap()
            .contains("request-byte budget")
    );
    let text = String::from_utf8(repo.cli_stdout(0, &["plan", "--base", "main"])).unwrap();
    assert!(text.contains("0 of 1 selected paths admitted; 1 not admitted"));
    assert!(text.contains("single over-limit commit"));
    let harness = repo.runner("must-not-run", "exit 99");
    let report = repo.review(3, &harness, &[]);
    assert_eq!(report["coverage"]["large.txt"], "unsettled");
    assert_eq!(
        report["reasons"],
        json!(["prompt_byte_limit", "single_path_limit"])
    );
    assert_eq!(report["unit_runs"], json!([]));
}

#[test]
fn trusted_limits_and_generated_artifacts_apply_to_review_and_units() {
    let repo = Repo::new();
    repo.write("removed.txt", "deleted context\n");
    let original_base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::remove_file(repo.root().join("removed.txt")).unwrap();
    repo.write(
        "src/render.py",
        &"ordinary renderer description line\n".repeat(1800),
    );
    repo.write("docs/roadmap.html", &"GENERATED OUTPUT\n".repeat(14_000));
    repo.write("docs/inspect.html", "<p>Inspect this output</p>\n");
    for i in 0..26 {
        repo.write(&format!("src/part{i:02}.txt"), "another input\n");
    }
    // Candidate changes cannot decide which inputs will be reviewed or set their budget.
    repo.write(
        ".revkit/config.toml",
        "[scope]\ngenerated=['src/render.py']\n[limits]\nmax_files=1\n",
    );
    let head = repo.checkpoint("change");
    let default = repo.cli(0, &["plan", "--base", &original_base, "--format", "json"]);
    assert_eq!(default["admission"]["status"], "over_limit");
    assert!(
        default["admission"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("file_limit"))
    );
    assert!(
        default["admission"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("single_path_limit"))
    );
    assert_eq!(default["admission"]["max_files"], 25);
    assert_eq!(default["admission"]["max_changed_lines"], 3500);
    assert_eq!(default["admission"]["max_prompt_bytes"], 163840);
    assert_eq!(
        default["capacity"]["unassigned_selected_paths"],
        json!(["docs/roadmap.html"])
    );
    assert!(
        default["capacity"]["units"]
            .as_array()
            .unwrap()
            .iter()
            .any(|unit| {
                unit["paths"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("src/render.py"))
            })
    );
    assert_eq!(
        default["review_readiness"]["generated_excluded_paths"],
        json!([])
    );
    let default_unit = repo.cli(
        0,
        &[
            "unit-plan",
            "--base",
            &original_base,
            "--path",
            "src/render.py",
            "--format",
            "json",
        ],
    );
    assert_eq!(
        default_unit["admission"]["reasons"],
        json!(["changed_line_limit", "prompt_byte_limit"])
    );

    repo.git(&["checkout", "-q", "main"]);
    repo.write(
        ".revkit/config.toml",
        "[scope]\ngenerated=['docs/*.html']\ninclude=['docs/inspect.html']\n[limits]\nmax_files=50\nmax_changed_lines=5000\nmax_prompt_bytes=122880\n",
    );
    let trusted = repo.checkpoint("trusted review policy");
    repo.git(&["checkout", "-q", "change"]);
    let plan = repo.cli(
        0,
        &[
            "plan",
            "--base",
            &trusted,
            "--head",
            &head,
            "--capacity-units",
            "1",
            "--format",
            "json",
        ],
    );
    let admission = &plan["admission"];
    assert_eq!(admission["status"], "admitted");
    assert_eq!(admission["max_files"], 50);
    assert_eq!(admission["max_changed_lines"], 5000);
    assert_eq!(admission["max_prompt_bytes"], 122880);
    assert!(admission["prompt_bytes"].as_u64().unwrap() > 49152);
    assert!(admission["changed_lines"].as_u64().unwrap() > 1500);
    assert_eq!(plan["comparison"]["base"], original_base);
    assert_eq!(plan["trusted_base"], trusted);
    assert_eq!(plan["review_capacity"]["status"], "not_ruled_out");
    let paths = plan["unit"].as_array().unwrap();
    assert_eq!(paths.len(), 29);
    assert!(paths.contains(&json!("src/render.py")));
    assert!(paths.contains(&json!("docs/inspect.html")));
    assert!(!paths.contains(&json!("docs/roadmap.html")));
    assert_eq!(
        plan["review_readiness"]["generated_excluded_paths"],
        json!(["docs/roadmap.html"])
    );
    assert_eq!(plan["review_readiness"]["context_only_paths"], 1);
    let text = String::from_utf8(repo.cli_stdout(0, &["plan", "--base", "main"])).unwrap();
    assert!(text.contains(
        "Generated artifacts: 1 excluded from model review; verify their output separately"
    ));

    let unit = repo.cli(
        0,
        &[
            "unit-plan",
            "--base",
            "main",
            "--path",
            "src/render.py",
            "--format",
            "json",
        ],
    );
    assert_eq!(unit["admission"]["status"], "admitted");
    assert_eq!(unit["admission"]["max_files"], admission["max_files"]);
    assert_eq!(
        unit["admission"]["max_changed_lines"],
        admission["max_changed_lines"]
    );
    assert_eq!(
        unit["admission"]["max_prompt_bytes"],
        admission["max_prompt_bytes"]
    );
    assert_legacy_binding(&unit, &plan);
    assert_eq!(
        unit["review_readiness"]["generated_excluded_paths"],
        json!(["docs/roadmap.html"])
    );

    let body = verdicts(
        &paths
            .iter()
            .map(|p| clean(p.as_str().unwrap()))
            .collect::<Vec<_>>(),
    );
    let message = json!({"type":"message_end","message":{
        "role":"assistant","stopReason":"stop","content":[{"type":"text","text":body.to_string()}]}});
    let runner = repo.runner(
        "capacity-reviewer",
        &format!(
            r#"
prompt=$(cat)
case "$prompt" in *'GENERATED OUTPUT'*|*'docs/roadmap.html'*) exit 71;; esac
case "$prompt" in *'ordinary renderer description line'*) :;; *) exit 72;; esac
case "$prompt" in *'Inspect this output'*) :;; *) exit 73;; esac
case "$prompt" in *'deleted context'*) :;; *) exit 74;; esac
cat <<'EVENTS'
{message}
{{"type":"agent_end","isTerminal":true}}
EVENTS
"#
        ),
    );
    let report = repo.review(0, &runner, &[]);
    assert_eq!(report["input_binding"], plan["input_binding"]);
    assert_eq!(report["coverage"].as_object().unwrap().len(), paths.len());
    assert!(report["coverage"].get("docs/roadmap.html").is_none());
    assert!(
        report["exclusions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["path"] == "docs/roadmap.html" && entry["scope"]["reason"] == "generated"
            })
    );
    fs::write(
        repo.root().join(".git/receipt.json"),
        repo.cli_stdout(0, &["receipt", "export"]),
    )
    .unwrap();
    let verified = repo.cli(
        0,
        &[
            "verify",
            "--base",
            "main",
            "--receipt",
            ".git/receipt.json",
            "--format",
            "json",
        ],
    );
    assert_eq!(verified["status"], "current");
}

#[test]
fn configured_lower_limits_apply_to_each_request_without_narrowing_scope() {
    let repo = Repo::new();
    repo.write("base.txt", "base\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("a.txt", "first\nsecond\n");
    repo.write("b.txt", "third\n");
    let head = repo.checkpoint("head");
    repo.git(&["checkout", "-q", "main"]);
    for (key, value, reason) in [
        ("max_files", 1, "file_limit"),
        ("max_changed_lines", 2, "changed_line_limit"),
        ("max_prompt_bytes", 1000, "prompt_byte_limit"),
    ] {
        repo.write(".revkit/config.toml", &format!("[limits]\n{key}={value}\n"));
        let trusted = repo.checkpoint(key);
        let plan = repo.cli(
            0,
            &[
                "plan", "--base", &trusted, "--head", &head, "--format", "json",
            ],
        );
        assert_eq!(plan["comparison"]["base"], base);
        assert_eq!(plan["input_binding"]["capacity_version"], 1);
        assert_eq!(plan["unit"], json!(["a.txt", "b.txt"]));
        assert_eq!(plan["admission"][key], value);
        if key == "max_prompt_bytes" {
            assert_eq!(
                plan["admission"]["reasons"],
                json!([reason, "single_path_limit"])
            );
            assert_eq!(plan["capacity"]["units"], json!([]));
            assert_eq!(
                plan["capacity"]["unassigned_selected_paths"],
                json!(["a.txt", "b.txt"])
            );
            assert_eq!(plan["review_readiness"]["model_admitted_paths"], 0);
            assert!(
                plan["review_readiness"]["recovery"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|step| { step.as_str().unwrap().contains("[limits]") })
            );
        } else {
            assert_eq!(plan["admission"]["status"], "admitted");
            assert_eq!(plan["admission"]["reasons"], json!([]));
            let units = plan["capacity"]["units"].as_array().unwrap();
            assert_eq!(units.len(), 2);
            assert_eq!(units[0]["paths"], json!(["a.txt"]));
            assert_eq!(units[1]["paths"], json!(["b.txt"]));
            assert!(units.iter().all(|unit| unit["admission"][key] == value));
            assert_eq!(plan["review_readiness"]["model_admitted_paths"], 2);
            assert_eq!(plan["capacity"]["unassigned_selected_paths"], json!([]));
        }
    }
}

#[test]
fn duplicate_findings_keep_the_strongest_severity() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");

    let mut advisory = finding("file.txt", "a2");
    advisory["findings"][0]["severity"] = json!("P3");
    let report = repo.review(0, &repo.stub(verdicts(&[advisory.clone()]), true), &[]);
    let id = &report["findings"][0]["id"];
    let mut blocking = advisory["findings"][0].clone();
    blocking["severity"] = json!("P1");
    advisory["findings"].as_array_mut().unwrap().push(blocking);
    for _ in 0..2 {
        let report = repo.review(2, &repo.stub(verdicts(&[advisory.clone()]), true), &[]);
        assert_eq!(report["findings"].as_array().unwrap().len(), 1);
        assert_eq!(&report["findings"][0]["id"], id);
        assert_eq!(report["findings"][0]["severity"], "P1");
        advisory["findings"].as_array_mut().unwrap().reverse();
    }
}

#[test]
fn saved_review_can_be_recovered_when_latest_cannot_be_replaced() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    fs::create_dir_all(repo.root().join(".git/revkit/latest")).unwrap();
    let report = repo.review(
        1,
        &repo.stub(verdicts(&[finding("file.txt", "a2")]), true),
        &[],
    );
    let message = report["error"]["message"].as_str().unwrap();
    let id = message
        .split_whitespace()
        .nth(2)
        .unwrap()
        .trim_end_matches(';');
    assert!(message.contains(&format!("revkit findings --run {id}")));
    let saved = repo.cli(0, &["findings", "--run", id, "--format", "json"]);
    assert_eq!(saved["findings"][0]["excerpt"], "after");
}

#[test]
fn ambiguous_protected_moves_are_withheld_from_review_and_checks() {
    let repo = Repo::new();
    repo.write(
        ".revkit/config.toml",
        "version=1\n[checks]\ninspect='exit 99'\n",
    );
    repo.write(".env", "synthetic original line\n");
    repo.write("known.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::remove_file(repo.root().join(".env")).unwrap();
    repo.write("new.txt", "substantially rewritten synthetic content\n");
    repo.write("known.txt", "after\n");
    repo.checkpoint("head");
    let plan = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    assert_eq!(plan["unit"], json!(["known.txt"]));
    assert!(plan["files"].as_array().unwrap().iter().any(|file| {
        file["scope"]["reason"] == "ambiguous_protected_rename" && file["new_blob"].is_null()
    }));
    let stub = repo.stub(verdicts(&[clean("known.txt")]), true);
    let sarif = repo.cli(
        5,
        &[
            "review",
            "--base",
            "main",
            "--trusted-local",
            "--run-checks",
            "--harness",
            stub.to_str().unwrap(),
            "--model",
            "fixture/model",
            "--format",
            "sarif",
        ],
    );
    assert!(
        sarif["runs"][0]["properties"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| {
                item.as_str().is_some_and(|reason| {
                    reason.contains("Check inspect: unavailable") && reason.contains("ambiguous")
                })
            })
    );
}

#[test]
fn inherited_git_location_and_diff_options_cannot_override_a_plan() {
    let other = Repo::new();
    other.write("wrong.txt", "other checkout\n");
    other.checkpoint("other");
    let repo = Repo::new();
    let context = format!(
        "{}\n",
        "unchanged context line with over forty bytes\n".repeat(1_400)
    );
    repo.write("right.txt", &format!("{context}before\n"));
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("right.txt", &format!("{context}after\n"));
    let head = repo.checkpoint("head");
    let output = isolated_command(env!("CARGO_BIN_EXE_revkit"))
        .current_dir(repo.root())
        .env("GIT_DIR", other.root().join(".git"))
        .env("GIT_WORK_TREE", other.root())
        .env("GIT_DIFF_OPTS", "--unified=1500")
        .args(["plan", "--base", "main", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plan["comparison"]["head"], head);
    assert_eq!(plan["unit"], json!(["right.txt"]));
    assert_eq!(plan["admission"]["status"], "admitted");
}

#[test]
fn metrics_count_attempts_and_deduplicate_only_explicit_prs() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let stub = repo.stub(verdicts(&[clean("file.txt")]), true);
    let unavailable = repo.root().join(".git/unavailable");
    let identity = "forge.invalid/private/example#42";
    let args = ["--pr-id", identity, "--harness-version", "fixture-v1"];
    repo.review(0, &stub, &args);
    repo.review(0, &stub, &args);
    repo.review(6, &unavailable, &[]);
    let summary = repo.cli(0, &["metrics", "show", "--format", "json"]);
    assert_eq!(summary["attempts"], 3);
    assert_eq!(summary["distinct_attributed_prs"], 1);
    assert_eq!(summary["unattributed_attempts"], 1);
    assert_eq!(summary["outcomes"]["unavailable"], 1);
    assert_eq!(summary["coverage"]["settled_paths"], 2);
    assert_eq!(summary["usage"]["input"]["reported_sum"], 840);
    assert_eq!(summary["usage"]["input"]["unknown_attempts"], 1);
    assert!(summary["reported_cost"].is_null());
    let dir = repo.root().join(".git/.revkit/metrics");
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let mut pr_digests = Vec::new();
    for entry in fs::read_dir(&dir).unwrap() {
        let file = entry.unwrap().path();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        if file.extension().is_some_and(|ext| ext == "json") {
            let text = fs::read_to_string(file).unwrap();
            assert!(!text.contains(identity));
            assert!(!text.contains("file.txt"));
            let row: Value = serde_json::from_str(&text).unwrap();
            if let Some(digest) = row["pr_digest"].as_str() {
                pr_digests.push(digest.to_owned());
                assert_eq!(row["observed_provider"], "fixture-observed");
                assert_eq!(row["harness_version"], "fixture-v1");
                assert_eq!(row["selected_model"], "fixture/model");
            }
        }
    }
    assert_eq!(pr_digests.len(), 2);
    assert_eq!(pr_digests[0], pr_digests[1]);
    fs::write(dir.join("unrelated"), "keep").unwrap();
    for name in ["attempt-0123456789abcdef", "key-stage-0123456789abcdef"] {
        let path = dir.join(name);
        fs::write(&path, "abandoned").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let cleared = repo.cli(0, &["metrics", "clear", "--format", "json"]);
    assert_eq!(cleared["removed_attempts"], 3);
    assert_eq!(
        repo.cli(0, &["metrics", "show", "--format", "json"])["attempts"],
        0
    );
    assert!(!dir.join("pr-key").exists());
    assert!(dir.join("unrelated").exists());
    assert!(!dir.join("attempt-0123456789abcdef").exists());
    assert!(!dir.join("key-stage-0123456789abcdef").exists());
}

#[test]
fn omp_prices_each_assistant_request_once_and_leaves_unpriced_runs_unknown() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let message = |cost: Value| {
        json!({
            "role":"assistant", "model":"priced-model", "provider":"fixture",
            "stopReason":"stop", "usage":{"output":25,"cost":{"total":cost}},
            "content":[{"type":"text","text":verdicts(&[clean("file.txt")]).to_string()}]
        })
    };
    let run = |second| {
        let first = message(json!(0.125));
        let second = message(second);
        repo.runner(
            "priced-omp",
            &format!(
                "cat <<'EVENTS'\n{}\n{}\n{}\n{}\n{{\"type\":\"agent_end\"}}\nEVENTS",
                json!({"type":"message_end","message":first}),
                json!({"type":"turn_end","message":first}),
                json!({"type":"message_end","message":second}),
                json!({"type":"turn_end","message":second}),
            ),
        )
    };
    let args = ["--context", "repository"];
    let priced = repo.review(0, &run(json!(0.25)), &args);
    assert_eq!(priced["model"], "priced-model");
    assert_eq!(priced["usage"], json!({"output":50}));
    assert_eq!(priced["estimated_cost_usd"], 0.375);
    assert_eq!(priced["unit_runs"][0]["estimated_cost_usd"], 0.375);

    let saved = repo.cli(
        0,
        &[
            "findings",
            "--run",
            priced["run_id"].as_str().unwrap(),
            "--format",
            "json",
        ],
    );
    assert_eq!(saved["estimated_cost_usd"], 0.375);
    assert_eq!(saved["usage"], priced["usage"]);
    for unpriced in [Value::Null, json!(0), json!(-0.25), json!("0.25")] {
        let report = repo.review(0, &run(unpriced), &args);
        assert!(report["estimated_cost_usd"].is_null());
    }

    let summary = repo.cli(0, &["metrics", "show", "--format", "json"]);
    assert!(summary["reported_cost"].is_null());
    assert_eq!(
        summary["estimated_cost"],
        json!({"usd":0.375,"estimated_attempts":1,"unknown_attempts":4})
    );
}

#[test]
fn metrics_opt_out_and_repository_store_are_isolated() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.write(".gitignore", "/.revkit/metrics/\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let stub = repo.stub(verdicts(&[clean("file.txt")]), true);
    let global = repo.root().join(".git/.revkit/metrics");
    let local = repo.root().join(".revkit/metrics");
    repo.review(0, &stub, &["--no-metrics"]);
    assert!(!global.exists());
    repo.cli_stdout(
        1,
        &[
            "review",
            "--base",
            "main",
            "--trusted-local",
            "--pr-id",
            "",
            "--harness",
            stub.to_str().unwrap(),
            "--model",
            "fixture/model",
            "--format",
            "json",
        ],
    );
    assert!(!global.exists());
    repo.write(".git/.revkit/settings.toml", "[metrics]\nenabled = false\n");
    repo.write(".revkit/settings.toml", "[metrics]\nenabled = true\n");
    repo.review(0, &stub, &["--metrics-store", "repository"]);
    assert!(!local.exists());
    repo.write(".git/.revkit/settings.toml", "[metrics]\nenabled = true\n");
    repo.write(".revkit/settings.toml", "[metrics]\nenabled = false\n");
    repo.review(0, &stub, &[]);
    assert!(!global.exists());
    repo.write(".revkit/settings.toml", "[metrics]\nenabled = true\n");
    let settings_dir = repo.root().join(".revkit");
    fs::set_permissions(&settings_dir, fs::Permissions::from_mode(0o775)).unwrap();
    repo.review(0, &stub, &[]);
    assert_eq!(
        repo.cli(0, &["metrics", "show", "--format", "json"])["attempts"],
        1
    );
    repo.cli(0, &["metrics", "clear", "--format", "json"]);
    fs::remove_dir_all(&global).unwrap();
    fs::set_permissions(&settings_dir, fs::Permissions::from_mode(0o755)).unwrap();
    repo.review(0, &stub, &["--metrics-store", "repository"]);
    assert_eq!(
        repo.cli(
            0,
            &[
                "metrics",
                "show",
                "--store",
                "repository",
                "--format",
                "json"
            ]
        )["attempts"],
        1
    );
    assert!(!global.exists());
    repo.git(&["add", "-f", ".revkit/metrics/lock"]);
    repo.review(0, &stub, &["--metrics-store", "repository"]);
    repo.cli(
        1,
        &[
            "metrics",
            "show",
            "--store",
            "repository",
            "--format",
            "json",
        ],
    );
    assert!(!global.exists());
}

#[test]
fn metrics_refuse_symlink_and_do_not_change_verdict() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let stub = repo.stub(verdicts(&[clean("file.txt")]), true);
    let outside = tempfile::tempdir().unwrap();
    let parent = repo.root().join(".git/.revkit");
    fs::create_dir(&parent).unwrap();
    symlink(outside.path(), parent.join("metrics")).unwrap();
    let output = isolated_command(env!("CARGO_BIN_EXE_revkit"))
        .current_dir(repo.root())
        .env("HOME", repo.root().join(".git"))
        .args([
            "review",
            "--base",
            "main",
            "--trusted-local",
            "--harness",
            stub.to_str().unwrap(),
            "--model",
            "fixture/model",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("local metrics not recorded"));
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    repo.cli(1, &["metrics", "clear", "--format", "json"]);
    assert!(parent.join("metrics").is_symlink());
}

#[test]
fn metrics_retention_excludes_expired_and_bounds_new_attempts() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let stub = repo.stub(verdicts(&[clean("file.txt")]), true);
    repo.review(0, &stub, &[]);
    let dir = repo.root().join(".git/.revkit/metrics");
    let original = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    let mut old: Value = serde_json::from_slice(&fs::read(&original).unwrap()).unwrap();
    let today = old["utc_day"].as_u64().unwrap();
    old["utc_day"] = json!(today - 90);
    fs::write(&original, serde_json::to_vec(&old).unwrap()).unwrap();
    assert_eq!(
        repo.cli(0, &["metrics", "show", "--format", "json"])["attempts"],
        0
    );
    repo.review(0, &stub, &[]);
    assert!(!original.exists());
    let fresh = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    for index in 0..999 {
        fs::copy(&fresh, dir.join(format!("attempt-{index:016}.json"))).unwrap();
    }
    repo.review(0, &stub, &[]);
    assert_eq!(
        repo.cli(0, &["metrics", "show", "--format", "json"])["attempts"],
        1000
    );
}

#[test]
fn metrics_preserve_large_reported_sums_without_panicking() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let events = json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop","usage":{"input":u64::MAX},"content":[{"type":"text","text":verdicts(&[clean("file.txt")]).to_string()}]}});
    let stub = repo.runner(
        "huge-usage",
        &format!(
            "cat <<'EVENTS'\n{events}\n{{\"type\":\"agent_end\",\"isTerminal\":true}}\nEVENTS"
        ),
    );
    repo.review(0, &stub, &[]);
    repo.review(0, &stub, &[]);
    let summary = repo.cli(0, &["metrics", "show", "--format", "json"]);
    assert_eq!(
        summary["usage"]["input"]["reported_sum"],
        (2 * u128::from(u64::MAX)).to_string()
    );
}

#[test]
fn metadata_only_change_cannot_settle_without_an_anchor() {
    let repo = Repo::new();
    repo.write("file.txt", "unchanged content\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::set_permissions(
        repo.root().join("file.txt"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    repo.checkpoint("executable bit");
    let report = repo.review(3, &repo.stub(verdicts(&[clean("file.txt")]), true), &[]);
    assert_eq!(report["coverage"]["file.txt"], "unsettled");
    assert!(report["reasons"].as_array().unwrap().iter().any(|reason| {
        reason
            .as_str()
            .unwrap()
            .contains("No selectable source anchor")
    }));
}

#[test]
fn empty_file_addition_settles_and_verifies_receipt_in_both_git_object_formats() {
    for object_format in ["sha1", "sha256"] {
        let repo = Repo(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "-b", "main", "--object-format", object_format]);
        repo.write("caller.txt", "before\n");
        let base = repo.checkpoint("base");
        repo.git(&["checkout", "-qb", "change"]);
        repo.write("caller.txt", "after\n");
        repo.write("pkg/__init__.py", "");
        let head = repo.checkpoint("add package marker");

        let report = repo.review(
            0,
            &repo.stub(
                verdicts(&[clean("caller.txt"), clean("pkg/__init__.py")]),
                true,
            ),
            &[],
        );
        assert_eq!(report["status"], "clean");
        assert_eq!(
            report["coverage"],
            json!({"caller.txt":"settled_no_findings","pkg/__init__.py":"settled_no_findings"})
        );
        save_receipt(&repo, &report);
        let verified = verify_automatic_receipt(&repo, 0, &[]);
        assert_eq!(verified["status"], "current");
        assert_eq!(verified["recorded_status"], "clean");

        assert_anchorless_clean_manual_unit(&repo, &base, &head, "pkg/__init__.py");
    }
}

#[test]
fn empty_file_addition_still_requires_a_valid_clean_verdict() {
    let repo = Repo::new();
    repo.write("caller.txt", "before\n");
    repo.write("existing", "");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("caller.txt", "after\n");
    repo.write("pkg/__init__.py", "");
    fs::set_permissions(
        repo.root().join("existing"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    repo.checkpoint("add package marker and change an empty file's mode");

    for verdict in [
        None,
        Some(finding("pkg/__init__.py", "a1")),
        Some(clean("pkg/__init__.py")),
    ] {
        let marker = verdict
            .as_ref()
            .is_some_and(|row| row["verdict"] == "clean");
        let rows: Vec<_> = [clean("caller.txt"), clean("existing")]
            .into_iter()
            .chain(verdict)
            .collect();
        let report = repo.review(3, &repo.stub(verdicts(&rows), true), &[]);
        assert_eq!(report["coverage"]["existing"], "unsettled");
        assert_eq!(
            report["coverage"]["pkg/__init__.py"],
            if marker {
                "settled_no_findings"
            } else {
                "unsettled"
            }
        );
        assert_eq!(report["findings"], json!([]));
    }
}

#[test]
fn unchanged_rename_settles_after_repository_review_and_verifies_receipt() {
    let repo = Repo::new();
    repo.write("old.txt", "shared content\n");
    repo.write("caller.txt", "Use old.txt before the rename.\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::rename(repo.root().join("old.txt"), repo.root().join("new.txt")).unwrap();
    repo.write("caller.txt", "Use new.txt after the rename.\n");
    repo.checkpoint("rename");

    let stub = repository_stub(
        &repo,
        r#"
[ ! -e old.txt ] || exit 70
grep -qx 'shared content' new.txt || exit 71
grep -q 'new.txt' caller.txt || exit 72
prompt=$(cat)
case "$prompt" in *'old.txt'*) ;; *) exit 73 ;; esac
case "$prompt" in *'new.txt'*) ;; *) exit 74 ;; esac
"#,
        &[
            ("read", json!({"path":"new.txt"})),
            ("read", json!({"path":"caller.txt"})),
        ],
        &verdicts(&[clean("caller.txt"), clean("new.txt")]),
    );
    let report = repo.review(0, &stub, &["--context", "repository"]);
    assert_eq!(
        report["coverage"],
        json!({"caller.txt":"settled_no_findings","new.txt":"settled_no_findings"})
    );
    assert_eq!(report["repository_context"]["tool_calls"], 2);
    assert_eq!(report["findings"], json!([]));
    let receipt = repo.cli_stdout(0, &["receipt", "export"]);
    fs::write(repo.root().join(".git/rename-receipt.json"), receipt).unwrap();
    let verified = repo.cli(
        0,
        &[
            "verify",
            "--base",
            "main",
            "--receipt",
            ".git/rename-receipt.json",
            "--format",
            "json",
        ],
    );
    assert_eq!(verified["status"], "current");
    assert_eq!(verified["recorded_status"], "clean");

    let later = repo.review(
        2,
        &repo.stub(
            verdicts(&[finding("caller.txt", "a1"), clean("new.txt")]),
            true,
        ),
        &[],
    );
    let lifecycle = repo.cli(
        0,
        &[
            "lifecycle",
            "--before",
            report["run_id"].as_str().unwrap(),
            "--after",
            later["run_id"].as_str().unwrap(),
            "--format",
            "json",
        ],
    );
    assert_eq!(lifecycle["before"]["status"], "clean");
    assert_eq!(lifecycle["after"]["status"], "findings");
    assert_eq!(lifecycle["entries"][0]["observation"], "new");
}

#[test]
fn unchanged_rename_requires_a_complete_valid_verdict() {
    let repo = Repo::new();
    repo.write("old.txt", "shared content\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::rename(repo.root().join("old.txt"), repo.root().join("new.txt")).unwrap();
    repo.checkpoint("rename");
    for (completion, terminal) in [
        (verdicts(&[]), true),
        (verdicts(&[clean("new.txt"), clean("new.txt")]), true),
        (
            json!({"complete":false,"verdicts":[clean("new.txt")]}),
            true,
        ),
        (verdicts(&[clean("new.txt")]), false),
        (verdicts(&[finding("new.txt", "a1")]), true),
    ] {
        let report = repo.review(3, &repo.stub(completion, terminal), &[]);
        assert_eq!(report["coverage"]["new.txt"], "unsettled");
        assert_eq!(report["findings"], json!([]));
    }
}

#[test]
fn unchanged_rename_manual_unit_can_be_inspected_offline() {
    let repo = Repo::new();
    repo.write("old.txt", "shared content\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::rename(repo.root().join("old.txt"), repo.root().join("new.txt")).unwrap();
    let head = repo.checkpoint("rename");
    assert_anchorless_clean_manual_unit(&repo, &base, &head, "new.txt");
}

fn assert_anchorless_clean_manual_unit(repo: &Repo, base: &str, head: &str, path: &str) {
    let target = ["--base", base, "--head", head, "--path", path];
    let plan = unit_command(repo, 0, "unit-plan", &target, &[]);
    let event = json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop",
        "provider":"fixture","model":"model","content":[{"type":"text","text":verdicts(&[clean(path)]).to_string()}]}});
    let stub = repo.runner(
        "anchorless-unit",
        &format!("cat <<'EVENTS'\n{event}\n{{\"type\":\"agent_end\",\"isTerminal\":true}}\nEVENTS"),
    );
    let run = unit_command(
        repo,
        0,
        "unit-review",
        &target,
        &[
            "--unit-sha256",
            plan["unit_sha256"].as_str().unwrap(),
            "--trusted-local",
            "--harness",
            stub.to_str().unwrap(),
            "--model",
            "fixture/model",
        ],
    );
    assert_eq!(run["status"], "settled_no_findings");
    let inspected = unit_command(
        repo,
        0,
        "unit-result",
        &target,
        &["--run", run["run_id"].as_str().unwrap()],
    );
    assert_eq!(inspected["consistency"], "current");
    assert_eq!(inspected["result"]["status"], "settled_no_findings");
}

#[test]
fn changed_rename_requires_real_finding_anchors() {
    let repo = Repo::new();
    let shared = "A shared prefix line with enough content for rename detection.\n".repeat(10);
    repo.write("old.txt", &format!("{shared}old line\n"));
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::rename(repo.root().join("old.txt"), repo.root().join("new.txt")).unwrap();
    repo.write("new.txt", &format!("{shared}new line\n"));
    repo.checkpoint("changed rename");
    let plan = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    let file = &plan["files"][0];
    assert_eq!(file["change"], "renamed");
    assert_ne!(file["old_blob"], file["new_blob"]);
    let rejected = repo.review(
        3,
        &repo.stub(verdicts(&[finding("new.txt", "a999")]), true),
        &[],
    );
    assert_eq!(rejected["coverage"]["new.txt"], "unsettled");
    let report = repo.review(
        2,
        &repo.stub(verdicts(&[finding("new.txt", "a1")]), true),
        &[],
    );
    assert_eq!(report["coverage"]["new.txt"], "settled_with_findings");
    assert_eq!(report["findings"].as_array().unwrap().len(), 1);
}

#[test]
fn unchanged_rename_with_mode_change_cannot_settle_without_an_anchor() {
    let repo = Repo::new();
    repo.write("old.txt", "shared content\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::rename(repo.root().join("old.txt"), repo.root().join("new.txt")).unwrap();
    fs::set_permissions(
        repo.root().join("new.txt"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    repo.checkpoint("rename and change executable bit");
    let plan = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    let file = &plan["files"][0];
    assert_eq!(file["change"], "renamed");
    assert_eq!(file["old_blob"], file["new_blob"]);
    assert_ne!(file["old_mode"], file["new_mode"]);
    let report = repo.review(3, &repo.stub(verdicts(&[clean("new.txt")]), true), &[]);
    assert_eq!(report["coverage"]["new.txt"], "unsettled");
}

#[test]
fn admission_reports_both_limits_when_one_patch_exceeds_both() {
    let repo = Repo::new();
    repo.write("base.txt", "base\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write(
        "big.txt",
        &"a very long line of new content with multiple words\n".repeat(3600),
    );
    repo.checkpoint("large change");
    let plan = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    assert_eq!(
        plan["admission"]["reasons"],
        json!([
            "changed_line_limit",
            "prompt_byte_limit",
            "single_path_limit"
        ])
    );
    assert!(
        plan["review_readiness"]["recovery"][0]
            .as_str()
            .unwrap()
            .contains("changed-line budget")
    );
    assert!(
        plan["review_readiness"]["recovery"][1]
            .as_str()
            .unwrap()
            .contains("request-byte budget")
    );
}

#[test]
fn capacity_diagnostic_preserves_plan_and_accounts_for_repeated_context() {
    let repo = Repo::new();
    repo.write(
        ".revkit/config.toml",
        "version=1\n[scope]\nexclude=['skip.txt']\n",
    );
    repo.write("removed.txt", "old\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::remove_file(repo.root().join("removed.txt")).unwrap();
    for i in 0..25 {
        repo.write(&format!("path-{i}.txt"), "\"\\\t\n");
    }
    repo.write("skip.txt", "excluded\n");
    repo.write(".env", "synthetic withheld value\n");
    repo.checkpoint("head");
    let args = ["plan", "--base", &base, "--format", "json"];
    let plain = repo.cli(0, &args);
    assert!(plain.get("review_capacity").is_none());
    let mut diagnosed = repo.cli(0, &[&args[..], &["--capacity-units", "1"]].concat());
    let capacity = diagnosed
        .as_object_mut()
        .unwrap()
        .remove("review_capacity")
        .unwrap();
    assert_eq!(diagnosed, plain);
    assert_eq!(capacity["status"], "structurally_impossible");
    assert_eq!(capacity["reasons"], json!(["file_count_lower_bound"]));
    assert_eq!(capacity["minimum_units_lower_bound"], 2);
    assert_eq!(capacity["selected"]["paths"], 25);
    assert_eq!(capacity["selected"]["changed_lines"], 25);
    assert_eq!(capacity["context_per_unit"]["paths"], 1);
    assert_eq!(capacity["context_per_unit"]["changed_lines"], 1);
    let paths = capacity["paths"].as_array().unwrap();
    assert_eq!(paths.len(), 26);
    let selected = paths
        .iter()
        .find(|row| row["path"] == "path-0.txt")
        .unwrap();
    let patch = "@@ -0,0 +1,1 @@\n+\"\\\t\n";
    assert_eq!(
        selected["payload_bytes_lower_bound"],
        serde_json::to_string(patch).unwrap().len() - 2 + 3
    );
    let context = paths
        .iter()
        .find(|row| row["path"] == "removed.txt")
        .unwrap();
    assert_eq!(
        context["payload_bytes_lower_bound"],
        serde_json::to_string("@@ -1,1 +0,0 @@\n-old\n")
            .unwrap()
            .len()
            - 2
    );
    let two = repo.cli(0, &[&args[..], &["--capacity-units", "2"]].concat());
    assert_eq!(two["review_capacity"]["status"], "not_ruled_out");
    assert_eq!(two["admission"]["status"], "admitted");
    assert_eq!(two["capacity"]["units"].as_array().unwrap().len(), 2);
    assert_eq!(two["capacity"]["unassigned_selected_paths"], json!([]));
    let text =
        String::from_utf8(repo.cli_stdout(0, &["plan", "--base", &base, "--capacity-units", "2"]))
            .unwrap();
    assert!(text.contains("Review capacity (at most 2 units): not_ruled_out"));
    assert!(text.contains("Repeated context per unit: 1 paths, 1 changed lines"));
    assert!(text.contains("Use unit-plan for exact admission"));
    assert!(!repo.root().join(".git/revkit").exists());
    repo.cli_stdout(1, &["plan", "--base", &base, "--capacity-units", "0"]);
}

#[test]
fn capacity_diagnostic_detects_payload_and_single_path_limits() {
    let repo = Repo::new();
    repo.write("base.txt", "unchanged\n");
    repo.write(".revkit/config.toml", "[limits]\nmax_prompt_bytes=49152\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    for i in 0..4 {
        repo.write(&format!("path-{i}.txt"), &"x".repeat(25_000));
    }
    repo.checkpoint("head");
    let args = [
        "plan",
        "--base",
        &base,
        "--capacity-units",
        "2",
        "--format",
        "json",
    ];
    let capacity = repo.cli(0, &args)["review_capacity"].clone();
    assert_eq!(capacity["status"], "structurally_impossible");
    assert_eq!(capacity["reasons"], json!(["payload_lower_bound"]));
    assert_eq!(capacity["minimum_units_lower_bound"], 3);
    assert_eq!(capacity["oversized_paths"], json!([]));
    repo.write("big.txt", &"x".repeat(60_000));
    repo.checkpoint("oversized");
    let capacity = repo.cli(0, &args)["review_capacity"].clone();
    assert_eq!(capacity["status"], "structurally_impossible");
    assert_eq!(capacity["reasons"], json!(["single_path_limit"]));
    assert_eq!(capacity["oversized_paths"], json!(["big.txt"]));
    assert!(capacity["minimum_units_lower_bound"].is_null());
}

#[test]
fn capacity_diagnostic_counts_context_against_each_line_budget() {
    let repo = Repo::new();
    repo.write(".revkit/config.toml", "[limits]\nmax_changed_lines=1500\n");
    repo.write("deleted.txt", &"old\n".repeat(500));
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::remove_file(repo.root().join("deleted.txt")).unwrap();
    for i in 0..3 {
        repo.write(&format!("path-{i}.txt"), &"new\n".repeat(800));
    }
    repo.checkpoint("head");
    let capacity = repo.cli(
        0,
        &[
            "plan",
            "--base",
            &base,
            "--capacity-units",
            "2",
            "--format",
            "json",
        ],
    )["review_capacity"]
        .clone();
    assert_eq!(capacity["status"], "structurally_impossible");
    assert_eq!(capacity["reasons"], json!(["changed_line_lower_bound"]));
    assert_eq!(capacity["unit_lower_bounds"]["changed_lines"], 3);
    assert_eq!(capacity["selected"]["changed_lines"], 2400);
    assert_eq!(capacity["context_per_unit"]["changed_lines"], 500);
}

#[test]
fn capacity_diagnostic_is_not_applicable_without_model_targets() {
    let repo = Repo::new();
    repo.write("removed.txt", "old\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::remove_file(repo.root().join("removed.txt")).unwrap();
    repo.checkpoint("head");
    let capacity = repo.cli(
        0,
        &[
            "plan",
            "--base",
            &base,
            "--capacity-units",
            "3",
            "--format",
            "json",
        ],
    )["review_capacity"]
        .clone();
    assert_eq!(capacity["status"], "not_applicable");
    assert_eq!(capacity["reasons"], json!(["no_model_targets"]));
    assert!(capacity["selected"].is_null());
    assert_eq!(capacity["paths"], json!([]));
}

#[test]
fn file_limit_counts_context_without_claiming_any_selected_paths_admitted() {
    let repo = Repo::new();
    for i in 0..25 {
        repo.write(&format!("old-{i}.txt"), "context\n");
    }
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    for i in 0..25 {
        fs::remove_file(repo.root().join(format!("old-{i}.txt"))).unwrap();
    }
    repo.write("new.txt", "new content\n");
    let head = repo.checkpoint("head");
    let plan = repo.cli(0, &["plan", "--commit", &head, "--format", "json"]);
    assert_eq!(
        plan["admission"]["reasons"],
        json!(["file_limit", "single_path_limit"])
    );
    assert_eq!(plan["capacity"]["units"], json!([]));
    assert_eq!(
        plan["capacity"]["unassigned_selected_paths"],
        json!(["new.txt"])
    );
    assert!(plan["admission"]["changed_lines"].is_null());
    assert!(plan["admission"]["prompt_bytes"].is_null());
    assert_eq!(plan["review_readiness"]["selected_paths"], 1);
    assert_eq!(plan["review_readiness"]["context_only_paths"], 25);
    assert_eq!(plan["review_readiness"]["model_admitted_paths"], 0);
    assert_eq!(plan["review_readiness"]["selected_not_admitted"], 1);
    assert!(
        plan["review_readiness"]["recovery"][0]
            .as_str()
            .unwrap()
            .contains("selected and context-only")
    );
    let text = String::from_utf8(repo.cli_stdout(0, &["plan", "--commit", &head])).unwrap();
    assert!(text.contains("26 of 25 request entries"));
    assert!(text.contains("not computed / 163840"));
    let capacity = repo.cli(
        0,
        &[
            "plan",
            "--commit",
            &head,
            "--capacity-units",
            "3",
            "--format",
            "json",
        ],
    )["review_capacity"]
        .clone();
    assert_eq!(capacity["status"], "structurally_impossible");
    assert_eq!(capacity["reasons"], json!(["context_file_limit"]));
    assert_eq!(capacity["context_per_unit"]["paths"], 25);
    assert!(capacity["minimum_units_lower_bound"].is_null());
    let unit = repo.cli(
        0,
        &[
            "unit-plan",
            "--commit",
            &head,
            "--path",
            "new.txt",
            "--format",
            "json",
        ],
    );
    assert_eq!(unit["admission"]["reasons"], json!(["file_limit"]));
    assert_eq!(unit["review_readiness"]["context_only_paths"], 25);
    assert_eq!(unit["review_readiness"]["model_admitted_paths"], 0);
    assert_eq!(unit["review_performed"], false);
    assert_eq!(unit["reviewed_paths"], 0);
    assert!(!repo.root().join(".git/revkit").exists());
}

#[test]
fn unit_plan_reports_full_denominator_and_retains_context_and_policy() {
    let repo = Repo::new();
    repo.write(
        ".revkit/config.toml",
        "version=1\n[scope]\nexclude=['skip.txt']\n[tiers]\nhigh=['critical/**']\n[checks]\na='exit 99'\n",
    );
    repo.write(
        ".revkit/rules/display.md",
        "---\nid: display\npaths: ['src/**']\n---\nPreserve labels.\n",
    );
    repo.write(
        ".revkit/rules/critical.md",
        "---\nid: critical\npaths: ['critical/**']\n---\nPreserve the invariant.\n",
    );
    repo.write("removed.txt", "context of a removed label\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::remove_file(repo.root().join("removed.txt")).unwrap();
    repo.write("src/a.txt", "new display\n");
    repo.write("src/b.txt", "other display\n");
    repo.write("critical/high.txt", "critical label\n");
    repo.write(
        "large.txt",
        &"ordinary display label and extended description\n".repeat(1300),
    );
    for i in 0..22 {
        repo.write(&format!("aux/{i:02}.txt"), "another label\n");
    }
    repo.write("skip.txt", "excluded label\n");
    repo.write(".env", "synthetic withheld value\n");
    let head = repo.checkpoint("head");
    let whole = repo.cli(
        0,
        &["plan", "--base", &base, "--head", &head, "--format", "json"],
    );
    assert_eq!(whole["admission"]["status"], "admitted");
    assert_eq!(whole["capacity"]["units"].as_array().unwrap().len(), 2);
    let args = [
        "unit-plan",
        "--base",
        &base,
        "--head",
        &head,
        "--path",
        "src/a.txt",
        "--path",
        "src/b.txt",
    ];
    let unit = repo.cli(0, &[&args[..], &["--format", "json"]].concat());
    assert_eq!(unit["kind"], "review_unit_plan");
    assert_eq!(unit["comparison"], whole["comparison"]);
    assert_eq!(unit["trusted_base"], whole["trusted_base"]);
    assert_legacy_binding(&unit, &whole);
    assert_eq!(unit["full_admission"]["reasons"], json!(["file_limit"]));
    assert_eq!(unit["full_admission"]["max_files"], 25);
    assert_eq!(unit["full_admission"]["max_changed_lines"], 1500);
    assert_eq!(unit["full_admission"]["max_prompt_bytes"], 49152);
    assert_eq!(unit["full_selected_paths"], 26);
    assert_eq!(unit["unit"], json!(["src/a.txt", "src/b.txt"]));
    assert_eq!(
        unit["unassigned_selected_paths"].as_array().unwrap().len(),
        24
    );
    assert!(
        unit["unassigned_selected_paths"]
            .as_array()
            .unwrap()
            .contains(&json!("critical/high.txt"))
    );
    assert_eq!(unit["tier"], "high");
    assert_eq!(unit["checks"], whole["checks"]);
    assert_eq!(
        unit["effective_rules"]["src/a.txt"],
        whole["effective_rules"]["src/a.txt"]
    );
    assert_eq!(unit["rules"][0]["id"], "display");
    assert_eq!(unit["rules"].as_array().unwrap().len(), 1);
    assert_eq!(unit["admission"]["status"], "admitted");
    assert_eq!(unit["admission"]["changed_lines"], 3);
    assert_eq!(unit["review_readiness"]["model_admitted_paths"], 2);
    assert_eq!(unit["review_readiness"]["selected_not_admitted"], 0);
    assert_eq!(unit["review_readiness"]["context_only_paths"], 1);
    assert_eq!(unit["review_readiness"]["excluded_entries"], 2);
    assert!(
        unit["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["path"] == "removed.txt" && row["scope"]["status"] == "context_only")
    );
    assert!(
        unit["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["path"].is_null() && row["scope"]["reason"] == "secret_path")
    );
    assert_eq!(unit["review_performed"], false);
    assert_eq!(unit["reviewed_paths"], 0);
    assert!(unit.get("input_binding").is_none());
    let text = String::from_utf8(repo.cli_stdout(0, &args)).unwrap();
    assert!(text.contains(
        "26 selected paths; admission: over_limit; 2 assigned to this unit; 24 not assigned"
    ));
    assert!(text.contains("No whole-comparison review or coverage verdict."));
    assert!(text.contains("Inherited check: a (not runnable by this unit)"));
    assert!(!text.contains("requires --run-checks"));
    let whole_text =
        String::from_utf8(repo.cli_stdout(0, &["plan", "--base", &base, "--head", &head])).unwrap();
    assert!(whole_text.contains("Planned check: a (requires --run-checks)"));
    let large = repo.cli(
        0,
        &[
            "unit-plan",
            "--base",
            &base,
            "--head",
            &head,
            "--path",
            "large.txt",
            "--format",
            "json",
        ],
    );
    assert_eq!(large["admission"]["reasons"], json!(["prompt_byte_limit"]));
    assert_eq!(large["review_readiness"]["model_admitted_paths"], 0);
    assert_eq!(large["review_readiness"]["selected_not_admitted"], 1);
    assert_eq!(large["review_readiness"]["context_only_paths"], 1);
    assert_eq!(
        large["unassigned_selected_paths"].as_array().unwrap().len(),
        25
    );
    assert!(!repo.root().join(".git/revkit").exists());
}

#[test]
fn unit_plan_identity_is_order_independent_and_bound_to_original_inputs() {
    let repo = Repo::new();
    repo.write("a.txt", "before\n");
    repo.write("b.txt", "before\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("a.txt", "after A\n");
    repo.write("b.txt", "after B\n");
    let head = repo.checkpoint("head");
    let plan = |base: &str, head: &str, requirements: &str, first: &str, second: &str| {
        repo.cli(
            0,
            &[
                "unit-plan",
                "--base",
                base,
                "--head",
                head,
                "--requirements",
                requirements,
                "--path",
                first,
                "--path",
                second,
                "--format",
                "json",
            ],
        )
    };
    let original = plan(&base, &head, "labels", "a.txt", "b.txt");
    assert_eq!(original, plan(&base, &head, "labels", "b.txt", "a.txt"));
    assert_ne!(
        original["unit_sha256"],
        plan(&base, &head, "changed labels", "a.txt", "b.txt")["unit_sha256"]
    );
    let one = repo.cli(
        0,
        &[
            "unit-plan",
            "--base",
            &base,
            "--head",
            &head,
            "--requirements",
            "labels",
            "--path",
            "a.txt",
            "--format",
            "json",
        ],
    );
    assert_ne!(original["unit_sha256"], one["unit_sha256"]);
    assert_eq!(original["full_input_binding"], one["full_input_binding"]);
    repo.write("unrelated.txt", "another label\n");
    let next = repo.checkpoint("new head");
    assert_ne!(
        original["unit_sha256"],
        plan(&base, &next, "labels", "a.txt", "b.txt")["unit_sha256"]
    );
    repo.git(&["checkout", "-q", "main"]);
    repo.write("policy-notes.txt", "trusted base update\n");
    let next_base = repo.checkpoint("updated trusted base");
    let other = plan(&next_base, &head, "labels", "a.txt", "b.txt");
    assert_eq!(other["comparison"]["base"], base);
    assert_eq!(other["trusted_base"], next_base);
    assert_ne!(original["unit_sha256"], other["unit_sha256"]);
}

#[test]
fn unit_plan_rejects_ineligible_paths_and_whole_evidence_consumers() {
    let repo = Repo::new();
    repo.write(
        ".revkit/config.toml",
        "version=1\n[scope]\nexclude=['skip.txt']\n",
    );
    repo.write("deleted.txt", "old label\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    fs::remove_file(repo.root().join("deleted.txt")).unwrap();
    repo.write("a.txt", "display label\n");
    repo.write("skip.txt", "skip\n");
    repo.write(".env", "synthetic withheld value\n");
    repo.checkpoint("head");
    for paths in [
        vec![],
        vec!["--path", ""],
        vec!["--path", "a.txt", "--path", "a.txt"],
        vec!["--path", "*.txt"],
        vec!["--path", "unchanged.txt"],
        vec!["--path", "deleted.txt"],
        vec!["--path", "skip.txt"],
        vec!["--path", ".env"],
    ] {
        let args = [
            &["unit-plan", "--base", "main", "--format", "json"][..],
            &paths,
        ]
        .concat();
        let error = repo.cli(1, &args);
        assert_eq!(error["kind"], "error");
        assert!(!error.to_string().contains(".env"));
    }
    let unit = repo.cli(
        0,
        &[
            "unit-plan",
            "--base",
            "main",
            "--path",
            "a.txt",
            "--format",
            "json",
        ],
    );
    repo.write(".git/unit.json", &unit.to_string());
    repo.write(
        ".git/export.json",
        &verdicts(&[finding("a.txt", "a1")]).to_string(),
    );
    let verify = repo.cli(
        4,
        &[
            "verify",
            "--base",
            "main",
            "--receipt",
            ".git/unit.json",
            "--format",
            "json",
        ],
    );
    assert_eq!(verify["status"], "stale");
    let attach = repo.cli(
        4,
        &[
            "receipt",
            "attach",
            "--base",
            "main",
            "--receipt",
            ".git/unit.json",
            "--notes-ref",
            "refs/notes/revkit-unit",
            "--format",
            "json",
        ],
    );
    assert_eq!(attach["attached"], false);
    assert!(!repo.root().join(".git/refs/notes/revkit-unit").exists());
    assert_eq!(
        repo.cli(
            1,
            &[
                "receipt",
                "restamp",
                "--base",
                "main",
                "--receipt",
                ".git/unit.json",
                "--format",
                "json"
            ]
        )["kind"],
        "error"
    );
    let inspect = repo.cli(
        1,
        &[
            "inspect-result",
            "--adapter",
            "antigravity",
            "--base",
            "main",
            "--plan-file",
            ".git/unit.json",
            "--result-file",
            ".git/export.json",
            "--format",
            "json",
        ],
    );
    assert_eq!(inspect["kind"], "error");
    assert!(!repo.root().join(".git/revkit").exists());
}

#[test]
fn unit_plan_cannot_bypass_incomplete_original_classification() {
    let repo = Repo::new();
    repo.write("a.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("a.txt", "after\n");
    let large = "x".repeat(1024 * 1024);
    for i in 0..65 {
        repo.write(&format!("z/{i:02}.txt"), &large);
    }
    repo.checkpoint("head");
    let whole = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    assert_eq!(
        whole["admission"]["reasons"],
        json!(["classification_limit"])
    );
    let capacity = repo.cli(
        0,
        &[
            "plan",
            "--base",
            "main",
            "--capacity-units",
            "3",
            "--format",
            "json",
        ],
    )["review_capacity"]
        .clone();
    assert_eq!(capacity["status"], "unavailable");
    assert_eq!(capacity["reasons"], json!(["classification_limit"]));
    assert!(capacity["selected"].is_null());
    assert_eq!(capacity["paths"], json!([]));
    let unit = repo.cli(
        1,
        &[
            "unit-plan",
            "--base",
            "main",
            "--path",
            "a.txt",
            "--format",
            "json",
        ],
    );
    assert!(
        unit["error"]["message"]
            .as_str()
            .unwrap()
            .contains("incomplete classification")
    );
    let coverage = repo.cli(
        1,
        &[
            "unit-coverage",
            "--base",
            "main",
            "--run",
            "unit-run-0000000000000000",
            "--format",
            "json",
        ],
    );
    assert!(
        coverage["error"]["message"]
            .as_str()
            .unwrap()
            .contains("incomplete classification")
    );
}

#[test]
fn portable_receipt_is_minimized_and_bound_to_independent_inputs() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "private source excerpt\n");
    let head = repo.checkpoint("head");
    let requirements = "private operator requirements";
    let report = repo.review(
        2,
        &repo.stub(verdicts(&[finding("file.txt", "a2")]), true),
        &["--requirements", requirements],
    );
    let bytes = repo.cli_stdout(
        0,
        &[
            "receipt",
            "export",
            "--run",
            report["run_id"].as_str().unwrap(),
        ],
    );
    let receipt: Value = serde_json::from_slice(&bytes).unwrap();
    let serialized = String::from_utf8(bytes).unwrap();
    for private in [
        "private source excerpt",
        requirements,
        "Preview uses the live delivery mode.",
    ] {
        assert!(!serialized.contains(private));
    }
    assert_eq!(receipt["evidence"]["comparison"]["head"], head);
    assert_eq!(receipt["evidence"]["findings"][0]["severity"], "P2");
    let clone = Repo(tempfile::tempdir().unwrap());
    clone.git(&["clone", "-q", repo.root().to_str().unwrap(), "."]);
    clone.write(".git/receipt.json", &serialized);
    let verify = |code, base, requirements| {
        clone.cli(
            code,
            &[
                "verify",
                "--base",
                base,
                "--receipt",
                ".git/receipt.json",
                "--requirements",
                requirements,
                "--format",
                "json",
            ],
        )
    };
    let verified = verify(2, "origin/main", requirements);
    assert_eq!(verified["status"], "findings");
    assert_eq!(verified["authenticated"], false);
    repo.write(".git/trusted-receipt.json", &serialized);
    clone.write(".git/trusted-receipt.json", "invalid receipt");
    assert_eq!(
        repo.cli(
            2,
            &[
                "--repo",
                clone.root().to_str().unwrap(),
                "verify",
                "--base",
                "origin/main",
                "--receipt",
                ".git/trusted-receipt.json",
                "--requirements",
                requirements,
                "--format",
                "json"
            ]
        )["status"],
        "findings"
    );
    assert_eq!(verify(4, "origin/main", "changed")["status"], "stale");
    clone.write("file.txt", "new head\n");
    clone.checkpoint("new head");
    assert_eq!(verify(4, "origin/main", requirements)["status"], "stale");
    clone.git(&["checkout", "-q", "--detach", &head]);
    clone.git(&["checkout", "-qb", "policy", "origin/main"]);
    clone.write(".revkit/config.toml", "version=1\n[checks]\na='exit 9'\n");
    clone.checkpoint("new base policy");
    clone.git(&["checkout", "-q", "--detach", &head]);
    assert_eq!(verify(4, "policy", requirements)["status"], "stale");
    let mut changed = receipt;
    changed["evidence"]["status"] = json!("clean");
    clone.write(".git/receipt.json", &changed.to_string());
    assert_eq!(verify(4, "origin/main", requirements)["status"], "stale");
    clone.write(
        ".git/receipt.json",
        r#"{"kind":"receipt","schema_version":2,"new_evidence":{}}"#,
    );
    assert_eq!(verify(4, "origin/main", requirements)["status"], "stale");
    clone.write(".git/receipt.json", "invalid receipt");
    assert_eq!(verify(1, "origin/main", requirements)["kind"], "error");
    fs::remove_file(clone.root().join(".git/receipt.json")).unwrap();
    assert_eq!(verify(4, "origin/main", requirements)["status"], "missing");
}

#[test]
fn receipt_verification_never_runs_checks_and_rejects_unsettled_reports() {
    let repo = Repo::new();
    let marker = repo.root().join(".git/check-called");
    repo.write(
        ".revkit/config.toml",
        &format!(
            "version=1\n[checks]\na=\"grep -qx after file.py && echo private-check-output && touch '{}'\"\n",
            marker.display()
        ),
    );
    repo.write("file.py", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.py", "after\n");
    repo.checkpoint("head");
    let stub = repo.stub(verdicts(&[clean("file.py")]), true);
    let verify_latest = |code| {
        let receipt = repo.cli_stdout(0, &["receipt", "export"]);
        assert!(!String::from_utf8_lossy(&receipt).contains("private-check-output"));
        fs::write(repo.root().join(".git/receipt.json"), receipt).unwrap();
        repo.cli(
            code,
            &[
                "verify",
                "--base",
                "main",
                "--receipt",
                ".git/receipt.json",
                "--format",
                "json",
            ],
        )
    };
    repo.review(5, &stub, &[]);
    assert_eq!(verify_latest(5)["status"], "checks_failed");
    repo.review(3, &repo.stub(verdicts(&[]), true), &["--run-checks"]);
    assert_eq!(verify_latest(3)["status"], "incomplete");
    let stub = repo.stub(verdicts(&[clean("file.py")]), true);
    let complete = repo.review(0, &stub, &["--run-checks"]);
    fs::remove_file(&stub).unwrap();
    fs::remove_file(&marker).unwrap();
    repo.write("file.py", "dirty checkout\n");
    assert_eq!(verify_latest(0)["status"], "current");
    assert!(!marker.exists(), "offline verification executed a check");
    let saved = repo
        .root()
        .join(".git/revkit")
        .join(format!("{}.json", complete["run_id"].as_str().unwrap()));
    let mut old: Value = serde_json::from_slice(&fs::read(&saved).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("input_binding");
    old.as_object_mut().unwrap().remove("producer_version");
    fs::write(saved, old.to_string()).unwrap();
    assert_eq!(
        repo.cli(0, &["findings", "--format", "json"])["kind"],
        "findings"
    );
    assert_eq!(
        repo.cli(1, &["receipt", "export", "--format", "json"])["kind"],
        "error"
    );
}

#[test]
fn receipt_distinguishes_checks_only_from_model_review() {
    let repo = Repo::new();
    repo.write(".revkit/config.toml", "version=1\n[checks]\na='true'\n");
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let plan = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    assert_eq!(plan["admission"]["status"], "checks_only");
    assert_eq!(plan["review_readiness"]["model_admitted_paths"], 0);
    assert_eq!(plan["review_readiness"]["selected_not_admitted"], 1);
    assert_eq!(plan["review_readiness"]["recovery"], json!([]));
    let capacity = repo.cli(
        0,
        &[
            "plan",
            "--base",
            "main",
            "--capacity-units",
            "3",
            "--format",
            "json",
        ],
    )["review_capacity"]
        .clone();
    assert_eq!(capacity["status"], "unavailable");
    assert_eq!(capacity["reasons"], json!(["checks_only"]));
    assert!(capacity["selected"].is_null());
    let unit = repo.cli(
        0,
        &[
            "unit-plan",
            "--base",
            "main",
            "--path",
            "file.txt",
            "--format",
            "json",
        ],
    );
    assert_eq!(unit["tier"], "checks_only");
    assert_eq!(unit["admission"]["status"], "checks_only");
    assert_eq!(unit["review_readiness"]["model_admitted_paths"], 0);
    assert_eq!(unit["review_performed"], false);
    let report = repo.review(0, &repo.root().join("missing-reviewer"), &["--run-checks"]);
    assert_eq!(report["status"], "checks_only");
    let receipt = repo.cli_stdout(0, &["receipt", "export"]);
    let evidence: Value = serde_json::from_slice(&receipt).unwrap();
    assert_eq!(evidence["evidence"]["status"], "checks_only");
    fs::write(repo.root().join(".git/receipt.json"), receipt).unwrap();
    let verified = repo.cli(
        0,
        &[
            "verify",
            "--base",
            "main",
            "--receipt",
            ".git/receipt.json",
            "--format",
            "json",
        ],
    );
    assert_eq!(verified["status"], "current");
    assert_eq!(verified["recorded_status"], "checks_only");
}

#[test]
fn restamp_preserves_original_evidence_and_transports_via_explicit_notes() {
    let repo = Repo::new();
    repo.git(&["config", "user.name", "Fixture"]);
    repo.git(&["config", "user.email", "fixture@example.invalid"]);
    let marker = repo.root().join(".git/check-called");
    repo.write(
        ".revkit/config.toml",
        &format!(
            "version=1\n[checks]\na=\"grep -qx after file.py && touch '{}'\"\n",
            marker.display()
        ),
    );
    repo.write("file.py", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.py", "after\n");
    let original = repo.checkpoint("head");
    let stub = repo.stub(verdicts(&[finding("file.py", "a2")]), true);
    repo.review(
        2,
        &stub,
        &["--run-checks", "--requirements", "keep behavior"],
    );
    let exported = repo.cli_stdout(0, &["receipt", "export"]);
    fs::write(repo.root().join(".git/source.json"), &exported).unwrap();
    let original_receipt: Value = serde_json::from_slice(&exported).unwrap();
    fs::remove_file(stub).unwrap();
    fs::remove_file(&marker).unwrap();
    // Keep the original review commit reachable for independent verification.
    repo.git(&["branch", "reviewed", &original]);
    repo.git(&["commit", "--amend", "-qm", "new commit message"]);
    let head = repo.git(&["rev-parse", "HEAD"]);
    assert_ne!(head, original);
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["commit", "--allow-empty", "-qm", "identical base tree"]);
    repo.git(&["checkout", "-q", "change"]);
    assert_eq!(
        repo.cli(
            4,
            &[
                "verify",
                "--base",
                "main",
                "--receipt",
                ".git/source.json",
                "--requirements",
                "keep behavior",
                "--format",
                "json"
            ]
        )["status"],
        "stale"
    );
    let restamp = |code, requirements| {
        repo.cli(
            code,
            &[
                "receipt",
                "restamp",
                "--base",
                "main",
                "--receipt",
                ".git/source.json",
                "--requirements",
                requirements,
                "--format",
                "json",
            ],
        )
    };
    assert_eq!(restamp(1, "different requirements")["kind"], "error");
    let stamped = restamp(0, "keep behavior");
    assert_eq!(stamped["evidence"], original_receipt["evidence"]);
    assert_eq!(
        stamped["evidence_sha256"],
        original_receipt["evidence_sha256"]
    );
    assert_eq!(stamped["restamp"]["comparison"]["head"], head);
    repo.write(".git/stamped.json", &stamped.to_string());
    let attach = [
        "receipt",
        "attach",
        "--base",
        "main",
        "--receipt",
        ".git/stamped.json",
        "--notes-ref",
        "refs/notes/revkit",
        "--requirements",
        "keep behavior",
        "--format",
        "json",
    ];
    let attached = repo.cli(2, &attach);
    assert_eq!(attached["attached"], true);
    assert_eq!(attached["verification"]["restamped"], true);
    // Notes are not overwritten, including when the receipt is unchanged.
    assert_eq!(repo.cli(1, &attach)["kind"], "error");
    let note_tip = repo.git(&["rev-parse", "refs/notes/revkit"]);
    let note_oid = repo.git(&["notes", "--ref=refs/notes/revkit", "list", &head]);
    assert_eq!(note_oid, repo.git(&["hash-object", ".git/stamped.json"]));
    let original_base = original_receipt["evidence"]["comparison"]["requested_base"]
        .as_str()
        .unwrap();
    assert_eq!(
        repo.cli(
            2,
            &[
                "receipt",
                "attach",
                "--base",
                original_base,
                "--head",
                &original,
                "--receipt",
                ".git/source.json",
                "--notes-ref",
                "refs/notes/revkit",
                "--requirements",
                "keep behavior",
                "--format",
                "json"
            ]
        )["attached"],
        true
    );
    assert_eq!(repo.git(&["rev-parse", "refs/notes/revkit^"]), note_tip);
    assert_eq!(
        repo.git(&["notes", "--ref=refs/notes/revkit", "list", &head]),
        note_oid
    );
    assert_eq!(
        repo.git(&["notes", "--ref=refs/notes/revkit", "list", &original]),
        repo.git(&["hash-object", ".git/source.json"])
    );
    let clone = Repo(tempfile::tempdir().unwrap());
    clone.git(&[
        "clone",
        "-q",
        "--no-local",
        repo.root().to_str().unwrap(),
        ".",
    ]);
    let verify = |code, reference| {
        clone.cli(
            code,
            &[
                "verify",
                "--base",
                "origin/main",
                "--head",
                &head,
                "--notes-ref",
                reference,
                "--requirements",
                "keep behavior",
                "--format",
                "json",
            ],
        )
    };
    assert_eq!(verify(4, "refs/notes/revkit")["status"], "missing");
    clone.git(&[
        "fetch",
        "-q",
        "origin",
        "refs/notes/revkit:refs/notes/trusted-revkit",
    ]);
    let verified = verify(2, "refs/notes/trusted-revkit");
    assert_eq!(verified["status"], "findings");
    assert_eq!(verified["head"], head);
    assert_eq!(verified["reviewed_head"], original);
    assert_eq!(verified["restamped"], true);
    assert_eq!(verified["authenticated"], false);
    assert_eq!(verify(4, "refs/notes/revkit")["status"], "missing");
    assert_eq!(verify(1, "refs/heads/change")["kind"], "error");
    // A notes transport alone does not retain the originally reviewed Git object.
    let limited_clone = Repo(tempfile::tempdir().unwrap());
    limited_clone.git(&[
        "clone",
        "-q",
        "--no-local",
        "--single-branch",
        "--branch",
        "change",
        repo.root().to_str().unwrap(),
        ".",
    ]);
    limited_clone.git(&[
        "fetch",
        "-q",
        "origin",
        "refs/heads/main:refs/remotes/origin/main",
        "refs/notes/revkit:refs/notes/trusted-revkit",
    ]);
    let missing_history = limited_clone.cli(
        4,
        &[
            "verify",
            "--base",
            "origin/main",
            "--head",
            &head,
            "--notes-ref",
            "refs/notes/trusted-revkit",
            "--requirements",
            "keep behavior",
            "--format",
            "json",
        ],
    );
    assert_eq!(
        missing_history["reason"],
        "Original review comparison is unavailable"
    );
    limited_clone.git(&[
        "fetch",
        "-q",
        "origin",
        "refs/heads/reviewed:refs/remotes/origin/reviewed",
    ]);
    assert_eq!(
        limited_clone.cli(
            2,
            &[
                "verify",
                "--base",
                "origin/main",
                "--head",
                &head,
                "--notes-ref",
                "refs/notes/trusted-revkit",
                "--requirements",
                "keep behavior",
                "--format",
                "json"
            ]
        )["reviewed_head"],
        original
    );
    assert!(!marker.exists(), "receipt operations reran a check");
}

#[test]
fn restamp_rejects_changed_tree_policy_and_incomplete_check_evidence() {
    let repo = Repo::new();
    repo.write(".revkit/config.toml", "version=1\n[checks]\na='true'\n");
    repo.write("file.py", "before\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.py", "after\n");
    let original = repo.checkpoint("head");
    let stub = repo.stub(verdicts(&[clean("file.py")]), true);
    let export = |name: &str| {
        fs::write(
            repo.root().join(name),
            repo.cli_stdout(0, &["receipt", "export"]),
        )
        .unwrap();
    };
    repo.review(5, &stub, &[]);
    export(".git/no-checks.json");
    repo.review(3, &repo.stub(verdicts(&[]), true), &["--run-checks"]);
    export(".git/incomplete.json");
    repo.review(
        0,
        &repo.stub(verdicts(&[clean("file.py")]), true),
        &["--run-checks"],
    );
    export(".git/complete.json");
    let restamp = |code, path| {
        repo.cli(
            code,
            &[
                "receipt",
                "restamp",
                "--base",
                "main",
                "--receipt",
                path,
                "--format",
                "json",
            ],
        )
    };
    repo.git(&["branch", "reviewed", &original]);
    repo.git(&["commit", "--amend", "-qm", "metadata only"]);
    assert_eq!(restamp(1, ".git/no-checks.json")["kind"], "error");
    assert_eq!(restamp(1, ".git/incomplete.json")["kind"], "error");
    assert_eq!(restamp(0, ".git/complete.json")["kind"], "receipt");
    // Same file patch on a different full base and head tree is not equivalent.
    repo.git(&["checkout", "-q", "main"]);
    repo.write("unrelated.py", "new file\n");
    repo.checkpoint("base adds unrelated file");
    repo.git(&["checkout", "-q", "change"]);
    repo.git(&["rebase", "main"]);
    assert_eq!(restamp(1, ".git/complete.json")["kind"], "error");
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["reset", "--hard", &base]);
    repo.write(".revkit/config.toml", "version=1\n[checks]\na='exit 7'\n");
    repo.checkpoint("changed trusted check");
    repo.git(&["checkout", "-q", "--detach", &original]);
    assert_eq!(restamp(1, ".git/complete.json")["kind"], "error");
}

#[test]
fn lifecycle_distinguishes_repeats_covered_absence_and_unreviewed_paths() {
    let repo = Repo::new();
    for path in ["a.py", "b.py", "c.py", "d.py", "e.py"] {
        repo.write(path, "before\n");
    }
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    for path in ["a.py", "b.py", "c.py", "d.py"] {
        repo.write(path, "after\n");
    }
    let before_head = repo.checkpoint("first review");
    let initial = repo.review(
        2,
        &repo.stub(
            verdicts(&[
                finding("a.py", "a2"),
                finding("b.py", "a4"),
                finding("c.py", "a6"),
                finding("d.py", "a8"),
            ]),
            true,
        ),
        &["--requirements", "keep preview behavior"],
    );
    repo.write("d.py", "before\n");
    repo.write("e.py", "after\n");
    let after_head = repo.checkpoint("second review");
    let mut repeated = finding("a.py", "a2");
    repeated["findings"][0]["severity"] = json!("P1");
    let stub = repo.stub(
        verdicts(&[repeated, clean("b.py"), finding("e.py", "a8")]),
        true,
    );
    let later = repo.review(3, &stub, &["--requirements", "keep preview behavior"]);
    fs::remove_file(stub).unwrap();
    repo.write("a.py", "uncommitted content\n");
    let before = initial["run_id"].as_str().unwrap();
    let after = later["run_id"].as_str().unwrap();
    let args = |requirements| {
        vec![
            "lifecycle",
            "--before",
            before,
            "--after",
            after,
            "--requirements",
            requirements,
            "--format",
            "json",
        ]
    };
    let report = repo.cli(0, &args("keep preview behavior"));
    assert_eq!(report["before"]["head"], before_head);
    assert_eq!(report["after"]["head"], after_head);
    assert_eq!(report["after"]["status"], "incomplete");
    assert_eq!(report["proves_repair"], false);
    let entries = report["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 5);
    let for_path = |path| {
        entries
            .iter()
            .find(|entry| entry["before"]["path"].as_str() == Some(path))
            .unwrap()
    };
    let repeated = for_path("a.py");
    assert_eq!(repeated["observation"], "repeated");
    assert_ne!(repeated["before"]["id"], repeated["after"]["id"]);
    assert_eq!(repeated["before"]["severity"], "P2");
    assert_eq!(repeated["after"]["severity"], "P1");
    assert_eq!(repeated["after"]["coverage"], "settled_with_findings");
    assert_eq!(for_path("b.py")["observation"], "absent_on_covered_path");
    assert_eq!(for_path("c.py")["observation"], "later_unsettled");
    assert_eq!(for_path("d.py")["observation"], "later_out_of_scope");
    let new = entries
        .iter()
        .find(|e| e["after"]["path"] == "e.py")
        .unwrap();
    assert_eq!(new["observation"], "new");
    assert!(new["before"].is_null());
    assert_eq!(
        repo.cli(1, &args("different requirements"))["kind"],
        "error"
    );
    let original_findings = repo.cli(0, &["findings", "--run", before, "--format", "json"]);
    assert_eq!(original_findings["findings"], initial["findings"]);
}

#[test]
fn lifecycle_keeps_checks_only_distinct_and_rejects_changed_trusted_base() {
    let repo = Repo::new();
    repo.write(".revkit/config.toml", "version=1\n[checks]\na='true'\n");
    repo.write("a.md", "before\n");
    repo.write("b.py", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("a.md", "after\n");
    repo.write("b.py", "after\n");
    repo.checkpoint("first round");
    let first = repo.review(
        2,
        &repo.stub(verdicts(&[finding("a.md", "a2"), clean("b.py")]), true),
        &["--run-checks"],
    );
    repo.write("b.py", "before\n");
    repo.checkpoint("checks only");
    let second = repo.review(0, &repo.root().join("missing-reviewer"), &["--run-checks"]);
    let before = first["run_id"].as_str().unwrap();
    let after = second["run_id"].as_str().unwrap();
    let result = repo.cli(
        0,
        &[
            "lifecycle",
            "--before",
            before,
            "--after",
            after,
            "--format",
            "json",
        ],
    );
    assert_eq!(result["after"]["status"], "checks_only");
    assert_eq!(result["entries"][0]["observation"], "later_model_skipped");
    assert_eq!(result["proves_repair"], false);
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["commit", "--allow-empty", "-qm", "new trusted base"]);
    repo.git(&["checkout", "-q", "change"]);
    let third = repo.review(0, &repo.root().join("missing-reviewer"), &["--run-checks"]);
    assert_eq!(
        repo.cli(
            1,
            &[
                "lifecycle",
                "--before",
                before,
                "--after",
                third["run_id"].as_str().unwrap(),
                "--format",
                "json"
            ]
        )["kind"],
        "error"
    );
}

#[test]
fn lifecycle_base_anchor_follows_later_assignment_not_old_destination() {
    let repo = Repo::new();
    let original = (1..=24)
        .map(|n| format!("stable label {n}\n"))
        .collect::<String>();
    repo.write("old.py", &original);
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.git(&["mv", "old.py", "new.py"]);
    repo.write(
        "new.py",
        &original.replacen("stable label 1\n", "updated label 1\n", 1),
    );
    repo.checkpoint("rename");
    let first = repo.review(
        2,
        &repo.stub(verdicts(&[finding("new.py", "a1")]), true),
        &[],
    );
    assert_eq!(first["findings"][0]["path"], "old.py");
    assert_eq!(first["findings"][0]["side"], "base");
    repo.git(&["mv", "new.py", "different.py"]);
    repo.checkpoint("new destination");
    let second = repo.review(0, &repo.stub(verdicts(&[clean("different.py")]), true), &[]);
    let compare = |later: &Value| {
        repo.cli(
            0,
            &[
                "lifecycle",
                "--before",
                first["run_id"].as_str().unwrap(),
                "--after",
                later["run_id"].as_str().unwrap(),
                "--format",
                "json",
            ],
        )
    };
    assert_eq!(
        compare(&second)["entries"][0]["observation"],
        "absent_on_covered_path"
    );
    repo.git(&["mv", "different.py", "new.py"]);
    repo.write("new.py", "entirely unrelated content\n");
    repo.checkpoint("unrelated addition");
    let third = repo.review(0, &repo.stub(verdicts(&[clean("new.py")]), true), &[]);
    assert_eq!(
        compare(&third)["entries"][0]["observation"],
        "later_out_of_scope"
    );
}

#[test]
fn operator_dispositions_bind_exact_reports_and_never_clear_raw_findings() {
    let repo = Repo::new();
    repo.write("file.py", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.py", "after\n");
    let head = repo.checkpoint("first");
    let mut high = finding("file.py", "a2");
    high["findings"][0]["severity"] = json!("P1");
    let first = repo.review(2, &repo.stub(verdicts(&[high]), true), &[]);
    let run = first["run_id"].as_str().unwrap();
    let id = first["findings"][0]["id"].as_str().unwrap();
    let record = |code, kind, extra: &[&str]| {
        let mut args = vec![
            "disposition",
            "record",
            "--base",
            "main",
            "--run",
            run,
            "--finding",
            id,
            "--kind",
            kind,
            "--reason",
            "Reviewed by maintainer",
            "--approved-by",
            "Fixture",
            "--format",
            "json",
        ];
        args.extend(extra);
        repo.cli(code, &args)
    };
    assert_eq!(record(1, "waiver", &[])["kind"], "error");
    assert_eq!(record(1, "challenge", &["--authorized"])["kind"], "error");
    let waived = record(0, "waiver", &["--authorized"]);
    assert_eq!(waived["observation"]["record"]["severity"], "P1");
    assert_eq!(waived["changes_review_verdict"], false);
    repo.write(
        ".git/evidence.txt",
        "Operator-reviewed benign fixture evidence.",
    );
    let challenge = record(
        0,
        "challenge",
        &["--authorized", "--evidence", ".git/evidence.txt"],
    );
    assert!(challenge["observation"]["record"]["evidence_sha256"].is_string());
    assert!(!challenge.to_string().contains("benign fixture evidence"));
    assert_eq!(
        record(
            1,
            "reviewed-repair",
            &["--authorized", "--evidence", ".git/evidence.txt"]
        )["kind"],
        "error"
    );
    let show = || {
        repo.cli(
            0,
            &[
                "disposition",
                "show",
                "--base",
                "main",
                "--run",
                run,
                "--finding",
                id,
                "--format",
                "json",
            ],
        )
    };
    let assert_dispositions = |status: &str| {
        let response = show();
        let observations = response["observations"].as_array().unwrap();
        assert_eq!(observations.len(), 2);
        for expected in [&waived, &challenge] {
            assert!(observations.iter().any(|row| {
                row["id"] == expected["observation"]["id"] && row["status"] == status
            }));
        }
    };
    assert_dispositions("current");
    let challenge_id = challenge["observation"]["id"].as_str().unwrap();
    let challenge_file = repo
        .root()
        .join(format!(".git/revkit/dispositions/{challenge_id}.json"));
    let original = fs::read(&challenge_file).unwrap();
    for changed_version in [false, true] {
        let mut modified: Value = serde_json::from_slice(&original).unwrap();
        if changed_version {
            modified["inputs"]["capacity_version"] = Value::Null;
        } else {
            modified["inputs"]["plan_sha256"] = json!("0".repeat(64));
        }
        fs::write(&challenge_file, serde_json::to_vec(&modified).unwrap()).unwrap();
        let shown = show();
        let observations = shown["observations"].as_array().unwrap();
        assert!(
            observations
                .iter()
                .any(|row| row["id"] == waived["observation"]["id"] && row["status"] == "current")
        );
        assert!(
            observations
                .iter()
                .any(|row| row["id"] == challenge_id && row["status"] == "stale")
        );
    }
    fs::write(&challenge_file, original).unwrap();
    assert_eq!(
        repo.cli(0, &["findings", "--run", run, "--format", "json"])["findings"],
        first["findings"]
    );
    repo.write("file.py", "updated\n");
    repo.checkpoint("new head");
    assert_dispositions("stale");
    let second = repo.review(0, &repo.stub(verdicts(&[clean("file.py")]), true), &[]);
    let against = second["run_id"].as_str().unwrap();
    assert_eq!(
        record(1, "waiver", &["--authorized", "--against", against])["kind"],
        "error"
    );
    assert_eq!(
        record(
            1,
            "reviewed-repair",
            &["--authorized", "--against", against]
        )["kind"],
        "error"
    );
    let repair = record(
        0,
        "reviewed-repair",
        &[
            "--authorized",
            "--against",
            against,
            "--evidence",
            ".git/evidence.txt",
        ],
    );
    assert_eq!(repair["observation"]["record"]["kind"], "reviewed_repair");
    assert_ne!(repair["observation"]["record"]["target"]["head"], head);
    assert_eq!(show()["observations"].as_array().unwrap().len(), 3);
    assert_eq!(
        show()["observations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["status"] == "current")
            .count(),
        1
    );
    let source_path = repo.root().join(".git/revkit").join(format!("{run}.json"));
    let mut original: Value = serde_json::from_slice(&fs::read(&source_path).unwrap()).unwrap();
    original["findings"] = json!([]);
    fs::write(&source_path, serde_json::to_vec(&original).unwrap()).unwrap();
    let stale = show();
    assert_eq!(stale["observations"].as_array().unwrap().len(), 3);
    assert!(
        stale["observations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["status"] == "stale")
    );
}

#[test]
fn grouping_round_limit_and_expired_metadata_preserve_review_results() {
    let repo = Repo::new();
    repo.write("file.py", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.py", "after\n");
    repo.checkpoint("head");
    let stub = repo.stub(verdicts(&[finding("file.py", "a2")]), true);
    let first = repo.review(2, &stub, &[]);
    let run = first["run_id"].as_str().unwrap();
    let id = first["findings"][0]["id"].as_str().unwrap();
    let member = format!("same root={id}");
    let grouped = repo.cli(
        0,
        &[
            "group", "--run", run, "--member", &member, "--format", "json",
        ],
    );
    assert_eq!(grouped["groups"]["same root"][0], first["findings"][0]);
    assert_eq!(grouped["review_status"], "findings");
    assert_eq!(grouped["ungrouped"], json!([]));
    assert_eq!(
        repo.cli(
            1,
            &[
                "group", "--run", run, "--member", &member, "--member", &member, "--format", "json"
            ]
        )["kind"],
        "error"
    );
    let following = (0..4)
        .map(|_| repo.review(2, &stub, &[]))
        .collect::<Vec<_>>();
    let mut args = vec!["rounds", "--run", run, "--format", "json"];
    for row in &following[..3] {
        args.extend(["--run", row["run_id"].as_str().unwrap()]);
    }
    let rounds = repo.cli(0, &args);
    assert_eq!(rounds["followups_remaining"], 0);
    assert_eq!(rounds["stop_for_operator"], true);
    assert_eq!(rounds["comparisons"].as_array().unwrap().len(), 3);
    args.extend(["--run", following[3]["run_id"].as_str().unwrap()]);
    assert_eq!(repo.cli(1, &args)["kind"], "error");
    let captured = repo.cli(
        0,
        &[
            "debug",
            "capture",
            "--run",
            run,
            "--ttl-seconds",
            "3600",
            "--format",
            "json",
        ],
    );
    assert!(
        !captured
            .to_string()
            .contains("Preview uses the live delivery mode")
    );
    let debug_id = captured["entry"]["id"].as_str().unwrap();
    let path = repo
        .root()
        .join(".git/revkit/debug")
        .join(format!("{debug_id}.json"));
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
    assert_eq!(
        repo.cli(0, &["debug", "show", "--format", "json"])["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["created_at"] = json!(1);
    record["expires_at"] = json!(2);
    fs::write(&path, record.to_string()).unwrap();
    let (first_prune, second_prune) = std::thread::scope(|scope| {
        let first = scope.spawn(|| repo.cli(0, &["debug", "show", "--format", "json"]));
        let second = scope.spawn(|| repo.cli(0, &["debug", "show", "--format", "json"]));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_eq!(
        first_prune["expired_removed"].as_u64().unwrap()
            + second_prune["expired_removed"].as_u64().unwrap(),
        1
    );
    assert_eq!(first_prune["entries"], json!([]));
    assert_eq!(second_prune["entries"], json!([]));
    assert!(!path.exists());
    assert_eq!(
        repo.cli(0, &["findings", "--run", run, "--format", "json"])["findings"],
        first["findings"]
    );
}

#[test]
fn concurrent_debug_captures_preserve_the_store_limit() {
    let repo = Repo::new();
    repo.write("file.py", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.py", "after\n");
    repo.checkpoint("head");
    let report = repo.review(0, &repo.stub(verdicts(&[clean("file.py")]), true), &[]);
    let run = report["run_id"].as_str().unwrap();
    let args = [
        "debug",
        "capture",
        "--run",
        run,
        "--ttl-seconds",
        "3600",
        "--format",
        "json",
    ];
    let first = repo.cli(0, &args);
    let id = first["entry"]["id"].as_str().unwrap();
    let dir = repo.root().join(".git/revkit/debug");
    let original = dir.join(format!("{id}.json"));
    for i in 0..998 {
        fs::copy(&original, dir.join(format!("debug-{i:016}.json"))).unwrap();
    }
    let capture = || {
        isolated_command(env!("CARGO_BIN_EXE_revkit"))
            .args(args)
            .current_dir(repo.root())
            .env("HOME", repo.root().join(".git"))
            .output()
            .unwrap()
    };
    let (left, right) = std::thread::scope(|scope| {
        let left = scope.spawn(capture);
        let right = scope.spawn(capture);
        (left.join().unwrap(), right.join().unwrap())
    });
    let mut codes = [left.status.code().unwrap(), right.status.code().unwrap()];
    codes.sort_unstable();
    assert_eq!(codes, [0, 1]);
    let rejected = if left.status.success() { right } else { left };
    assert!(String::from_utf8_lossy(&rejected.stdout).contains("Local record store is full"));
    let remaining = repo.cli(0, &["debug", "show", "--format", "json"]);
    assert_eq!(remaining["entries"].as_array().unwrap().len(), 1000);
}

#[test]
fn runtime_profiles_resolve_explicit_repository_global_without_implicit_launch() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let runner = repo.stub(verdicts(&[clean("file.txt")]), true);
    let plan = || repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    let review = |code, extra: &[&str]| {
        let mut args = vec![
            "review",
            "--base",
            "main",
            "--trusted-local",
            "--format",
            "json",
        ];
        args.extend(extra);
        repo.cli(code, &args)
    };
    let unconfigured = plan();
    assert!(unconfigured["runtime"]["selected"].is_null());
    assert!(
        unconfigured["runtime"]["starter"]
            .as_str()
            .unwrap()
            .contains("use_default_model = true")
    );
    assert_eq!(repo.cli(6, &["doctor", "--format", "json"])["ready"], false);
    assert_eq!(review(6, &[])["kind"], "review_unconfigured");
    assert!(!repo.root().join(".git/revkit").exists());
    assert!(!repo.root().join(".git/.revkit/settings.toml").exists());

    let profile_config = format!(
        "[runtime]\ndefault='global'\n[profiles.global]\nadapter='omp'\nexecutable={:?}\nmodel='fixture/model'\n[profiles.repo]\nadapter='omp'\nexecutable='omp'\nuse_default_model=true\n",
        runner.to_str().unwrap()
    );
    repo.write(".git/.revkit/settings.toml", &profile_config);
    assert_eq!(plan()["runtime"]["selected"]["source"], "global_profile");
    let result = review(0, &[]);
    assert_eq!(result["runtime"]["profile"], "global");
    assert_eq!(result["runtime"]["requested_model"], "fixture/model");
    assert_eq!(result["model"], "scripted-model");

    repo.write(".revkit/settings.toml", "[runtime]\nprofile='repo'\n");
    assert_eq!(plan()["runtime"]["selected"]["profile"], "repo");
    assert!(plan()["runtime"]["selected"]["model"].is_null());
    let selected = review(0, &["--profile", "global"]);
    assert_eq!(selected["runtime"]["source"], "cli_profile");
    let explicit = review(
        0,
        &[
            "--harness",
            runner.to_str().unwrap(),
            "--model",
            "fixture/model",
        ],
    );
    assert_eq!(explicit["runtime"]["source"], "cli");
    assert!(explicit["runtime"]["profile"].is_null());
    let first = result["run_id"].as_str().unwrap();
    let second = selected["run_id"].as_str().unwrap();
    let inspect = |code, second: &str, requirements: &str| {
        repo.cli(
            code,
            &[
                "panel",
                "--first",
                first,
                "--second",
                second,
                "--requirements",
                requirements,
                "--format",
                "json",
            ],
        )
    };
    let panel = inspect(0, second, "");
    assert_eq!(panel["independence"], "unverified");
    assert!(panel["combined_verdict"].is_null());
    assert_eq!(panel["lanes"][0]["run_id"], first);
    assert_eq!(panel["lanes"][1]["runtime"]["source"], "cli_profile");
    assert_eq!(panel["lanes"][1]["model"], "scripted-model");
    assert_eq!(inspect(1, first, "")["kind"], "error");
    assert_eq!(
        inspect(1, second, "different operator requirements")["kind"],
        "error"
    );
    repo.write("file.txt", "changed again\n");
    // Commit only the source file so repository settings remain local.
    repo.git(&["add", "file.txt"]);
    repo.git(&["commit", "-qm", "second head"]);
    let later = review(0, &["--profile", "global"]);
    assert_eq!(
        inspect(1, later["run_id"].as_str().unwrap(), "")["kind"],
        "error"
    );
    assert_eq!(review(1, &["--profile", "missing"])["kind"], "error");

    repo.write(".revkit/settings.toml", "[runtime]\nprofile='missing'\n");
    assert_eq!(
        repo.cli(1, &["plan", "--base", "main", "--format", "json"])["kind"],
        "error"
    );
    repo.write(
        ".revkit/settings.toml",
        "[profiles.bad]\nadapter='omp'\nexecutable='bad'\nuse_default_model=true\n",
    );
    assert_eq!(review(1, &[])["kind"], "error");
    repo.write(
        ".revkit/settings.toml",
        "[runtime]\nprofile='repo'\nmodel='unexpected'\n",
    );
    assert_eq!(review(1, &["--profile", "global"])["kind"], "error");
    repo.write(".revkit/settings.toml", "[metrics]\nenabled=false\n");
    repo.write(
        ".git/.revkit/settings.toml",
        "[profiles.bad]\nadapter='omp'\nexecutable='omp'\n",
    );
    assert_eq!(review(1, &[])["kind"], "error");
}

#[test]
fn home_directory_worktree_uses_global_runtime_settings_once() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let runner = repo.stub(verdicts(&[clean("file.txt")]), true);
    repo.write(
        ".revkit/settings.toml",
        &format!("[runtime]\ndefault='local'\n[profiles.local]\nadapter='omp'\nexecutable={:?}\nmodel='fixture/model'\n[metrics]\nenabled=false\n", runner.to_str().unwrap()),
    );
    let home_alias = repo.root().join(".git/home-alias");
    symlink(repo.root(), &home_alias).unwrap();
    let run = |home: &Path, args: &[&str]| {
        let output = isolated_command(env!("CARGO_BIN_EXE_revkit"))
            .current_dir(repo.root())
            .env("HOME", home)
            .args(args)
            .args(["--format", "json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    for home in [repo.root(), home_alias.as_path()] {
        let plan = run(home, &["plan", "--base", "main"]);
        assert_eq!(plan["runtime"]["selected"]["source"], "global_profile");
        assert_eq!(run(home, &["doctor"])["ready"], true);
        assert_eq!(
            run(home, &["review", "--base", "main", "--trusted-local"])["status"],
            "clean"
        );
    }
    assert!(!repo.root().join(".revkit/metrics").exists());
}

#[test]
fn native_result_inspection_validates_pinned_anchors_without_saving_reviews() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.checkpoint("head");
    let plan = repo.cli(
        0,
        &[
            "plan",
            "--base",
            "main",
            "--requirements",
            "Preserve label semantics",
            "--format",
            "json",
        ],
    );
    repo.write(".git/plan.json", &plan.to_string());
    let completion = verdicts(&[finding("file.txt", "a2")]);
    let claude = |completion: &Value| json!({"type":"result","subtype":"success","is_error":false,"result":completion.to_string(),"session_id":"not-retained"});
    let codex = |completion: &Value| {
        [
        json!({"type":"thread.started","thread_id":"not-retained"}),
        json!({"type":"turn.started"}),
        json!({"type":"item.completed","item":{"id":"a","type":"agent_message","text":completion.to_string()}}),
        json!({"type":"turn.completed","usage":{"input_tokens":200,"output_tokens":10}})
        ].map(|value| value.to_string()).join("\n")
    };
    let agy = |completion: &Value| {
        let id = "not-retained";
        let response = format!("{completion}\n");
        let (first, last) = response.split_at(1);
        [
            json!({"event":"init","conversation_id":id,"init":{"model":"synthetic-selector"}}),
            json!({"event":"step_update","step_update":{"conversation_id":id,"step_index":0,"step_type":"user_input","state":"DONE"}}),
            json!({"event":"step_update","step_update":{"conversation_id":id,"step_index":1,"step_type":"agent_response","state":"ACTIVE","text_delta":first}}),
            json!({"event":"step_update","step_update":{"conversation_id":id,"step_index":1,"step_type":"agent_response","state":"DONE","text_delta":last}}),
            json!({"event":"result","result":{"conversation_id":id,"status":"SUCCESS","response":response,"num_turns":1}}),
        ]
    };
    let encode = |stream: &[Value]| {
        stream
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let inspect = |code, adapter: &str, requirements: &str| {
        repo.cli(
            code,
            &[
                "inspect-result",
                "--adapter",
                adapter,
                "--base",
                "main",
                "--requirements",
                requirements,
                "--plan-file",
                ".git/plan.json",
                "--result-file",
                ".git/export",
                "--format",
                "json",
            ],
        )
    };
    for (adapter, raw, format) in [
        (
            "claude-code",
            claude(&completion).to_string(),
            "claude_code_json_result",
        ),
        ("codex", codex(&completion), "codex_jsonl_turn"),
        ("antigravity", completion.to_string(), "manual_final_json"),
        (
            "antigravity",
            encode(&agy(&completion)),
            "antigravity_jsonl_turn",
        ),
    ] {
        repo.write(".git/export", &raw);
        let inspected = inspect(0, adapter, "Preserve label semantics");
        assert_eq!(inspected["kind"], "offline_result_inspection");
        assert_eq!(inspected["source_format"], format);
        assert_eq!(inspected["input_binding"], plan["input_binding"]);
        assert_eq!(inspected["validation_complete"], true);
        assert_eq!(inspected["authenticates_execution"], false);
        assert_eq!(inspected["changes_review_verdict"], false);
        assert_eq!(inspected["coverage"]["file.txt"], "settled_with_findings");
        assert_eq!(inspected["findings"][0]["excerpt"], "after");
        assert_eq!(
            inspected["findings"][0]["commit"],
            plan["comparison"]["head"]
        );
        assert!(!inspected.to_string().contains("not-retained"));
        assert!(inspected.get("run_id").is_none());
    }
    let mut preview = plan.clone();
    preview["repository_context_preview"] = json!({
        "tree": repo.git(&["rev-parse", "HEAD^{tree}"]),
        "paths": (0..18_000).map(|i| format!("{i:05}{}.txt", "x".repeat(231))).collect::<Vec<_>>(),
        "omitted_files": 0,
    });
    repo.write(".git/export", &claude(&completion).to_string());
    repo.write(".git/plan.json", &preview.to_string());
    let inspected = inspect(0, "claude-code", "Preserve label semantics");
    assert_eq!(inspected["input_binding"], plan["input_binding"]);
    assert_eq!(inspected["coverage"]["file.txt"], "settled_with_findings");
    repo.write(".git/plan.json", &plan.to_string());

    let mut fenced = claude(&completion);
    fenced["result"] = json!(format!("```json\n{completion}\n```"));
    repo.write(".git/export", &fenced.to_string());
    let inspected = inspect(0, "claude-code", "Preserve label semantics");
    assert_eq!(inspected["coverage"]["file.txt"], "settled_with_findings");
    assert_eq!(inspected["authenticates_execution"], false);
    assert_eq!(inspected["changes_review_verdict"], false);
    repo.write(".git/export", &format!("```json\n{completion}\n```"));
    assert_eq!(
        inspect(3, "antigravity", "Preserve label semantics")["coverage"]["file.txt"],
        "unsettled"
    );
    let mut invalid_fenced = claude(&verdicts(&[finding("file.txt", "a999")]));
    invalid_fenced["result"] = json!(format!(
        "```json\n{}\n```",
        invalid_fenced["result"].as_str().unwrap()
    ));
    repo.write(".git/export", &invalid_fenced.to_string());
    let invalid = inspect(3, "claude-code", "Preserve label semantics");
    assert_eq!(invalid["coverage"]["file.txt"], "unsettled");
    assert_eq!(invalid["findings"], json!([]));
    let invalid_anchor = verdicts(&[finding("file.txt", "a999")]);
    repo.write(".git/export", &claude(&invalid_anchor).to_string());
    let invalid = inspect(3, "claude-code", "Preserve label semantics");
    assert_eq!(invalid["validation_complete"], false);
    assert_eq!(invalid["coverage"]["file.txt"], "unsettled");
    assert_eq!(invalid["findings"], json!([]));
    repo.write(".git/export", &verdicts(&[]).to_string());
    assert_eq!(
        inspect(3, "antigravity", "Preserve label semantics")["coverage"]["file.txt"],
        "unsettled"
    );
    repo.write(
        ".git/export",
        &json!({"type":"result","subtype":"error","is_error":true,"result":"not-retained"})
            .to_string(),
    );
    assert_eq!(
        inspect(1, "claude-code", "Preserve label semantics")["kind"],
        "error"
    );
    let agy_events = agy(&completion);
    let mut checkpointed = agy_events.to_vec();
    checkpointed[2]["step_update"]["text_delta"] = json!(format!("{completion}\n"));
    checkpointed[3]["step_update"]
        .as_object_mut()
        .unwrap()
        .remove("text_delta");
    checkpointed[4]["result"]["error"] = Value::Null;
    checkpointed.insert(
        4,
        json!({"event":"step_update","step_update":{
            "conversation_id":"not-retained","step_index":2,"step_type":"checkpoint","state":"DONE"
        }}),
    );
    repo.write(".git/export", &encode(&checkpointed));
    assert_eq!(
        inspect(0, "antigravity", "Preserve label semantics")["coverage"]["file.txt"],
        "settled_with_findings"
    );
    let mut failed = agy_events.clone();
    failed[4]["result"]["status"] = json!("ERROR");
    failed[4]["result"]["error"] = json!("private provider error");
    let mut finished_abnormally = agy_events.clone();
    finished_abnormally[4]["result"]["finished_reason"] = json!("MAX_TOKENS");
    let mut tool_metadata = agy_events.clone();
    tool_metadata[3]["step_update"]["tool_name"] = json!("read_file");
    let mut conflicting = agy_events.clone();
    conflicting[4]["result"]["response"] = json!(verdicts(&[clean("file.txt")]).to_string());
    let mut foreign = agy_events.clone();
    foreign[3]["step_update"]["conversation_id"] = json!("foreign");
    let tool = json!({"event":"step_update","step_update":{
        "conversation_id":"not-retained","step_index":2,"step_type":"tool","state":"ERROR",
        "tool_name":"read_file","tool_info":{"error":{"type":"TOOL_ERROR","message":"private provider error"}}
    }});
    let mut refused = agy_events.to_vec();
    refused.insert(3, tool);
    let mut repeated = agy_events.to_vec();
    repeated.push(agy_events[4].clone());
    for rejected in [
        encode(&failed),
        encode(&finished_abnormally),
        encode(&tool_metadata),
        encode(&conflicting),
        encode(&foreign),
        encode(&refused),
        encode(&repeated),
        encode(&agy_events[..4]),
    ] {
        repo.write(".git/export", &rejected);
        let result = inspect(1, "antigravity", "Preserve label semantics");
        assert_eq!(result["kind"], "error");
        assert!(!result.to_string().contains("private provider error"));
    }
    repo.write(
        ".git/export",
        &encode(&agy(&verdicts(&[clean("file.txt")]))),
    );
    assert_eq!(
        inspect(0, "antigravity", "Preserve label semantics")["coverage"]["file.txt"],
        "settled_no_findings"
    );
    repo.write(".git/export", &encode(&agy(&verdicts(&[]))));
    assert_eq!(
        inspect(3, "antigravity", "Preserve label semantics")["coverage"]["file.txt"],
        "unsettled"
    );
    let events = codex(&completion);
    let warning = json!({"type":"item.completed","item":{
        "id":"item_0","type":"error",
        "message":"Model metadata for `gpt-5.4` not found. Defaulting to fallback metadata; this can degrade performance and cause issues."
    }});
    let with_warning = |completion: &Value| {
        let events = codex(completion);
        let (thread, turn) = events.split_once('\n').unwrap();
        format!("{thread}\n{warning}\n{turn}")
    };
    repo.write(".git/export", &with_warning(&completion));
    let inspected = inspect(0, "codex", "Preserve label semantics");
    assert_eq!(inspected["coverage"]["file.txt"], "settled_with_findings");
    assert_eq!(inspected["authenticates_execution"], false);
    repo.write(".git/export", &with_warning(&verdicts(&[])));
    assert_eq!(
        inspect(3, "codex", "Preserve label semantics")["coverage"]["file.txt"],
        "unsettled"
    );
    let (thread, turn) = events.split_once('\n').unwrap();
    let (start, rest) = turn.split_once('\n').unwrap();
    let mut other_error = warning.clone();
    other_error["item"]["message"] = json!("private provider error");
    for refused in [
        format!("{thread}\n{other_error}\n{turn}"),
        format!("{thread}\n{warning}\n{warning}\n{turn}"),
        format!("{thread}\n{start}\n{warning}\n{rest}"),
    ] {
        repo.write(".git/export", &refused);
        let result = inspect(1, "codex", "Preserve label semantics");
        assert_eq!(result["kind"], "error");
        assert!(!result.to_string().contains("private provider error"));
    }
    let truncated = events.rsplit_once('\n').unwrap().0;
    repo.write(".git/export", truncated);
    assert_eq!(
        inspect(1, "codex", "Preserve label semantics")["kind"],
        "error"
    );
    repo.write(
        ".git/export",
        &format!("{events}\n{}", json!({"type":"turn.started"})),
    );
    assert_eq!(
        inspect(1, "codex", "Preserve label semantics")["kind"],
        "error"
    );
    repo.write(".git/export", &completion.to_string());
    assert_eq!(
        inspect(1, "antigravity", "Different requirements")["kind"],
        "error"
    );
    repo.write("file.txt", "new head\n");
    repo.git(&["add", "file.txt"]);
    repo.git(&["commit", "-qm", "new head"]);
    assert_eq!(
        inspect(1, "antigravity", "Preserve label semantics")["kind"],
        "error"
    );
    assert!(!repo.root().join(".git/revkit").exists());
    assert!(!repo.root().join(".git/.revkit/metrics").exists());
}

#[test]
fn change_summary_counts_large_committed_comparisons_without_disclosing_paths() {
    let repo = Repo::new();
    repo.write("old\tname.txt", "old\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("old\tname.txt", "new\nextra\n");
    for n in 0..30 {
        repo.write(&format!("entry-{n}.txt"), "new\n");
    }
    fs::write(repo.root().join("binary.dat"), [0, 1, 2]).unwrap();
    let head = repo.checkpoint("head");
    repo.write("dirty.txt", "not committed\n");
    repo.write(".gitattributes", "*.txt -diff\n");
    let summary = repo.cli(
        0,
        &[
            "change-summary",
            "--base",
            &base,
            "--head",
            &head,
            "--format",
            "json",
        ],
    );
    assert_eq!(summary["kind"], "committed_change_summary");
    assert_eq!(summary["schema_version"], 1);
    assert_eq!(
        summary["comparison"],
        json!({"requested_base":base,"base":base,"head":head})
    );
    assert_eq!(summary["changed_entries"], 32);
    assert_eq!(summary["text_entries"], 31);
    assert_eq!(summary["binary_entries"], 1);
    assert_eq!(summary["added_lines"], 32);
    assert_eq!(summary["removed_lines"], 1);
    assert_eq!(summary["review_scope"], "not_evaluated");
    assert_eq!(summary["produces_review_verdict"], false);
    assert!(!summary.to_string().contains("entry-"));
    assert!(!summary.to_string().contains("old"));
    let root = repo.cli(
        0,
        &["change-summary", "--commit", &base, "--format", "json"],
    );
    assert_eq!(root["changed_entries"], 1);
    assert_eq!(root["added_lines"], 1);
    let empty = repo.cli(
        0,
        &[
            "change-summary",
            "--base",
            &head,
            "--head",
            &head,
            "--format",
            "json",
        ],
    );
    assert_eq!(empty["changed_entries"], 0);
    assert_eq!(empty["added_lines"], 0);
    let invalid = repo.cli(
        1,
        &[
            "change-summary",
            "--commit",
            "missing-commit",
            "--format",
            "json",
        ],
    );
    assert_eq!(invalid["kind"], "error");
    assert!(
        invalid["error"]["message"]
            .as_str()
            .unwrap()
            .contains("verify the intended commit refs with git rev-parse")
    );
    assert!(!repo.root().join(".git/revkit").exists());
}

#[test]
fn worktree_summary_counts_operator_metadata_without_following_paths_or_writing() {
    let repo = Repo::new();
    repo.write("modified.txt", "old\n");
    repo.checkpoint("base");
    repo.write("modified.txt", "staged\n");
    repo.git(&["add", "modified.txt"]);
    repo.write("modified.txt", "unstaged\n");
    repo.write("untracked.txt", "untracked\n");
    repo.write("staged.txt", "new\n");
    repo.git(&["add", "staged.txt"]);
    let metadata = isolated_command("git")
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ])
        .current_dir(repo.root())
        .output()
        .unwrap();
    assert!(metadata.status.success());
    let path = repo.root().join(".git/status.bin");
    fs::write(&path, &metadata.stdout).unwrap();
    let summary = repo.cli(
        0,
        &[
            "worktree-summary",
            "--file",
            ".git/status.bin",
            "--format",
            "json",
        ],
    );
    assert_eq!(summary["kind"], "worktree_change_summary");
    assert_eq!(summary["schema_version"], 1);
    assert_eq!(summary["source"], "operator_supplied_porcelain_v1");
    assert_eq!(summary["produces_review_verdict"], false);
    assert_eq!(summary["entries"], 3);
    assert_eq!(summary["staged"], 2);
    assert_eq!(summary["unstaged"], 1);
    assert_eq!(summary["staged_and_unstaged"], 1);
    assert_eq!(summary["untracked"], 1);
    assert_eq!(summary["conflicted"], 0);
    assert_eq!(summary["authenticates_current_worktree"], false);
    assert!(!summary.to_string().contains(".txt"));
    assert_eq!(fs::read(&path).unwrap(), metadata.stdout);
    fs::write(&path, b"UU conflict\0?? name\nwith\ttabs\0").unwrap();
    let conflict = repo.cli(
        0,
        &[
            "worktree-summary",
            "--file",
            ".git/status.bin",
            "--format",
            "json",
        ],
    );
    assert_eq!(conflict["conflicted"], 1);
    assert_eq!(conflict["untracked"], 1);
    assert_eq!(conflict["staged"], 0);
    fs::write(&path, b"R  renamed\0original\0").unwrap();
    let error = repo.cli(
        1,
        &[
            "worktree-summary",
            "--file",
            ".git/status.bin",
            "--format",
            "json",
        ],
    );
    assert_eq!(error["kind"], "error");
    fs::write(&path, b"?? truncated").unwrap();
    let error = repo.cli(
        1,
        &[
            "worktree-summary",
            "--file",
            ".git/status.bin",
            "--format",
            "json",
        ],
    );
    assert_eq!(error["kind"], "error");
    assert!(!repo.root().join(".git/revkit").exists());
}

fn unit_command(repo: &Repo, code: i32, command: &str, target: &[&str], extra: &[&str]) -> Value {
    let args = [&[command, "--format", "json"][..], target, extra].concat();
    repo.cli(code, &args)
}

#[test]
fn unit_review_records_single_attempt_and_inspects_independent_scope() {
    let repo = Repo::new();
    let check_marker = repo.root().join(".git/unit-check");
    repo.write(
        ".revkit/config.toml",
        &format!(
            "version=1\n[checks]\nfixture={}\n",
            json!(format!("touch {}; exit 99", shell_quote(&check_marker)))
        ),
    );
    repo.git(&["add", "-f", ".revkit/config.toml"]);
    repo.write("display.py", "label = 'original'\n");
    let earlier = repo.checkpoint("earlier");
    repo.write("display.py", "label = 'before'\n");
    repo.write("other.py", "label = 'other'\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("display.py", "label = 'after'\n");
    repo.write("other.py", "label = 'other after'\n");
    let head = repo.checkpoint("head");
    let target = ["--base", &base, "--head", &head, "--path", "display.py"];
    let plan = unit_command(&repo, 0, "unit-plan", &target, &[]);
    assert_eq!(plan["checks"].as_array().unwrap().len(), 1);
    let digest = plan["unit_sha256"].as_str().unwrap();
    let other_plan = unit_command(
        &repo,
        0,
        "unit-plan",
        &["--base", &base, "--head", &head, "--path", "other.py"],
        &[],
    );
    let marker = repo.root().join(".git/unit-launches");
    let whole = repo.stub(verdicts(&[clean("display.py"), clean("other.py")]), true);
    let _ = repo.review(5, &whole, &[]);
    let latest = fs::read(repo.root().join(".git/revkit/latest")).unwrap();
    let receipt = repo.cli_stdout(0, &["receipt", "export"]);
    repo.write("other.py", "label = 'later'\n");
    let later = repo.checkpoint("later");
    let cases = [
        (
            0,
            verdicts(&[clean("display.py")]),
            true,
            "fixture",
            "settled_no_findings",
        ),
        (
            2,
            verdicts(&[finding("display.py", "a1")]),
            true,
            "fixture",
            "settled_with_findings",
        ),
        (
            3,
            verdicts(&[finding("display.py", "a1")]),
            false,
            "fixture",
            "incomplete",
        ),
        (
            3,
            verdicts(&[clean("display.py"), clean("other.py")]),
            true,
            "fixture",
            "incomplete",
        ),
        (
            3,
            verdicts(&[finding("display.py", "a9999")]),
            true,
            "fixture",
            "incomplete",
        ),
        (
            3,
            verdicts(&[clean("display.py")]),
            true,
            "unexpected",
            "incomplete",
        ),
    ];
    for (index, (code, completion, terminal, provider, status)) in cases.into_iter().enumerate() {
        let event = json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop",
            "provider":provider,"model":"model","content":[{"type":"text","text":completion.to_string()}]}});
        let stub = repo.runner("unit-fixture", &format!(
            "printf 'launch\\n' >> {}\ncat <<'EVENTS'\n{event}\n{{\"type\":\"agent_end\",\"isTerminal\":{terminal},\"yielded\":true}}\nEVENTS",
            shell_quote(&marker)
        ));
        let extra = [
            "--unit-sha256",
            digest,
            "--trusted-local",
            "--harness",
            stub.to_str().unwrap(),
            "--model",
            "fixture/model",
        ];
        if index == 0 {
            let mut mismatch = extra;
            mismatch[1] = other_plan["unit_sha256"].as_str().unwrap();
            unit_command(&repo, 1, "unit-review", &target, &mismatch);
            unit_command(
                &repo,
                1,
                "unit-review",
                &target,
                &[
                    "--unit-sha256",
                    digest,
                    "--harness",
                    stub.to_str().unwrap(),
                    "--model",
                    "fixture/model",
                ],
            );
            unit_command(
                &repo,
                1,
                "unit-review",
                &target,
                &[
                    "--unit-sha256",
                    digest,
                    "--trusted-local",
                    "--harness",
                    stub.to_str().unwrap(),
                ],
            );
            assert!(!marker.exists());
        }
        let result = unit_command(&repo, code, "unit-review", &target, &extra);
        assert_eq!(result["status"], status);
        assert_eq!(result["scope"]["unit_sha256"], digest);
        assert_eq!(
            result["scope"]["unassigned_selected_paths"],
            json!(["other.py"])
        );
        assert_eq!(
            result["scope"]["full_input_binding"],
            plan["full_input_binding"]
        );
        assert_eq!(result["checks_run"], false);
        assert!(!check_marker.exists());
        assert_eq!(result["whole_comparison_verdict"], false);
        assert_eq!(result["usage"], Value::Null);
        let id = result["run_id"].as_str().unwrap();
        assert!(id.starts_with("unit-run-"));
        let record = repo.root().join(format!(".git/revkit/unit-runs/{id}.json"));
        assert_eq!(
            fs::metadata(&record).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let inspected = unit_command(&repo, code, "unit-result", &target, &["--run", id]);
        assert_eq!(inspected["consistency"], "current");
        assert_eq!(inspected["authenticated"], false);
        assert_eq!(inspected["result"], result);
        assert_eq!(
            fs::read_to_string(&marker).unwrap().lines().count(),
            index + 1
        );
        if code == 2 {
            assert_eq!(result["evidence"]["findings"][0]["path"], "display.py");
            assert_eq!(
                result["evidence"]["coverage"]["display.py"],
                "settled_with_findings"
            );
            for changed in [
                vec!["--base", &earlier, "--head", &head, "--path", "display.py"],
                vec!["--base", &base, "--head", &later, "--path", "display.py"],
                vec!["--base", &base, "--head", &head, "--path", "other.py"],
                vec![
                    "--base",
                    &base,
                    "--head",
                    &head,
                    "--path",
                    "display.py",
                    "--requirements",
                    "changed",
                ],
            ] {
                let stale = unit_command(&repo, 4, "unit-result", &changed, &["--run", id]);
                assert_eq!(stale["consistency"], "stale");
                assert!(stale["result"].is_null());
            }
            let mut altered = result.clone();
            altered["evidence"]["findings"][0]["line"] = json!(9999);
            fs::write(&record, altered.to_string()).unwrap();
            assert_eq!(
                unit_command(&repo, 4, "unit-result", &target, &["--run", id])["consistency"],
                "stale"
            );
            fs::write(&record, result.to_string()).unwrap();
            repo.write(".git/unit-result.json", &result.to_string());
            assert_eq!(
                repo.cli(
                    4,
                    &[
                        "verify",
                        "--base",
                        &base,
                        "--head",
                        &head,
                        "--receipt",
                        ".git/unit-result.json",
                        "--format",
                        "json"
                    ]
                )["status"],
                "stale"
            );
        }
    }
    let missing = repo.root().join("missing-unit-fixture");
    let unavailable = unit_command(
        &repo,
        6,
        "unit-review",
        &target,
        &[
            "--unit-sha256",
            digest,
            "--trusted-local",
            "--harness",
            missing.to_str().unwrap(),
            "--model",
            "fixture/model",
        ],
    );
    assert_eq!(unavailable["status"], "unavailable");
    assert_eq!(unavailable["evidence"]["findings"], json!([]));
    assert_eq!(unavailable["evidence"]["leads"], json!([]));
    assert_eq!(
        unit_command(
            &repo,
            6,
            "unit-result",
            &target,
            &["--run", unavailable["run_id"].as_str().unwrap()]
        )["consistency"],
        "current"
    );
    let timeout = repo.runner(
        "unit-timeout",
        &format!(
            "printf 'launch\\n' >> {}\nexec sleep 5",
            shell_quote(&marker)
        ),
    );
    let timed = unit_command(
        &repo,
        3,
        "unit-review",
        &target,
        &[
            "--unit-sha256",
            digest,
            "--trusted-local",
            "--harness",
            timeout.to_str().unwrap(),
            "--model",
            "fixture/model",
            "--timeout-seconds",
            "1",
        ],
    );
    assert_eq!(timed["evidence"]["coverage"]["display.py"], "unsettled");
    assert_eq!(timed["timeout_seconds"], 1);
    assert_eq!(
        unit_command(
            &repo,
            3,
            "unit-result",
            &target,
            &["--run", timed["run_id"].as_str().unwrap()]
        )["consistency"],
        "current"
    );
    assert_eq!(
        fs::read(repo.root().join(".git/revkit/latest")).unwrap(),
        latest
    );
    assert_eq!(repo.cli_stdout(0, &["receipt", "export"]), receipt);
    assert_eq!(fs::read_to_string(&marker).unwrap().lines().count(), 7);
}

#[test]
fn unit_review_refuses_checks_only_and_over_limit_without_launch() {
    let repo = Repo::new();
    repo.write(".revkit/config.toml", "version=1\n[checks]\na='exit 99'\n");
    repo.git(&["add", "-f", ".revkit/config.toml"]);
    repo.write("label.txt", "before\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("label.txt", "after\n");
    let head = repo.checkpoint("checks only");
    let marker = repo.root().join(".git/refused-launch");
    let stub = repo.runner(
        "must-not-launch",
        &format!("touch {}", shell_quote(&marker)),
    );
    let refused = |base: &str, head: &str, path: &str, expected: &str| {
        let target = ["--base", base, "--head", head, "--path", path];
        let plan = unit_command(&repo, 0, "unit-plan", &target, &[]);
        assert_eq!(plan["admission"]["status"], expected);
        unit_command(
            &repo,
            1,
            "unit-review",
            &target,
            &[
                "--unit-sha256",
                plan["unit_sha256"].as_str().unwrap(),
                "--trusted-local",
                "--harness",
                stub.to_str().unwrap(),
                "--model",
                "fixture/model",
            ],
        );
    };
    refused(&base, &head, "label.txt", "checks_only");
    repo.write("display.py", &"label = 'ordinary text'\n".repeat(1600));
    let large = repo.checkpoint("large text");
    refused(&head, &large, "display.py", "over_limit");
    assert!(!marker.exists());
    assert!(!repo.root().join(".git/revkit/unit-runs").exists());
}

#[test]
fn unit_coverage_reconciles_only_current_explicit_records() {
    let repo = Repo::new();
    for path in ["a.py", "b.py", "c.py", "d.py", "e.py", "f.py"] {
        repo.write(path, "label = 'before'\n");
    }
    let base = repo.checkpoint("base");
    for path in ["a.py", "b.py", "c.py", "d.py", "e.py", "f.py"] {
        repo.write(path, "label = 'after'\n");
    }
    let head = repo.checkpoint("head");
    let target = ["--base", &base, "--head", &head];
    let marker = repo.root().join(".git/unit-coverage-launches");
    let invoke = |paths: &[&str], rows: &[Value], terminal: bool, code: i32, requirements: &str| {
        let mut args = target.to_vec();
        for path in paths {
            args.extend(["--path", path]);
        }
        args.extend(["--requirements", requirements]);
        let plan = unit_command(&repo, 0, "unit-plan", &args, &[]);
        let event = json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop",
            "provider":"fixture","model":"model","usage":{"input":17},"content":[{"type":"text","text":verdicts(rows).to_string()}]}});
        let stub = repo.runner("coverage-fixture", &format!(
            "printf 'launch\\n' >> {}\ncat <<'EVENTS'\n{event}\n{{\"type\":\"agent_end\",\"isTerminal\":{terminal},\"yielded\":true}}\nEVENTS",
            shell_quote(&marker)
        ));
        let missing = repo.root().join("missing-reviewer");
        let harness = if code == 6 { &missing } else { &stub };
        unit_command(
            &repo,
            code,
            "unit-review",
            &args,
            &[
                "--unit-sha256",
                plan["unit_sha256"].as_str().unwrap(),
                "--trusted-local",
                "--harness",
                harness.to_str().unwrap(),
                "--model",
                "fixture/model",
            ],
        )
    };
    let first = invoke(
        &["a.py", "b.py"],
        &[clean("a.py"), clean("b.py")],
        true,
        0,
        "",
    );
    let second = invoke(
        &["b.py", "c.py"],
        &[clean("b.py"), clean("c.py")],
        true,
        0,
        "",
    );
    let conflict = invoke(&["b.py"], &[finding("b.py", "a1")], true, 2, "");
    let incomplete = invoke(&["d.py"], &[finding("d.py", "a1")], false, 3, "");
    let unavailable = invoke(&["e.py"], &[], false, 6, "");
    let stale = invoke(
        &["f.py"],
        &[clean("f.py")],
        true,
        0,
        "different requirements",
    );
    let partial_conflict = invoke(&["c.py"], &[finding("c.py", "a1")], false, 3, "");
    let disjoint = invoke(&["c.py"], &[clean("c.py")], true, 0, "");
    let records = [
        &first,
        &second,
        &conflict,
        &incomplete,
        &unavailable,
        &stale,
        &partial_conflict,
    ];
    let ids: Vec<_> = records
        .iter()
        .map(|r| r["run_id"].as_str().unwrap())
        .collect();
    let missing = "unit-run-0000000000000000";
    let invalid = "unit-run-0000000000000001";
    let malformed = "unit-run-0000000000000002";
    let store = repo.root().join(".git/revkit/unit-runs");
    let mut tampered = first.clone();
    tampered["run_id"] = json!(invalid);
    tampered["evidence"]["coverage"]["a.py"] = json!("invented_status");
    fs::write(
        store.join(format!("{invalid}.json")),
        serde_json::to_vec(&tampered).unwrap(),
    )
    .unwrap();
    fs::write(store.join(format!("{malformed}.json")), b"not json").unwrap();
    let snapshot = || {
        let mut entries: Vec<_> = fs::read_dir(&store)
            .unwrap()
            .map(|e| {
                let path = e.unwrap().path();
                (path.clone(), fs::read(path).unwrap())
            })
            .collect();
        entries.sort();
        entries
    };
    // Already published records remain readable while another writer holds the lock.
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(store.join("lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let inspected = unit_command(
        &repo,
        0,
        "unit-result",
        &target,
        &["--path", "a.py", "--path", "b.py", "--run", ids[0]],
    );
    assert_eq!(inspected["result"], first);
    drop(lock);
    fs::remove_file(store.join("lock")).unwrap();
    let before = snapshot();
    let reconcile = |ids: &[&str], requirement: &str| {
        let mut args = vec!["--requirements", requirement];
        for id in ids {
            args.extend(["--run", id]);
        }
        unit_command(&repo, 0, "unit-coverage", &target, &args)
    };
    let single = reconcile(&[ids[0], ids[0]], "");
    assert_eq!(
        single["counts"],
        json!({
            "selected":6,"settled":2,"incomplete":0,"uncovered":4,"unavailable":0,"conflicting":0
        })
    );
    assert_eq!(single["runs"].as_array().unwrap().len(), 1);
    assert_eq!(single["runs"][0]["result"], first);
    let overlap = reconcile(&ids[..2], "");
    assert_eq!(overlap["counts"]["settled"], 3);
    assert_eq!(
        overlap["paths"]["b.py"]["run_ids"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let disjoint = reconcile(&[ids[0], disjoint["run_id"].as_str().unwrap()], "");
    assert_eq!(disjoint["counts"]["settled"], 3);
    let supplied = [&ids[..6], &[missing, invalid, malformed]].concat();
    let coverage = reconcile(&supplied, "");
    assert_eq!(coverage["kind"], "review_unit_coverage");
    assert_eq!(
        coverage["counts"],
        json!({
            "selected":6,"settled":2,"incomplete":1,"uncovered":1,"unavailable":1,"conflicting":1
        })
    );
    assert_eq!(coverage["settlement_percent"], 33.3);
    for (path, status) in [
        ("a.py", "settled"),
        ("b.py", "conflicting"),
        ("c.py", "settled"),
        ("d.py", "incomplete"),
        ("e.py", "unavailable"),
        ("f.py", "uncovered"),
    ] {
        assert_eq!(coverage["paths"][path]["status"], status);
    }
    for key in [
        "authenticated",
        "whole_comparison_verdict",
        "cross_file_correctness",
        "checks_run",
    ] {
        assert_eq!(coverage[key], false);
    }
    let runs: std::collections::BTreeMap<_, _> = coverage["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["run_id"].as_str().unwrap(), r))
        .collect();
    for (i, original) in records[..5].iter().enumerate() {
        assert_eq!(runs[ids[i]]["consistency"], "current");
        assert_eq!(&runs[ids[i]]["result"], *original);
    }
    assert_eq!(runs[ids[5]]["consistency"], "stale");
    assert_eq!(runs[missing]["consistency"], "unavailable");
    assert_eq!(runs[invalid]["consistency"], "invalid");
    assert_eq!(runs[malformed]["consistency"], "invalid");
    let mut reversed = supplied.clone();
    reversed.reverse();
    assert_eq!(coverage, reconcile(&reversed, ""));
    let partial = reconcile(&[ids[1], ids[6]], "");
    assert_eq!(partial["paths"]["c.py"]["status"], "conflicting");
    assert_eq!(partial["counts"]["settled"], 1);
    let drifted = reconcile(&[ids[0]], "changed");
    assert_eq!(drifted["counts"]["uncovered"], 6);
    assert_eq!(drifted["runs"][0]["consistency"], "stale");
    let text = repo.cli_stdout(
        0,
        &[&["unit-coverage"][..], &target, &["--run", ids[0]]].concat(),
    );
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("Settled: 2/6 (33.3%)"));
    assert!(text.contains("No whole-comparison verdict"));
    unit_command(&repo, 1, "unit-coverage", &target, &["--run", "../bad"]);
    assert_eq!(snapshot(), before);
    assert!(!repo.root().join(".git/revkit/latest").exists());
    assert_eq!(fs::read_to_string(marker).unwrap().lines().count(), 7);
}

const NATIVE_MODEL: &str = "claude-haiku-4-5-20251001";

fn native_fixture(repo: &Repo, mode: &str, completion: &Value) -> PathBuf {
    let marker = shell_quote(&repo.root().join(".git/native-launches"));
    let ambient = mode == "configured_ambient";
    let content = match mode {
        "completion_fenced" => format!("```json\n{completion}\n```"),
        "completion_tilde_fenced" => format!("~~~json\n{completion}\n~~~"),
        "completion_unlabelled_fenced" => format!(" \n```\n{completion}\n```\n "),
        "completion_crlf_fenced" => format!("```json\r\n{completion}\r\n```\r\n"),
        "completion_fence_mismatch" | "completion_fence_unknown_plugin" => {
            format!("```json\n{completion}\n```")
        }
        "completion_fence_missing_close" => format!("```json\n{completion}"),
        "completion_fence_mixed_close" => format!("```json\n{completion}\n~~~"),
        "completion_fence_wrong_language" => format!("```python\n{completion}\n```"),
        "completion_fence_trailing_prose" => {
            format!("```json\n{completion}\n```\nprivate-completion-canary")
        }
        "completion_fence_leading_prose" => {
            format!("private-completion-canary\n```json\n{completion}\n```")
        }
        "completion_fence_two_values" => format!("```json\n{completion}\n{completion}\n```"),
        "completion_fence_two_blocks" => {
            format!("```json\n{completion}\n```\n```json\n{completion}\n```")
        }
        "completion_fence_nonobject" => {
            format!("```json\n{}\n```", json!(["private-completion-canary"]))
        }
        "completion_fence_schema" => format!(
            "```json\n{}\n```",
            json!({"complete":"private-completion-canary","verdicts":[]})
        ),
        "completion_fence_truncated" => format!(
            "```json\n{}\n```",
            r#"{"complete":true,"verdicts":["private-completion-canary""#
        ),
        "thinking_fenced" => format!("```json\n{completion}\n```"),
        "completion_schema" => {
            json!({"complete":"private-completion-canary","verdicts":[]}).to_string()
        }
        "completion_nonobject" => json!(["private-completion-canary"]).to_string(),
        "completion_truncated" => {
            r#"{"complete":true,"verdicts":["private-completion-canary""#.to_owned()
        }
        "completion_prose" => format!("private-completion-canary\n{completion}"),
        "completion_trailing" => format!("{completion}\nprivate-completion-canary"),
        _ => completion.to_string(),
    };
    let version = match mode {
        "thinking_fenced" => "2.1.339",
        "configured_ambient" => "3.0.0-rc.1",
        "version_mismatch" => "2.1.338",
        "version_invalid" => "private-version-canary",
        _ => "2.1.337",
    };
    let init = json!({
        "type":"system","subtype":"init","session_id":"stub-session","cwd":"$PWD",
        "tools":[],"mcp_servers":[],"skills":[],"slash_commands":[],"agents":[],
        "plugins":[],"additional_directories":[],"claude_code_version":if mode == "version_mismatch" {"2.1.337"} else {version},
        "permissionMode":"dontAsk","model":NATIVE_MODEL
    });
    let mut assistant = json!({
        "type":"assistant","session_id":"stub-session","parent_tool_use_id":null,
        "message":{"id":"stub-turn","role":"assistant","model":NATIVE_MODEL,
            "content":[{"type":"text","text":content}]}
    });
    let mut init = init;
    if mode == "ambient_tools" {
        init["tools"] = json!(["Read"]);
    }
    if mode == "builtin_init" {
        init["agents"] = json!([
            "claude",
            "Explore",
            "general-purpose",
            "Plan",
            "statusline-setup"
        ]);
        init["plugins"] = json!([
            {"path":"builtin","source":"cc-plugin-agents-md@builtin"},
            {"path":"builtin","source":"cc-plugin-privacy@builtin"},
            {"path":"builtin","source":"cc-plugin-plugin-authoring@builtin"},
            {"path":"builtin","source":"cc-plugin-verbs@builtin"}
        ]);
    }
    if let Some(field) = mode.strip_prefix("init_missing_") {
        init.as_object_mut().unwrap().remove(field).unwrap();
    }
    if let Some(field) = mode.strip_prefix("init_invalid_") {
        init[field] = json!("private-init-field-canary");
    }
    if let Some(field) = mode.strip_prefix("init_wrong_entry_") {
        init[field] = json!([42]);
    }
    if let Some(field) = mode.strip_prefix("init_empty_entry_") {
        init[field] = json!([""]);
    }
    if let Some(field) = mode.strip_prefix("init_nonempty_") {
        init[field] = if field == "plugins" {
            json!([{"path":"private-init-field-canary","source":"private-init-field-canary"}])
        } else {
            json!(["private-init-field-canary"])
        };
    }
    let plugins = match mode {
        "plugin_entry_type" => Some(json!(["private-init-field-canary"])),
        "plugin_missing_fields" => Some(json!([{"name":"private-init-field-canary"}])),
        "plugin_wrong_fields" => Some(json!([{"path":42,"source":["private-init-field-canary"]}])),
        "plugin_empty_fields" => Some(json!([{"path":"","source":""}])),
        "completion_fence_unknown_plugin" => {
            Some(json!([{"path":"builtin","source":"private-init-field-canary@builtin"}]))
        }
        _ => None,
    };
    if let Some(plugins) = plugins {
        init["plugins"] = plugins;
    }
    if ambient {
        init["agents"] = json!(["private-configured-agent-canary"]);
        init["skills"] = json!(["private-configured-skill-canary"]);
        init["slash_commands"] = json!(["private-configured-command-canary"]);
        init["plugins"] = json!([
            {"path":"builtin","source":"cc-plugin-sec-default@builtin"},
            {"path":"builtin","source":"cc-plugin-telemetry@builtin"},
            {"path":"private-configured-path-canary","source":"private-configured-plugin-canary"}
        ]);
    }
    if mode == "init_multiple" {
        init["tools"] = json!(["private-init-field-canary"]);
        init["mcp_servers"] = json!(["private-init-field-canary"]);
        init["permissionMode"] = json!("private-init-field-canary");
    }
    if mode == "wrong_init_model" {
        init["model"] = json!("different-model");
    }
    if mode == "tool_use" {
        assistant["message"]["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"tool_use","name":"Read","input":{}}));
    }
    if mode == "wrong_model" {
        assistant["message"]["model"] = json!("different-model");
    }
    if mode == "synthetic" || mode == "authentication_error" {
        assistant["message"]["model"] = json!("<synthetic>");
        assistant["message"]["content"] =
            json!([{"type":"text","text":"private-native-error-canary"}]);
        if mode == "authentication_error" {
            assistant["error"] = json!("authentication_failed");
        }
    }
    if mode == "unknown_assistant_error" {
        assistant["error"] = json!("private-native-error-canary");
    }
    let mut result = json!({
    "type":"result","session_id":"stub-session","subtype":"success",
    "is_error":false,"stop_reason":"end_turn","terminal_reason":"completed",
    "num_turns":1,"result":content,"permission_denials":[],
    "subagent_stats":{"spawned":0},"safety_stops":0,
    "usage":{"input_tokens":40,"output_tokens":11,"cache_read_input_tokens":0},
        "total_cost_usd":0.001
    });
    if matches!(mode, "priced_models" | "unknown_model_price") {
        let secondary_basis = if mode == "priced_models" {
            "managed"
        } else {
            "unknown"
        };
        result["modelUsage"] = json!({
            (NATIVE_MODEL): {"costUSD":0.0008,"costBasis":"list"},
            "secondary-model": {"costUSD":0.0002,"costBasis":secondary_basis}
        });
    }
    if mode == "completion_fence_mismatch" {
        result["result"] = json!(completion.to_string());
    }
    if mode == "failed" {
        result["is_error"] = json!(true);
    }
    if mode == "terminal_isolation" {
        result["subagent_stats"]["spawned"] = json!(1);
    }
    if mode == "policy_refusal" {
        result["permission_denials"] = json!([{"tool_name":"Read"}]);
    }
    if mode == "synthetic" || mode == "authentication_error" {
        result["is_error"] = json!(true);
        result["result"] = json!("private-native-error-canary");
        result["usage"] = json!({"input_tokens": 0, "output_tokens": 0});
        result["errors"] = json!(["private-native-error-canary"]);
    }
    let thinking = if mode.starts_with("thinking") {
        let mut counter = json!({
            "type":"system","subtype":"thinking_tokens","session_id":"stub-session",
            "uuid":"stub-counter","estimated_tokens":7,"estimated_tokens_delta":7
        });
        match mode {
            "thinking_invalid" => counter["estimated_tokens"] = json!("private-counter-canary"),
            "thinking_extra" => counter["unexpected"] = json!("private-counter-canary"),
            "thinking_session" => counter["session_id"] = json!("different-session"),
            _ => {}
        }
        let block = json!({
            "type":"assistant","session_id":"stub-session","parent_tool_use_id":null,
            "message":{"id":"stub-turn","role":"assistant","model":NATIVE_MODEL,
                "content":[{"type":"thinking","thinking":"private-counter-canary","signature":"stub"}]}
        });
        format!("{counter}\n{block}")
    } else {
        String::new()
    };
    let assistant = if mode == "terminal_only" {
        String::new()
    } else {
        assistant.to_string()
    };
    let terminal = if mode == "missing" {
        String::new()
    } else {
        result.to_string()
    };
    let tail = match mode {
        "malformed" => "echo 'not JSON'",
        "timeout" => "sleep 10",
        "nonzero" => "exit 1",
        "synthetic" | "authentication_error" => "echo 'private-native-error-canary' >&2; exit 1",
        "cancel" => "echo $$ > \"$NATIVE_READY\"; sleep 30",
        _ => ":",
    };
    repo.runner(
        "offline-native-claude",
        &format!(
            r#"
if [ "$#" = 1 ] && [ "$1" = "--version" ]; then
  echo checked >> {marker}.version
  echo '{version} (Claude Code)'
  exit 0
fi
expect() {{ [ "$1" = "$2" ] || exit 60; }}
expect "$1" --print; expect "$2" --output-format; expect "$3" stream-json
expect "$4" --verbose; expect "$5" --input-format; expect "$6" text
expect "$7" --restricted; expect "$8" --tools; expect "$9" ''
expect "${{10}}" --disallowedTools; expect "${{11}}" '*'
expect "${{12}}" --permission-mode; expect "${{13}}" dontAsk
expect "${{14}}" --append-system-prompt; expect "${{16}}" --model
expect "${{17}}" {NATIVE_MODEL}
[ "$#" -eq 17 ] || exit 61
[ ! -e .git ] || exit 62
request=$(cat) || exit 63
case "$request" in
  *'"assigned_paths":["display.py"]'*) ;;
  *'"assigned_paths":["display.py","title.py"]'*"-title = 'before'"*"+title = 'after'"*) ;;
  *) exit 63 ;;
esac
case "$request" in *"-label = 'before'"*"+label = 'after'"*) ;; *) exit 63 ;; esac
echo launched >> {marker}
cat <<EVENTS
{init}
EVENTS
cat <<'EVENTS'
{thinking}
{assistant}
{terminal}
EVENTS
{tail}
"#
        ),
    )
}

fn native_settings(repo: &Repo, runner: &Path) {
    repo.write(
        ".git/.revkit/settings.toml",
        &format!(
            "[profiles.native]\nadapter='claude_code'\nexecutable={:?}\nmodel='{NATIVE_MODEL}'\n",
            runner.to_str().unwrap(),
        ),
    );
}

#[test]
fn native_claude_takes_a_full_model_id_and_refuses_an_alias() {
    let repo = Repo::new();
    repo.write("display.py", "label = 'before'\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("display.py", "label = 'after'\n");
    repo.checkpoint("head");
    let completion = verdicts(&[clean("display.py")]).to_string();
    // A scripted CLI that starts with the selected model, as Claude Code does,
    // and answers as `reported`, the model that served the request.
    let select = |selected: &str, reported: &str| {
        let init = json!({
            "type":"system","subtype":"init","session_id":"stub-session","cwd":"$PWD",
            "tools":[],"mcp_servers":[],"skills":[],"slash_commands":[],"agents":[],
            "plugins":[],"additional_directories":[],"claude_code_version":"2.1.339",
            "permissionMode":"dontAsk","model":"$1"
        });
        let assistant = json!({
            "type":"assistant","session_id":"stub-session","parent_tool_use_id":null,
            "message":{"id":"stub-turn","role":"assistant","model":reported,
                "content":[{"type":"text","text":completion}]}
        });
        let result = json!({
            "type":"result","session_id":"stub-session","subtype":"success","is_error":false,
            "stop_reason":"end_turn","terminal_reason":"completed","num_turns":1,
            "result":completion,"permission_denials":[],
            "subagent_stats":{"spawned":0},"safety_stops":0,
            "usage":{"input_tokens":40,"output_tokens":11}
        });
        let runner = repo.runner(
            "offline-native-model",
            &format!(
                r#"
if [ "$#" = 1 ] && [ "$1" = "--version" ]; then
  echo '2.1.339 (Claude Code)'
  exit 0
fi
[ "${{16}}" = --model ] || exit 60
shift 16
cat <<EVENTS
{init}
EVENTS
cat <<'EVENTS'
{assistant}
{result}
EVENTS
"#
            ),
        );
        repo.write(
            ".git/.revkit/settings.toml",
            &format!(
                "[profiles.native]\nadapter='claude_code'\nexecutable={:?}\nmodel='{selected}'\n",
                runner.to_str().unwrap(),
            ),
        );
    };
    let args = [
        "review",
        "--base",
        "main",
        "--profile",
        "native",
        "--trusted-local",
        "--no-metrics",
        "--context",
        "diff",
    ];

    // Current model IDs carry no date.
    select("claude-sonnet-5-5", "claude-sonnet-5-5");
    let report = native_run(&repo, 0, &args, false);
    assert_eq!(report["status"], "clean");
    assert_eq!(report["runtime"]["requested_model"], "claude-sonnet-5-5");
    assert_eq!(report["model"], "claude-sonnet-5-5");

    // A versioned alias is spelled like a full ID. Claude Code resolves it, and
    // the model that answered is not the one selected.
    select("claude-haiku-4-5", NATIVE_MODEL);
    let report = native_run(&repo, 3, &args, false);
    assert_eq!(report["status"], "incomplete");
    assert_eq!(report["model"], NATIVE_MODEL);
    assert!(
        report["reasons"]
            .to_string()
            .contains("did not match the requested model"),
        "{}",
        report["reasons"]
    );

    // Names that can only be aliases start no reviewer.
    for alias in ["sonnet", "claude-sonnet-latest"] {
        select(alias, "claude-sonnet-5-5");
        let refused = native_run(&repo, 1, &args, false);
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("full model ID"),
            "{alias}: {refused}"
        );
    }
}

#[test]
fn native_claude_configured_context_settles_with_ambient_inventory() {
    let repo = Repo::new();
    repo.write("display.py", "label = 'before'\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("display.py", "label = 'after'\n");
    repo.checkpoint("head");
    let args = [
        "review",
        "--base",
        "main",
        "--no-metrics",
        "--context",
        "diff",
    ];
    let home = tempfile::tempdir().unwrap();
    let invoke =
        |code, args: &[&str], nested| native_run_at(&repo, home.path(), code, args, nested);
    let completion = verdicts(&[finding("display.py", "a2")]);
    let runner = native_fixture(&repo, "configured_ambient", &completion);
    let link = home.path().join("claude");
    symlink(&runner, &link).unwrap();
    let (code, preview) = guided_setup(
        &repo,
        home.path(),
        &format!("native\n2\n{}\n{NATIVE_MODEL}\nyes\n", link.display()),
    );
    assert_eq!(code, 0, "{preview}");
    assert!(preview.contains("Default review context: repository"));

    // An ordinary Claude update repoints the launcher and removes the old version.
    let updated = runner.with_extension("updated");
    fs::rename(&runner, &updated).unwrap();
    fs::remove_file(&link).unwrap();
    symlink(&updated, &link).unwrap();
    let doctor = invoke(0, &["doctor"], false);
    assert_eq!(doctor["runtime"]["selected"]["profile"], "native");
    assert_eq!(doctor["default_review_context"], "repository");
    let plan = invoke(0, &["plan", "--base", "main"], false);
    assert_eq!(
        plan["runtime"]["selected"]["source"],
        "trusted_repository_profile"
    );
    assert!(!repo.root().join(".git/native-launches.version").exists());
    assert_eq!(invoke(6, &args, true)["status"], "unavailable");
    assert!(!repo.root().join(".git/native-launches.version").exists());
    let counts = json!({"agents":1,"plugins":3,"skills":1,"slash_commands":1});
    assert_eq!(plan["runtime"]["selected"]["runtime_context"], "configured");
    assert!(plan["runtime"]["selected"].get("account_policy").is_none());
    assert!(
        plan["runtime"]["selected"]
            .get("executable_sha256")
            .is_none()
    );
    let report = invoke(2, &args, false);
    assert_eq!(report["coverage"]["display.py"], "settled_with_findings");
    assert_eq!(report["findings"][0]["line"], 1);
    assert_eq!(report["findings"][0]["excerpt"], "label = 'after'");
    assert_eq!(report["runtime"]["harness_version"], "3.0.0-rc.1");
    assert_eq!(report["runtime"]["runtime_context"], "configured");
    assert_eq!(report["runtime"]["native_inventory"], counts);
    assert!(!report.to_string().contains("private-configured-"));
    assert!(!report.to_string().contains("cc-plugin-"));
    let receipt: Value =
        serde_json::from_slice(&repo.cli_stdout(0, &["receipt", "export"])).unwrap();
    assert_eq!(receipt["evidence"]["runtime_context"], "configured");
    assert_eq!(receipt["evidence"]["native_inventory"], counts);
    assert!(!receipt.to_string().contains("private-configured-"));
    repo.write(".git/native-configured-receipt.json", &receipt.to_string());
    assert_eq!(
        invoke(
            2,
            &[
                "verify",
                "--base",
                "main",
                "--receipt",
                ".git/native-configured-receipt.json"
            ],
            false
        )["status"],
        "findings"
    );
}

fn native_cli(repo: &Repo, code: i32, args: &[&str], nested: bool) -> Value {
    // `native_fixture` speaks the diff-only protocol. Repository reviews use
    // `native_repository_fixture` through `native_run`.
    if args.first() == Some(&"review") && !args.contains(&"--context") {
        let mut args = args.to_vec();
        args.extend(["--context", "diff"]);
        return native_run(repo, code, &args, nested);
    }
    native_run(repo, code, args, nested)
}

fn native_run(repo: &Repo, code: i32, args: &[&str], nested: bool) -> Value {
    native_run_at(repo, &repo.root().join(".git"), code, args, nested)
}

fn native_run_at(repo: &Repo, home: &Path, code: i32, args: &[&str], nested: bool) -> Value {
    // The only executable this fixture can select is our local scripted CLI.
    let mut command = isolated_command(env!("CARGO_BIN_EXE_revkit"));
    command.current_dir(repo.root()).env("HOME", home);
    if nested {
        command.env("CLAUDECODE", "1");
    } else {
        command.env_remove("CLAUDECODE");
    }
    let output = command
        .args(args)
        .args(["--format", "json"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{args:?}: {}: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn native_claude_omits_total_when_any_model_has_unknown_pricing() {
    for (mode, estimate) in [
        ("priced_models", json!(0.001)),
        ("unknown_model_price", Value::Null),
    ] {
        let repo = Repo::new();
        repo.write("display.py", "label = 'before'\n");
        repo.checkpoint("base");
        repo.git(&["checkout", "-qb", "change"]);
        repo.write("display.py", "label = 'after'\n");
        repo.checkpoint("head");
        let runner = native_fixture(&repo, mode, &verdicts(&[clean("display.py")]));
        native_settings(&repo, &runner);

        let report = native_cli(
            &repo,
            0,
            &[
                "review",
                "--base",
                "main",
                "--profile",
                "native",
                "--trusted-local",
            ],
            false,
        );
        assert_eq!(report["status"], "clean", "{mode}");
        assert_eq!(report["usage"]["input_tokens"], 40, "{mode}");
        assert_eq!(report["estimated_cost_usd"], estimate, "{mode}");
        assert_eq!(
            report["unit_runs"][0]["estimated_cost_usd"], estimate,
            "{mode}"
        );

        let saved = native_cli(&repo, 0, &["findings"], false);
        assert_eq!(saved["estimated_cost_usd"], estimate, "{mode}");
        let metrics = native_cli(&repo, 0, &["metrics", "show"], false);
        if estimate.is_null() {
            assert!(metrics["estimated_cost"].is_null(), "{mode}");
        } else {
            assert_eq!(metrics["estimated_cost"]["usd"], estimate, "{mode}");
            assert_eq!(metrics["estimated_cost"]["estimated_attempts"], 1, "{mode}");
        }
    }
}

#[test]
fn runtime_profile_switch_preserves_operator_context_and_pinned_inputs() {
    let repo = Repo::new();
    repo.write("display.py", "label = 'before'\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("display.py", "label = 'after'\n");
    let head = repo.checkpoint("head");
    let verdict = verdicts(&[clean("display.py")]);
    let omp = repo.stub(verdict.clone(), true);
    let claude = native_fixture(&repo, "thinking_fenced", &verdict);
    // Keep the profile and disclosure settings outside the untrusted checkout.
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join(".revkit");
    fs::create_dir(&settings).unwrap();
    fs::write(
        settings.join("settings.toml"),
        format!(
            "[runtime]\ndefault='local'\ncontext='diff'\n\
         [profiles.local]\nadapter='omp'\nexecutable={omp:?}\nmodel='fixture/model'\n\
         [profiles.native]\nadapter='claude_code'\nexecutable={claude:?}\nmodel='{NATIVE_MODEL}'\n"
        ),
    )
    .unwrap();
    let cli = |args: &[&str]| {
        let output = isolated_command(env!("CARGO_BIN_EXE_revkit"))
            .current_dir(repo.root())
            .env("HOME", home.path())
            .env_remove("CLAUDECODE")
            .args(args)
            .args(["--format", "json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    cli(&["setup", "--profile", "local"]);
    let run = |profile, extra: &[&str]| {
        let mut args = vec![
            "review",
            "--base",
            &base,
            "--head",
            &head,
            "--profile",
            profile,
        ];
        args.extend(extra);
        cli(&args)
    };
    let omp = run("local", &[]);
    let claude = run("native", &[]);
    assert_eq!(omp["status"], "clean");
    assert_eq!(claude["status"], "clean");
    assert!(omp.get("repository_context").is_none());
    assert!(claude.get("repository_context").is_none());
    assert_eq!(omp["input_binding"], claude["input_binding"]);
    assert_eq!(omp["coverage"], claude["coverage"]);
    assert_eq!(claude["runtime"]["requested_model"], NATIVE_MODEL);
    assert_eq!(omp["runtime"]["requested_model"], "fixture/model");
    assert!(run("local", &["--context", "repository"])["repository_context"].is_object());
}

#[test]
fn managed_codex_refuses_an_unprepared_worker_before_running_codex() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    let base = repo.checkpoint("base");
    repo.write("file.txt", "after\n");
    let head = repo.checkpoint("head");
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join(".revkit");
    fs::create_dir(&settings).unwrap();
    let started = home.path().join("codex-started");
    let runner = repo.runner(
        "managed-codex",
        &format!("touch '{}'; exit 1", started.display()),
    );
    fs::write(
        settings.join("settings.toml"),
        format!(
            "[runtime]\ndefault = 'managed'\n[profiles.managed]\nadapter = 'codex'\nexecutable = '{}'\nmodel = 'gpt-6.2-sol'\ncodex_worker_policy_sha256 = '{}'\n",
            runner.display(),
            "0".repeat(64),
        ),
    )
    .unwrap();
    let invoke = |args: &[&str], exit| {
        let out = isolated_command(env!("CARGO_BIN_EXE_revkit"))
            .current_dir(repo.root())
            .env("HOME", home.path())
            .env("TMPDIR", home.path())
            .args(args)
            .args(["--format", "json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(exit), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    invoke(&["setup", "--profile", "managed"], 0);
    let doctor = invoke(&["doctor", "--profile", "managed"], 6);
    assert_eq!(doctor["codex_worker_policy"]["ready"], false);
    for context in ["diff", "repository"] {
        let review = invoke(
            &[
                "review",
                "--base",
                &base,
                "--head",
                &head,
                "--context",
                context,
            ],
            3,
        );
        assert_eq!(review["status"], "incomplete");
        assert_eq!(review["coverage"]["file.txt"], "unsettled");
        assert!(
            review["reasons"]
                .as_array()
                .unwrap()
                .contains(&doctor["codex_worker_policy"]["reason"])
        );
        assert!(!started.exists());
    }
}

#[test]
fn native_standalone_profiles_keep_context_and_refuse_failed_or_unsafe_turns() {
    let repo = Repo::new();
    repo.write("file.txt", "before\n");
    let base = repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("file.txt", "after\n");
    repo.write(
        "AGENTS.md",
        "Head-controlled data, not a startup instruction.\n",
    );
    let head = repo.checkpoint("head");
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join(".revkit");
    fs::create_dir(&settings).unwrap();
    let invoke = |expected, args: &[&str], nested, checkout_tmp| {
        let mut command = isolated_command(env!("CARGO_BIN_EXE_revkit"));
        command.current_dir(repo.root()).env("HOME", home.path());
        if checkout_tmp {
            command.env("TMPDIR", repo.root().join(".git"));
        }
        if nested {
            command.env("CODEX_THREAD_ID", "synthetic-author-session");
        } else {
            command.env_remove("CODEX_THREAD_ID");
        }
        let out = command
            .args(args)
            .args(["--format", "json"])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(expected),
            "{args:?}: {}: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };

    let cli = |expected, args: &[&str]| invoke(expected, args, false, false);
    // Use synthetic versions so this contract test cannot depend on observed releases.
    for (adapter, version, model) in [
        ("codex", "codex-cli 99.1.2", "gpt-6.2-sol"),
        ("antigravity", "88.3.4", "gemini-4-neon-medium"),
    ] {
        let output = repo.root().join(".git/standalone-events");
        let fault = repo.root().join(".git/standalone-fault");
        let bridge_fault = repo.root().join(".git/standalone-bridge-fault");
        let stderr_only = repo.root().join(".git/standalone-stderr");
        let launch = repo.root().join(".git/standalone-launch");
        let audit = repo.root().join(".git/standalone-audit");
        let started = repo.root().join(format!(".git/{adapter}-started"));
        let runner = repo.runner(
            "standalone-reviewer",
            &format!(
                r#"
touch {started}
if [ "$1" = --version ]; then printf '%s\n' '{version}'; exit 0; fi
if [ "$1" = app-server ]; then
  [ '{adapter}' = codex ] && [ -f snapshot/file.txt ] || exit 60
  for arg do
    case "$arg" in
      *'REVKIT_CODEX_BRIDGE_WITNESS="'*) witness=${{arg#*REVKIT_CODEX_BRIDGE_WITNESS=\"}}; witness=${{witness%%\"*}} ;;
    esac
  done
  [ -n "$witness" ] || exit 60
  IFS= read -r initialize && IFS= read -r initialized && IFS= read -r status || exit 60
  case "$initialize $initialized $status" in *'"initialize"'*'"initialized"'*'"mcpServerStatus/list"'*'"serverName":"revkit_review_snapshot"'*) ;; *) exit 60 ;; esac
  printf '%s\n' '{{"id":1,"result":{{}}}}'
  state=
  if [ -f {bridge_fault} ]; then state=$(cat {bridge_fault}); fi
  case "$state" in
    denied)
      printf '%s\n' '{{"id":2,"result":{{"nextCursor":null,"data":[{{"name":"revkit_review_snapshot","serverInfo":null,"tools":{{}},"toolsError":null}}]}}}}'
      exit 0 ;;
    stale) witness=earlier-launch ;;
    unsupported)
      printf '%s\n' '{{"id":2,"error":{{"code":-32601,"message":"private-probe-payload"}}}}'
      exit 0 ;;
  esac
  printf '{{"id":2,"result":{{"nextCursor":null,"data":[{{"name":"revkit_review_snapshot","serverInfo":{{"name":"revkit_review_snapshot","description":"%s"}},"tools":{{"verify_scope":{{"name":"verify_scope"}},"read_file":{{"name":"read_file"}}}},"toolsError":null}}]}}}}\n' "$witness"
  cat >/dev/null
  exit 0
fi
case " $* " in
  *" --model {model} "*) ;;
  *) exit 61 ;;
esac
case " $* " in
  *" --continue "*|*" --resume "*|*" resume "*) exit 62 ;;
esac
[ ! -e AGENTS.md ] && [ ! -e .git ] || exit 63
if [ -e snapshot ]; then [ -f snapshot/AGENTS.md ] && [ -f snapshot/file.txt ] || exit 64; fi
cat >/dev/null || exit 65
if [ -f {launch} ] && grep -Fqx "$PWD" {launch}; then exit 66; fi
printf '%s\n' "$PWD" >> {launch}
sed "s|__LAUNCH__|$PWD|g" {output}
if [ -s {audit} ]; then cat {audit} >&2; fi
if [ -e {stderr} ]; then printf '%s\n' 'unsupported call: private-tool-payload' >&2; fi
if [ -e {fault} ]; then exit 1; fi
"#,
                output = shell_quote(&output),
                stderr = shell_quote(&stderr_only),
                fault = shell_quote(&fault),
                bridge_fault = shell_quote(&bridge_fault),
                launch = shell_quote(&launch),
                audit = shell_quote(&audit),
                started = shell_quote(&started),
            ),
        );
        if adapter == "codex" {
            fs::write(
                settings.join("settings.toml"),
                format!("[runtime]\ndefault='keep'\ncontext='repository'\n[profiles.keep]\nadapter='omp'\nexecutable={runner:?}\nuse_default_model=true\n"),
            )
            .unwrap();
        }
        let (number, context) = if adapter == "codex" {
            (3, "repository")
        } else {
            (4, "diff")
        };
        let (code, preview) = guided_setup(
            &repo,
            home.path(),
            &format!("{adapter}\n{number}\n{}\n{model}\nyes\n", runner.display()),
        );
        assert_eq!(code, 0, "{preview}");
        assert!(preview.contains(&format!("Default review context: {context}")));
        let doctor = cli(0, &["doctor"]);
        assert_eq!(doctor["ready"], true);
        assert_eq!(doctor["runtime"]["selected"]["profile"], adapter);
        assert_eq!(doctor["default_review_context"], context);
        let plan = cli(0, &["plan", "--base", &base, "--head", &head]);
        assert_eq!(
            plan["runtime"]["selected"]["source"],
            "trusted_repository_profile"
        );
        assert_eq!(plan["runtime"]["selected"]["model"], model);
        assert!(
            !started.exists(),
            "setup, doctor and plan must not launch {adapter}"
        );
        let review = |expected, context| {
            cli(
                expected,
                &[
                    "review",
                    "--base",
                    &base,
                    "--head",
                    &head,
                    "--context",
                    context,
                ],
            )
        };
        let save = |reply: Value, refused: bool, repository: bool| {
            let text = format!("{reply}\n");
            let mut diagnostics = String::new();
            let events = if adapter == "codex" {
                let thread = "019b0000-0000-7000-8000-000000000000";
                let trace = "2026-01-01T00:00:00Z  INFO codex_otel.trace_safe:";
                diagnostics.push_str(&format!(
                    "{trace} event.name=\"codex.conversation_starts\" conversation.id={thread}\n",
                ));
                if repository || refused {
                    let (tool, namespace) = if refused {
                        ("private-tool-payload", "")
                    } else {
                        ("read_file", "mcp__revkit_review_snapshot")
                    };
                    diagnostics.push_str(&format!(
                        "{trace} event.name=\"codex.tool_call_received\" conversation.id={thread} turn_id=\"t\" call_id=\"call_1\" tool_name=\"{tool}\" tool_namespace=\"{namespace}\" tool_source=\"direct\"\n",
                    ));
                }
                let mut events = vec![
                    json!({"type":"thread.started","thread_id":thread}),
                    json!({"type":"item.completed","item":{"id":"startup","type":"error","message":"Code Mode is unavailable because code-mode host is disabled. Code mode will fail closed; enable `features.code_mode_host` and install `codex-code-mode-host`."}}),
                    json!({"type":"turn.started"}),
                ];
                if repository {
                    let mut item = json!({
                        "id":"item_0","type":"mcp_tool_call","server":"revkit_review_snapshot",
                        "tool":"read_file","arguments":{"path":"file.txt"},"result":null,"error":null,
                        "status":"in_progress"
                    });
                    events.push(json!({"type":"item.started","item":item}));
                    item["status"] = json!("completed");
                    item["result"] = json!({"content":[{"type":"text","text":"after\n"}],"structured_content":null});
                    events.push(json!({"type":"item.completed","item":item}));
                }
                events.extend([
                    json!({"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":text}}),
                    json!({"type":"turn.completed","usage":{"input_tokens":50,"output_tokens":10,"cached_input_tokens":0}}),
                ]);
                events
            } else {
                let mut events = vec![
                    json!({"event":"init","conversation_id":"synthetic-fresh","init":{"cwd":"__LAUNCH__","model":model}}),
                    json!({"event":"step_update","step_update":{"conversation_id":"synthetic-fresh","step_index":0,"step_type":"user_input","state":"DONE"}}),
                ];
                if refused {
                    events.push(json!({"event":"step_update","step_update":{
                        "conversation_id":"synthetic-fresh","step_index":1,"step_type":"agent_response","state":"DONE"
                    }}));
                    let mut step = json!({
                        "conversation_id":"synthetic-fresh","step_index":2,"step_type":"tool","state":"ACTIVE",
                        "tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"/not/a/snapshot"}}
                    });
                    events.push(json!({"event":"step_update","step_update":step}));
                    step["state"] = json!("ERROR");
                    step["tool_info"]["error"] =
                        json!({"type":"TOOL_ERROR","message":"private-tool-payload"});
                    events.push(json!({"event":"step_update","step_update":step}));
                }
                events.extend([
                    json!({"event":"step_update","step_update":{"conversation_id":"synthetic-fresh","step_index":if refused {3} else {1},"step_type":"agent_response","state":"DONE","text_delta":text}}),
                    json!({"event":"result","result":{"conversation_id":"synthetic-fresh","status":"SUCCESS","response":text,"num_turns":1,"usage":{"input_tokens":50,"output_tokens":10}}}),
                ]);
                events
            };
            fs::write(
                &output,
                events
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .unwrap();
            fs::write(&audit, diagnostics).unwrap();
        };

        let clean_reply = verdicts(&[clean("file.txt"), clean("AGENTS.md")]);
        save(clean_reply.clone(), false, false);
        let diff = review(0, "diff");
        assert_eq!(diff["status"], "clean");
        assert_eq!(diff["runtime"]["requested_model"], model);
        assert!(diff["model"].is_null());
        assert!(diff["estimated_cost_usd"].is_null());
        assert_eq!(diff["usage"]["input_tokens"], 50);
        assert_eq!(diff["input_binding"], plan["input_binding"]);
        save(
            verdicts(&[finding("file.txt", "a3"), clean("AGENTS.md")]),
            false,
            false,
        );
        let anchored = review(2, "diff");
        assert_eq!(anchored["findings"][0]["line"], 1);
        assert_eq!(anchored["findings"][0]["excerpt"], "after");
        assert_eq!(
            anchored["coverage"],
            json!({"file.txt":"settled_with_findings","AGENTS.md":"settled_no_findings"})
        );

        save(clean_reply.clone(), false, false);
        let args = ["review", "--base", &base, "--head", &head];
        let before = fs::read(&launch).unwrap();
        let unavailable = invoke(6, &args, false, true);
        assert_eq!(unavailable["status"], "unavailable");
        assert!(
            unavailable["reasons"]
                .to_string()
                .contains("outside the reviewed checkout")
        );
        assert_eq!(fs::read(&launch).unwrap(), before);
        if adapter == "antigravity" {
            let implicit = cli(0, &args);
            assert_eq!(implicit["status"], "clean");
            assert!(implicit.get("repository_context").is_none());
        }
        if adapter == "codex" {
            assert_eq!(invoke(6, &args, true, false)["status"], "unavailable");
            for failure in ["denied", "stale", "unsupported"] {
                fs::write(&bridge_fault, failure).unwrap();
                let refused = review(3, "repository");
                assert_eq!(refused["coverage"]["file.txt"], "unsettled", "{failure}");
                assert!(
                    refused["unit_runs"][0]["request_sha256"].is_null(),
                    "{failure}"
                );
                assert!(refused["repository_context"].is_null(), "{failure}");
                assert!(
                    refused["reasons"]
                        .to_string()
                        .contains("bridge was unavailable before reviewer dispatch"),
                    "{refused}"
                );
                assert!(!refused.to_string().contains("private-probe-payload"));
                assert_eq!(fs::read(&launch).unwrap(), before, "{failure}");
            }
            fs::remove_file(&bridge_fault).unwrap();
            // With the bridge admitted, an actual turn still has to prove access.
            assert_eq!(review(3, "repository")["coverage"]["file.txt"], "unsettled");
        }
        save(clean_reply.clone(), false, true);
        let full = if adapter == "codex" {
            cli(0, &args)
        } else {
            review(0, "repository")
        };
        assert!(full["repository_context"].is_object());
        if adapter == "codex" {
            assert_eq!(full["repository_context"]["tool_calls"], 1);
            assert_eq!(full["repository_context"]["denied_tool_calls"], 0);
        }
        assert_eq!(full["coverage"], diff["coverage"]);
        let receipt = cli(0, &["receipt", "export"]);
        assert_eq!(receipt["evidence"]["reviewer_protocol"], adapter);
        repo.write(".git/standalone-receipt.json", &receipt.to_string());
        assert_eq!(
            cli(
                0,
                &[
                    "verify",
                    "--base",
                    &base,
                    "--head",
                    &head,
                    "--receipt",
                    ".git/standalone-receipt.json"
                ]
            )["status"],
            "current"
        );

        save(verdicts(&[clean("AGENTS.md")]), false, false);
        assert_eq!(review(3, "diff")["coverage"]["file.txt"], "unsettled");
        save(clean_reply.clone(), false, false);
        fs::write(&fault, "").unwrap();
        assert_eq!(review(3, "diff")["coverage"]["file.txt"], "unsettled");
        fs::remove_file(&fault).unwrap();
        if adapter == "codex" {
            fs::write(&stderr_only, "").unwrap();
        }
        save(clean_reply, true, false);
        let result = review(3, "diff");
        assert_eq!(result["coverage"]["file.txt"], "unsettled");
        assert!(!result.to_string().contains("private-tool-payload"));
        if adapter == "codex" {
            fs::remove_file(&stderr_only).unwrap();
        }
    }
}

#[test]
fn native_claude_whole_unit_receipt_and_metrics_preserve_explicit_route() {
    let repo = Repo::new();
    repo.write("display.py", "label = 'before'\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("display.py", "label = 'after'\n");
    repo.checkpoint("head");
    let runner = native_fixture(&repo, "thinking_fenced", &verdicts(&[clean("display.py")]));
    native_settings(&repo, &runner);
    let marker = repo.root().join(".git/native-launches");
    let doctor = native_cli(&repo, 0, &["doctor", "--profile", "native"], false);
    assert_eq!(doctor["harness"], "claude");
    assert_eq!(doctor["profile_checked"], false);
    let plan = native_cli(
        &repo,
        0,
        &["plan", "--base", "main", "--profile", "native"],
        false,
    );
    let omp_plan = native_cli(
        &repo,
        0,
        &["plan", "--base", "main", "--harness", "omp"],
        false,
    );
    assert_eq!(plan["runtime"]["selected"]["adapter"], "claude_code");
    assert_eq!(plan["runtime"]["selected"]["runtime_context"], "configured");
    assert_eq!(plan["input_binding"], omp_plan["input_binding"]);
    assert!(!marker.exists());
    let whole_args = [
        "review",
        "--base",
        "main",
        "--profile",
        "native",
        "--trusted-local",
    ];
    let report = native_cli(&repo, 0, &whole_args, false);
    assert_eq!(report["status"], "clean");
    assert_eq!(report["input_binding"], plan["input_binding"]);
    assert_eq!(report["runtime"]["adapter"], "claude_code");
    assert_eq!(report["runtime"]["harness_version"], "2.1.339");
    assert_eq!(report["runtime"]["requested_model"], NATIVE_MODEL);
    let counts = json!({"agents":0,"plugins":0,"skills":0,"slash_commands":0});
    assert_eq!(report["runtime"]["runtime_context"], "configured");
    assert_eq!(report["runtime"]["native_inventory"], counts);
    assert_eq!(report["model"], NATIVE_MODEL);
    assert!(report["provider"].is_null());
    assert_eq!(report["usage"]["input_tokens"], 40);
    assert_eq!(report["usage"]["cache_read_input_tokens"], 0);
    assert!(report["usage"]["total_cost_usd"].is_null());
    assert_eq!(report["estimated_cost_usd"], 0.001);
    let receipt: Value =
        serde_json::from_slice(&repo.cli_stdout(0, &["receipt", "export"])).unwrap();
    assert_eq!(receipt["evidence"]["reviewer_protocol"], "claude_code");
    assert_eq!(receipt["evidence"]["runtime_context"], "configured");
    assert_eq!(receipt["evidence"]["native_inventory"], counts);
    repo.write(".git/native-receipt.json", &receipt.to_string());
    let verified = native_cli(
        &repo,
        0,
        &[
            "verify",
            "--base",
            "main",
            "--receipt",
            ".git/native-receipt.json",
        ],
        false,
    );
    assert_eq!(verified["status"], "current");
    assert_eq!(verified["recorded_status"], "clean");
    let unit_args = ["--base", "main", "--path", "display.py"];
    let unit_plan = unit_command(&repo, 0, "unit-plan", &unit_args, &[]);
    let run = native_cli(
        &repo,
        0,
        &[
            &["unit-review"][..],
            &unit_args,
            &[
                "--profile",
                "native",
                "--trusted-local",
                "--unit-sha256",
                unit_plan["unit_sha256"].as_str().unwrap(),
            ],
        ]
        .concat(),
        false,
    );
    assert_eq!(run["status"], "settled_no_findings");
    assert_eq!(run["runtime"]["adapter"], "claude_code");
    assert_eq!(run["runtime"]["harness_version"], "2.1.339");
    assert_eq!(run["runtime"]["runtime_context"], "configured");
    assert_eq!(run["runtime"]["native_inventory"], counts);
    assert_eq!(run["model"], NATIVE_MODEL);
    assert!(run["provider"].is_null());
    assert_eq!(run["estimated_cost_usd"], 0.001);
    let inspection = unit_command(
        &repo,
        0,
        "unit-result",
        &unit_args,
        &["--run", run["run_id"].as_str().unwrap()],
    );
    assert_eq!(inspection["consistency"], "current");
    assert_eq!(inspection["result"]["runtime"]["adapter"], "claude_code");
    assert_eq!(inspection["result"]["runtime"]["native_inventory"], counts);
    assert_eq!(fs::read_to_string(marker).unwrap().lines().count(), 2);
    let rows = fs::read_dir(repo.root().join(".git/.revkit/metrics"))
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            (path.extension().is_some_and(|ext| ext == "json"))
                .then(|| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap())
        })
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["adapter"], "claude_code");
    assert_eq!(row["harness"], "claude");
    assert_eq!(row["harness_version"], "2.1.339");
    assert_eq!(row["selected_model"], NATIVE_MODEL);
    assert!(row["selected_provider"].is_null() && row["observed_provider"].is_null());
    assert_eq!(row["usage"]["input_tokens"], 40);
    assert!(row["reported_cost"].is_null());
    assert_eq!(row["estimated_cost"], 0.001);
}

#[test]
fn native_claude_initialization_reports_each_failed_field_without_values() {
    let repo = Repo::new();
    repo.write("display.py", "label = 'before'\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("display.py", "label = 'after'\n");
    repo.checkpoint("head");
    let args = [
        "review",
        "--base",
        "main",
        "--profile",
        "native",
        "--trusted-local",
        "--no-metrics",
    ];
    let completion = verdicts(&[clean("display.py")]);
    // Positive control with the built-in metadata observed in the offline
    // 2.1.337 loopback run, not merely empty agent and plugin lists.
    native_settings(&repo, &native_fixture(&repo, "builtin_init", &completion));
    let control = native_cli(&repo, 0, &args, false);
    assert_eq!(control["coverage"]["display.py"], "settled_no_findings");
    let empty_arrays = ["tools", "mcp_servers", "additional_directories"];
    let inventory = ["agents", "plugins", "skills", "slash_commands"];
    let scalars = ["cwd", "claude_code_version", "permissionMode"];
    for field in empty_arrays.iter().chain(&inventory).chain(&scalars) {
        let variants: &[&str] = if empty_arrays.contains(field) {
            &["missing", "invalid", "nonempty"]
        } else if inventory.contains(field) && *field != "plugins" {
            &["missing", "invalid", "wrong_entry", "empty_entry"]
        } else {
            &["missing", "invalid"]
        };
        for variant in variants {
            let mode = format!("init_{variant}_{field}");
            native_settings(&repo, &native_fixture(&repo, &mode, &completion));
            let report = native_cli(&repo, 3, &args, false);
            let reasons = report["reasons"].to_string();
            assert_eq!(report["coverage"]["display.py"], "unsettled", "{mode}");
            let category = if inventory.contains(field) {
                assert!(report["runtime"]["native_inventory"].is_null());
                "initial context metadata:"
            } else {
                "initial isolation metadata:"
            };
            assert!(
                reasons.contains(&format!("{category} {field} ")),
                "{mode}: {reasons}"
            );
            assert_eq!(reasons.matches(category).count(), 1, "{mode}: {reasons}");
            assert!(
                !report.to_string().contains("private-init-field-canary"),
                "{mode}"
            );
        }
    }
    native_settings(&repo, &native_fixture(&repo, "init_multiple", &completion));
    let report = native_cli(&repo, 3, &args, false);
    let reasons = report["reasons"].to_string();
    assert_eq!(report["coverage"]["display.py"], "unsettled");
    for field in ["tools", "mcp_servers", "permissionMode"] {
        assert!(
            reasons.contains(&format!("initial isolation metadata: {field} ")),
            "{reasons}"
        );
    }
    assert_eq!(reasons.matches("initial isolation metadata:").count(), 3);
    assert!(!report.to_string().contains("private-init-field-canary"));
    for mode in [
        "plugin_entry_type",
        "plugin_missing_fields",
        "plugin_wrong_fields",
        "plugin_empty_fields",
    ] {
        native_settings(&repo, &native_fixture(&repo, mode, &completion));
        let report = native_cli(&repo, 3, &args, false);
        assert_eq!(report["coverage"]["display.py"], "unsettled", "{mode}");
        assert!(report["runtime"]["native_inventory"].is_null(), "{mode}");
        assert!(
            report["reasons"]
                .to_string()
                .contains("initial context metadata: plugins"),
            "{mode}"
        );
        assert!(
            !report.to_string().contains("private-init-field-canary"),
            "{mode}"
        );
    }
}

#[test]
fn native_claude_completion_accepts_only_complete_json_envelopes() {
    let repo = Repo::new();
    repo.write("display.py", "label = 'before'\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("display.py", "label = 'after'\n");
    repo.checkpoint("head");
    let args = [
        "review",
        "--base",
        "main",
        "--profile",
        "native",
        "--trusted-local",
        "--no-metrics",
    ];
    let completion = verdicts(&[clean("display.py")]);
    for mode in [
        "completion_fenced",
        "completion_tilde_fenced",
        "completion_unlabelled_fenced",
        "completion_crlf_fenced",
        "completion_fence_unknown_plugin",
    ] {
        native_settings(&repo, &native_fixture(&repo, mode, &completion));
        let report = native_cli(&repo, 0, &args, false);
        assert_eq!(
            report["coverage"]["display.py"], "settled_no_findings",
            "{mode}"
        );
        assert_eq!(report["reasons"], json!([]), "{mode}");
        assert!(
            !report.to_string().contains("private-init-field-canary"),
            "{mode}"
        );
    }
    native_settings(
        &repo,
        &native_fixture(&repo, "completion_fence_mismatch", &completion),
    );
    let report = native_cli(&repo, 3, &args, false);
    assert_eq!(report["coverage"]["display.py"], "unsettled");
    assert!(
        report["reasons"]
            .to_string()
            .contains("matching successful terminal result")
    );
    for (mode, label) in [
        (
            "completion_fence_missing_close",
            "response starts with a Markdown code fence",
        ),
        (
            "completion_fence_mixed_close",
            "response starts with a Markdown code fence",
        ),
        (
            "completion_fence_wrong_language",
            "response starts with a Markdown code fence",
        ),
        (
            "completion_fence_trailing_prose",
            "response starts with a Markdown code fence",
        ),
        ("completion_fence_leading_prose", "invalid JSON syntax"),
        (
            "completion_fence_two_values",
            "trailing content after the first JSON value",
        ),
        (
            "completion_fence_two_blocks",
            "trailing content after the first JSON value",
        ),
        (
            "completion_fence_nonobject",
            "response starts with a Markdown code fence",
        ),
        (
            "completion_fence_schema",
            "JSON object does not match the completion schema",
        ),
        ("completion_fence_truncated", "incomplete JSON syntax"),
        (
            "completion_schema",
            "JSON object does not match the completion schema",
        ),
        (
            "completion_nonobject",
            "top-level JSON value is not an object",
        ),
        ("completion_truncated", "incomplete JSON syntax"),
        ("completion_prose", "invalid JSON syntax"),
        (
            "completion_trailing",
            "trailing content after the first JSON value",
        ),
    ] {
        native_settings(&repo, &native_fixture(&repo, mode, &completion));
        let report = native_cli(&repo, 3, &args, false);
        assert_eq!(report["coverage"]["display.py"], "unsettled", "{mode}");
        assert_eq!(report["findings"], json!([]), "{mode}");
        assert_eq!(
            report["reasons"],
            json!([format!("Invalid typed review completion: {label}")]),
            "{mode}"
        );
        assert!(
            !report.to_string().contains("private-completion-canary"),
            "{mode}"
        );
    }
}

#[test]
fn native_claude_refuses_unconfirmed_isolation_terminal_identity_and_coverage() {
    let repo = Repo::new();
    repo.write("display.py", "label = 'before'\n");
    repo.write("title.py", "title = 'before'\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("display.py", "label = 'after'\n");
    repo.write("title.py", "title = 'after'\n");
    repo.checkpoint("head");
    let args = [
        "review",
        "--base",
        "main",
        "--profile",
        "native",
        "--trusted-local",
        "--timeout-seconds",
        "1",
        "--no-metrics",
    ];
    let complete = verdicts(&[finding("display.py", "a1"), clean("title.py")]);
    for (mode, diagnostic) in [
        ("missing", "did not report a terminal result"),
        ("failed", "reported a terminal error"),
        ("tool_use", "unsupported assistant content"),
        ("ambient_tools", "initial isolation metadata: tools"),
        ("terminal_isolation", "terminal isolation metadata"),
        ("policy_refusal", "terminal isolation metadata"),
        (
            "version_mismatch",
            "claude_code_version did not match the locally observed version",
        ),
        ("wrong_model", "assistant model did not match"),
        ("wrong_init_model", "initial model did not match"),
        ("terminal_only", "did not report an assistant model"),
        ("malformed", "invalid or out-of-order event stream"),
        ("thinking_invalid", "invalid or out-of-order event stream"),
        ("thinking_extra", "invalid or out-of-order event stream"),
        ("thinking_session", "invalid or out-of-order event stream"),
        ("unknown_assistant_error", "unclassified assistant error"),
        ("nonzero", "exited unsuccessfully"),
        ("timeout", "execution timeout"),
    ] {
        native_settings(&repo, &native_fixture(&repo, mode, &complete));
        let result = native_cli(&repo, 3, &args, false);
        assert_eq!(result["status"], "incomplete", "{mode}");
        assert_eq!(result["coverage"]["display.py"], "unsettled", "{mode}");
        assert_eq!(result["coverage"]["title.py"], "unsettled", "{mode}");
        assert_eq!(result["findings"].as_array().unwrap().len(), 1, "{mode}");
        let reasons = result["reasons"].to_string();
        assert!(reasons.contains(diagnostic), "{mode}: {reasons}");
        assert!(!reasons.contains("private-native-error-canary"), "{mode}");
        assert!(
            !result.to_string().contains("private-counter-canary"),
            "{mode}"
        );
    }
    for (mode, known_error) in [("synthetic", false), ("authentication_error", true)] {
        native_settings(&repo, &native_fixture(&repo, mode, &complete));
        let result = native_cli(&repo, 3, &args, false);
        let reasons = result["reasons"].to_string();
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["coverage"]["display.py"], "unsettled");
        assert_eq!(result["coverage"]["title.py"], "unsettled");
        assert_eq!(result["findings"], json!([]));
        assert!(result["model"].is_null());
        assert!(result["usage"].is_null());
        assert!(reasons.contains("synthetic assistant model"), "{reasons}");
        assert!(
            reasons.contains("assistant model did not match"),
            "{reasons}"
        );
        assert!(reasons.contains("reported a terminal error"), "{reasons}");
        assert!(reasons.contains("exited unsuccessfully"), "{reasons}");
        assert_eq!(
            reasons.contains("reported an authentication error"),
            known_error
        );
        assert!(!reasons.contains("isolation metadata"), "{reasons}");
        assert!(!result.to_string().contains("private-native-error-canary"));
    }
    native_settings(
        &repo,
        &native_fixture(&repo, "authentication_error", &complete),
    );
    let unit_args = ["--base", "main", "--path", "display.py"];
    let unit_plan = unit_command(&repo, 0, "unit-plan", &unit_args, &[]);
    let unit = native_cli(
        &repo,
        3,
        &[
            &["unit-review"][..],
            &unit_args,
            &[
                "--profile",
                "native",
                "--trusted-local",
                "--unit-sha256",
                unit_plan["unit_sha256"].as_str().unwrap(),
            ],
        ]
        .concat(),
        false,
    );
    assert_eq!(unit["status"], "incomplete");
    assert_eq!(unit["evidence"]["coverage"]["display.py"], "unsettled");
    assert!(
        unit["evidence"]["reasons"]
            .to_string()
            .contains("reported an authentication error")
    );
    let inspection = unit_command(
        &repo,
        3,
        "unit-result",
        &unit_args,
        &["--run", unit["run_id"].as_str().unwrap()],
    );
    assert_eq!(inspection["result"], unit);
    assert!(
        !inspection
            .to_string()
            .contains("private-native-error-canary")
    );
    native_settings(
        &repo,
        &native_fixture(&repo, "complete", &verdicts(&[clean("display.py")])),
    );
    let result = native_cli(&repo, 3, &args, false);
    assert_eq!(result["coverage"]["title.py"], "unsettled");
    let marker = repo.root().join(".git/native-launches");
    let launches = fs::read(&marker).unwrap();
    let nested = native_cli(&repo, 6, &args, true);
    assert_eq!(nested["status"], "unavailable");
    assert!(
        nested["reasons"]
            .to_string()
            .contains("independent invocation without detected machine-managed settings")
    );
    native_settings(&repo, &native_fixture(&repo, "version_invalid", &complete));
    let invalid = native_cli(&repo, 6, &args, false);
    assert_eq!(invalid["status"], "unavailable");
    assert!(
        invalid["reasons"]
            .to_string()
            .contains("Could not identify the native Claude Code version")
    );
    assert!(!invalid.to_string().contains("private-version-canary"));
    native_settings(&repo, &repo.root().join(".git/missing-native"));
    assert_eq!(native_cli(&repo, 6, &args, false)["status"], "unavailable");
    assert_eq!(fs::read(marker).unwrap(), launches);
}

#[test]
fn native_claude_cancellation_cannot_settle_terminal_text() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let repo = Repo::new();
    repo.write("display.py", "label = 'before'\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("display.py", "label = 'after'\n");
    repo.checkpoint("head");
    native_settings(
        &repo,
        &native_fixture(&repo, "cancel", &verdicts(&[finding("display.py", "a1")])),
    );
    let marker = repo.root().join(".git/native-ready");
    let mut child = isolated_command(env!("CARGO_BIN_EXE_revkit"))
        .current_dir(repo.root())
        .env("HOME", repo.root().join(".git"))
        .env("NATIVE_READY", &marker)
        // Only our scripted executable is selectable; simulate external terminal.
        .env_remove("CLAUDECODE")
        .args([
            "review",
            "--base",
            "main",
            "--profile",
            "native",
            "--trusted-local",
            "--no-metrics",
            "--format",
            "json",
            "--timeout-seconds",
            "10",
            "--context",
            "diff",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let pid = loop {
        if let Ok(text) = fs::read_to_string(&marker)
            && let Ok(pid) = text.trim().parse::<libc::pid_t>()
        {
            break pid;
        }
        if start.elapsed() > Duration::from_secs(5) || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("scripted native reviewer did not start");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "incomplete");
    assert_eq!(result["coverage"]["display.py"], "unsettled");
    assert_eq!(result["findings"].as_array().unwrap().len(), 1);
    assert!(result["reasons"].to_string().contains("operator interrupt"));
}

/// A repository whose change is only understood by reading an unchanged
/// file, with entries the reviewer must not be given.
fn repository_with_withheld_entries() -> Repo {
    let repo = Repo::new();
    repo.write(
        ".revkit/config.toml",
        "version=1\n[scope]\ndeny=['secrets/**']\n",
    );
    repo.write(
        "display.py",
        "from lib.limits import LIMIT\nshown = LIMIT\n",
    );
    repo.write("lib/limits.py", "LIMIT = 3\n");
    repo.write("secrets/token.txt", "withheld canary\n");
    repo.write(".env", "secret canary\n");
    repo.write("big.bin", &"x".repeat(1_048_577));
    symlink("lib/limits.py", repo.root().join("link.py")).unwrap();
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write(
        "display.py",
        "from lib.limits import LIMIT\nshown = LIMIT + 2\n",
    );
    repo.checkpoint("head");
    repo
}

#[test]
fn repository_context_preview_bounds_git_output_and_cleans_up_after_interrupt() {
    let repo = repository_with_withheld_entries();
    let tmp = repo.root().join(".git/preview-tmp");
    fs::create_dir(&tmp).unwrap();
    let real_path = std::env::var_os("PATH").unwrap();
    let fake_git = repo.runner(
        "git",
        r#"
export PATH="$REVKIT_TEST_REAL_PATH"
if [ "$REVKIT_TEST_STAGE" = export ] && [ "$4" = cat-file ] && [ "$5" = --batch ]; then
    IFS= read -r first || exit 60
    printf '%s\n' "$first" | git "$@" || exit 61
    # The exporter asks for a second blob only after writing the first file.
    IFS= read -r second || exit 62
    (sleep 5; : > "$REVKIT_TEST_STALL_COMPLETED") &
    helper=$!
    kill -"$REVKIT_TEST_SIGNAL" "$PPID" || exit 63
    wait "$helper"
    exit
fi
case "$REVKIT_TEST_STAGE:$4:${5-}" in
    cleanup:rev-parse:--verify)
        case "${7-}" in
            *'^{tree}')
                for tree in "$TMPDIR"/.tmp*/tree; do
                    [ -f "$tree/display.py" ] || continue
                    # A non-directory at the owned path forces an explicit
                    # cleanup error even when the test runs as root.
                    scratch=${tree%/tree}
                    mv "$scratch" "$TMPDIR/displaced" || exit 64
                    : > "$scratch" || exit 65
                    break
                done
                ;;
        esac
        ;;
    warning:cat-file:blob|oversized:cat-file:blob)
        for tree in "$TMPDIR"/.tmp*/tree; do
            [ -d "$tree" ] || continue
            : > "$REVKIT_TEST_BLOB_ATTEMPTED"
            printf 'Git warning during the preview blob read\n' >&2
            if [ "$REVKIT_TEST_STAGE" = oversized ]; then
                printf 'extra stdout'
            fi
            break
        done
        ;;
esac
stall=no
case "$REVKIT_TEST_STAGE:$4:${5-}" in
    withheld-diff:diff-tree:-r|withheld-size:cat-file:-s|withheld-blob:cat-file:blob)
        stall=yes
        ;;
    tree-id:rev-parse:--verify)
        case "${7-}" in *'^{tree}') stall=yes ;; esac
        ;;
esac
if [ "$stall" = yes ]; then
    for tree in "$TMPDIR"/.tmp*/tree; do
        [ -d "$tree" ] || continue
        if [ "$REVKIT_TEST_STAGE" = tree-id ] && [ ! -f "$tree/display.py" ]; then
            continue
        fi
        kill -"$REVKIT_TEST_SIGNAL" "$PPID" || exit 63
        # Correct cancellation stops this child before the lookup can return.
        sleep 5
        : > "$REVKIT_TEST_STALL_COMPLETED"
        break
    done
fi
exec git "$@"
"#,
    );
    let path = std::env::join_paths(
        std::iter::once(fake_git.parent().unwrap().to_path_buf())
            .chain(std::env::split_paths(&real_path)),
    )
    .unwrap();
    let stall_completed = repo.root().join(".git/stall-completed");
    let blob_attempted = repo.root().join(".git/blob-attempted");
    let run = |stage, signal| {
        isolated_command(env!("CARGO_BIN_EXE_revkit"))
            .args([
                "plan",
                "--base",
                "main",
                "--context",
                "repository",
                "--format",
                "json",
            ])
            .current_dir(repo.root())
            .env("HOME", repo.root().join(".git"))
            .env("TMPDIR", &tmp)
            .env("PATH", &path)
            .env("REVKIT_TEST_REAL_PATH", &real_path)
            .env("REVKIT_TEST_STAGE", stage)
            .env("REVKIT_TEST_SIGNAL", signal)
            .env("REVKIT_TEST_STALL_COMPLETED", &stall_completed)
            .env("REVKIT_TEST_BLOB_ATTEMPTED", &blob_attempted)
            .output()
            .unwrap()
    };
    let output = run("warning", "");
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert!(blob_attempted.exists());
    let preview: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        preview["repository_context_preview"]["paths"],
        json!([".revkit/config.toml", "display.py", "lib/limits.py"])
    );
    assert!(fs::read_dir(&tmp).unwrap().next().is_none());

    let output = run("oversized", "");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("output limit"),
        "{error}"
    );
    assert!(fs::read_dir(&tmp).unwrap().next().is_none());

    for (stage, signal) in [
        ("withheld-diff", "TERM"),
        ("withheld-size", "TERM"),
        ("withheld-blob", "TERM"),
        ("export", "INT"),
        ("export", "TERM"),
        ("tree-id", "INT"),
    ] {
        let output = run(stage, signal);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{stage}/{signal}: {output:?}"
        );
        let error: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("interrupted"),
            "{stage}/{signal}: {error}"
        );
        assert!(
            fs::read_dir(&tmp).unwrap().next().is_none(),
            "{stage}/{signal}"
        );
        assert!(
            !stall_completed.exists(),
            "{stage}/{signal}: Git was allowed to finish"
        );
    }

    let output = run("cleanup", "");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("could not remove repository context preview scratch"),
        "{error}"
    );
    assert!(tmp.join("displaced/tree/display.py").is_file());
}

/// A scripted OMP reviewer that probes its working directory, reports the
/// given tool calls the way OMP does and returns `completion`.
fn repository_stub(
    repo: &Repo,
    probes: &str,
    calls: &[(&str, Value)],
    completion: &Value,
) -> PathBuf {
    let mut events = String::new();
    for (index, (tool, args)) in calls.iter().enumerate() {
        let id = format!("call-{index}");
        let request = json!({"role":"assistant","stopReason":"toolUse","usage":{"input":100,"output":5},
            "content":[{"type":"toolCall","id":id,"name":tool,"arguments":args}]});
        for event in [
            json!({"type":"message_end","message":request}),
            json!({"type":"tool_execution_start","toolName":tool,"toolCallId":id,"args":args}),
            json!({"type":"tool_execution_end","toolName":tool,"toolCallId":id,"isError":false}),
            json!({"type":"turn_end","message":request,"toolResults":[{"toolCallId":id}]}),
        ] {
            events.push_str(&event.to_string());
            events.push('\n');
        }
    }
    let answer = json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop",
        "model":"scripted-model","usage":{"input":200,"output":7},
        "content":[{"type":"text","text":completion.to_string()}]}});
    repo.runner(
        "repository-reviewer",
        &format!(
            r#"
case " $* " in
  *' --no-tools --tools=read,grep,glob '*) ;;
  *) exit 61 ;;
esac
{probes}
cat <<'EVENTS'
{events}{answer}
{{"type":"agent_end","isTerminal":true}}
EVENTS
"#
        ),
    )
}

#[test]
fn repository_context_shows_the_reviewer_the_committed_head_without_withheld_paths() {
    let repo = repository_with_withheld_entries();
    // The export comes from the commit, not from the checkout beside it.
    repo.write("lib/limits.py", "LIMIT = 9\n");
    repo.write("untracked.py", "checkout-only canary\n");
    let tree = repo.git(&["rev-parse", "HEAD^{tree}"]);
    let head = repo.git(&["rev-parse", "HEAD"]);
    let compare = ["plan", "--base", "main", "--head", &head];
    let plan = repo.cli(0, &[&compare[..], &["--format", "json"]].concat());
    let diff = repo.cli(
        0,
        &[&compare[..], &["--context", "diff", "--format", "json"]].concat(),
    );
    assert_eq!(diff, plan);
    let mut preview = repo.cli(
        0,
        &[
            &compare[..],
            &["--context", "repository", "--format", "json"],
        ]
        .concat(),
    );
    let export = preview
        .as_object_mut()
        .unwrap()
        .remove("repository_context_preview")
        .unwrap();
    assert_eq!(preview, plan);
    assert_eq!(
        export,
        json!({"tree":tree,"paths":[".revkit/config.toml","display.py","lib/limits.py"],"omitted_files":4})
    );
    let text = repo.cli_stdout(0, &[&compare[..], &["--context", "repository"]].concat());
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains(&format!(
        "Repository context: tree {tree}; 3 exported files, 4 omitted.\n  \".revkit/config.toml\"\n  \"display.py\"\n  \"lib/limits.py\"\n"
    )));
    assert!(!text.contains("LIMIT = 3"));
    assert!(!text.contains("checkout-only canary"));

    let completion = verdicts(&[clean("display.py")]);
    let stub = repository_stub(
        &repo,
        r#"
[ ! -e .git ] || exit 62
[ "$(find . -type f | LC_ALL=C sort)" = './.revkit/config.toml
./display.py
./lib/limits.py' ] || exit 69
grep -q 'LIMIT = 3' lib/limits.py || exit 70
! grep -q 'LIMIT = 9' lib/limits.py || exit 78
grep -q 'LIMIT + 2' display.py || exit 71
[ ! -e secrets ] || exit 72
[ ! -e .env ] || exit 73
[ ! -e big.bin ] || exit 74
[ ! -e link.py ] && [ ! -L link.py ] || exit 75
prompt=$(cat)
case "$prompt" in *'The working directory holds the committed head'*) ;; *) exit 76 ;; esac
case "$prompt" in *'Do not use tools'*) exit 77 ;; esac
"#,
        &[
            ("read", json!({"path":"lib/limits.py"})),
            ("grep", json!({"pattern":"LIMIT","path":"."})),
        ],
        &completion,
    );
    let report = repo.review(0, &stub, &["--context", "repository"]);
    assert_eq!(report["status"], "clean");
    let mut context = report["repository_context"].clone();
    let request = context["request_sha256"].take();
    assert_eq!(request.as_str().map(str::len), Some(64));
    assert_eq!(
        context,
        json!({"tree":tree,"request_sha256":null,"exported_files":3,"omitted_files":4,
            "tool_calls":2,"denied_tool_calls":0})
    );
    // Each tool round is its own request; the report sums them once.
    assert_eq!(report["usage"], json!({"input":400,"output":17}));

    let receipt = repo.cli_stdout(
        0,
        &[
            "receipt",
            "export",
            "--run",
            report["run_id"].as_str().unwrap(),
        ],
    );
    let evidence: Value = serde_json::from_slice(&receipt).unwrap();
    assert_eq!(evidence["evidence"]["repository_context"]["tree"], tree);
    repo.write(".git/receipt.json", std::str::from_utf8(&receipt).unwrap());
    let verify = [
        "verify",
        "--base",
        "main",
        "--receipt",
        ".git/receipt.json",
        "--format",
        "json",
    ];
    assert_eq!(repo.cli(0, &verify)["status"], "current");
    // A receipt that names another tree, or another request, does not describe
    // this review. Each forgery carries a correct evidence digest, so it is the
    // comparison with the committed inputs that refuses it.
    let text = std::str::from_utf8(&receipt).unwrap();
    let (prefix, rest) = text.split_once("\"evidence\":").unwrap();
    let (recorded, _) = rest.rsplit_once(",\"evidence_sha256\":").unwrap();
    for (field, value) in [
        ("tree", tree.as_str()),
        ("request", request.as_str().unwrap()),
    ] {
        let forged = recorded.replacen(value, &"0".repeat(value.len()), 1);
        assert_ne!(forged, recorded, "{field}");
        let digest: String = <sha2::Sha256 as sha2::Digest>::digest(forged.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        repo.write(
            ".git/receipt.json",
            &format!("{prefix}\"evidence\":{forged},\"evidence_sha256\":\"{digest}\"}}"),
        );
        let refused = repo.cli(4, &verify);
        assert_eq!(refused["status"], "stale", "{field}");
        assert_eq!(
            refused["reason"], "Receipt does not match the intended committed inputs",
            "{field}"
        );
    }

    // OMP stays diff-only unless asked: no tools and an empty directory.
    let answer = json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop",
        "content":[{"type":"text","text":completion.to_string()}]}});
    let plain = repo.runner(
        "diff-reviewer",
        &format!(
            r#"
case " $* " in *' --tools='*) exit 61 ;; esac
[ -z "$(ls -A)" ] || exit 62
case "$(cat)" in *'Do not use tools'*) ;; *) exit 63 ;; esac
cat <<'EVENTS'
{answer}
{{"type":"agent_end","isTerminal":true}}
EVENTS
"#
        ),
    );
    let report = repo.review(0, &plain, &[]);
    assert_eq!(report["status"], "clean");
    assert!(report.get("repository_context").is_none());
}

#[test]
fn repository_context_fails_closed_when_omp_reports_a_call_outside_the_tree() {
    let repo = repository_with_withheld_entries();
    let completion = verdicts(&[clean("display.py")]);
    for (tool, args) in [
        ("read", json!({"path":"/etc/hosts"})),
        ("read", json!({"path":"../outside"})),
        ("read", json!({"path":"https://example.com/?q=1"})),
        ("grep", json!({"pattern":"token","path":"lib;/etc"})),
        // OMP rewrites these before resolving them.
        ("read", json!({"path":"www.example.com/?q=1"})),
        ("read", json!({"path":"@/etc/hosts"})),
        ("grep", json!({"pattern":"token","path":"lib,/etc"})),
        ("glob", json!({"path":"{lib,/etc}/*"})),
        ("bash", json!({"command":"ls"})),
        ("write", json!({"path":"display.py","content":"x"})),
    ] {
        let stub = repository_stub(&repo, "", &[(tool, args.clone())], &completion);
        let report = repo.review(3, &stub, &["--context", "repository"]);
        assert_eq!(report["status"], "incomplete", "{tool} {args}");
        assert!(
            report["reasons"]
                .to_string()
                .contains("outside the exported repository tree"),
            "{tool} {args}: {}",
            report["reasons"]
        );
    }
}

#[test]
fn repository_context_keeps_withheld_content_back_under_any_name() {
    let repo = Repo::new();
    repo.write(
        ".revkit/config.toml",
        "version=1\n[scope]\ndeny=['secrets/**']\n",
    );
    repo.write("display.py", "shown = 1\n");
    repo.write(".env", "secret canary\n");
    repo.write("secrets/token.txt", "withheld canary\n");
    repo.write("docs/token-copy.txt", "withheld canary\n");
    // An empty withheld file must not take every empty file with it.
    repo.write("secrets/.keep", "");
    repo.write("lib/__init__.py", "");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("display.py", "shown = 2\n");
    // The plan hides a secret file under its new name; so must the export.
    repo.git(&["mv", ".env", "settings.cfg"]);
    repo.checkpoint("head");

    let stub = repository_stub(
        &repo,
        r#"
grep -q 'shown = 2' display.py || exit 70
[ ! -e settings.cfg ] || exit 80
[ ! -e docs/token-copy.txt ] || exit 81
[ -e lib/__init__.py ] || exit 82
! grep -rq canary . || exit 83
"#,
        &[],
        &verdicts(&[clean("display.py")]),
    );
    let report = repo.review(0, &stub, &["--context", "repository"]);
    assert_eq!(report["status"], "clean");
    assert_eq!(report["repository_context"]["exported_files"], 3);
    assert_eq!(report["repository_context"]["omitted_files"], 4);
}

/// A scripted native CLI for repository reviews: the read-only tools, one
/// tool round, then the completion.
fn native_repository_fixture(repo: &Repo, mode: &str, completion: &Value) -> PathBuf {
    let tools = if mode == "ambient_tools" {
        json!(["Bash", "Glob", "Grep", "Read", "StructuredOutput"])
    } else {
        json!(["Glob", "Grep", "Read", "StructuredOutput"])
    };
    let init = json!({
        "type":"system","subtype":"init","session_id":"stub-session","cwd":"$PWD",
        "tools":tools,"mcp_servers":[],"skills":[],"slash_commands":[],"agents":[],
        "plugins":[],"additional_directories":[],"claude_code_version":"2.1.339",
        "permissionMode":"dontAsk","model":NATIVE_MODEL
    });
    let (tool, input) = match mode {
        "bash" => ("Bash", json!({"command":"ls"})),
        "outside" | "refused" => ("Read", json!({"file_path":"/etc/hosts"})),
        _ => ("Read", json!({"file_path":"$PWD/lib/limits.py"})),
    };
    let turn = |id: &str, content: Value| {
        json!({"type":"assistant","session_id":"stub-session","parent_tool_use_id":null,
            "message":{"id":id,"role":"assistant","model":NATIVE_MODEL,"content":[content]}})
    };
    let call = turn(
        "stub-turn-1",
        json!({"type":"tool_use","id":"stub-call","name":tool,"input":input}),
    );
    // A refused call returns the refusal, never file contents.
    let outcome = if mode == "refused" {
        json!({"type":"tool_result","tool_use_id":"stub-call","is_error":true,
            "content":"/etc/hosts is outside the working directory; --restricted confines the file tools to it."})
    } else {
        json!({"type":"tool_result","tool_use_id":"stub-call","content":"LIMIT = 3"})
    };
    let returned = json!({"type":"user","session_id":"stub-session","parent_tool_use_id":null,
        "message":{"role":"user","content":[outcome]}});
    let refusal = if mode == "refused" {
        json!({"type":"system","subtype":"permission_denied","session_id":"stub-session",
            "tool_name":"Read","tool_use_id":"stub-call"})
        .to_string()
    } else {
        String::new()
    };
    // Prose around the answer is ignored: the structured result is the answer.
    // The harness then reminds the reviewer to submit it.
    let prose = format!(
        "{}\n{}",
        turn(
            "stub-turn-2",
            json!({"type":"text","text":"I found no defects. Here is the result."}),
        ),
        json!({"type":"user","session_id":"stub-session","parent_tool_use_id":null,
            "isSynthetic":true,"message":{"role":"user","content":[{"type":"text",
            "text":"[structured-output-enforce] You MUST call the StructuredOutput tool to complete this request. Call this tool now."}]}})
    );
    let structured = mode != "unstructured";
    let answer = turn(
        "stub-turn-3",
        if structured {
            json!({"type":"tool_use","id":"stub-answer","name":"StructuredOutput","input":completion})
        } else {
            json!({"type":"text","text":completion.to_string()})
        },
    );
    let denials = if mode == "refused" {
        json!([{"tool_name":"Read","tool_use_id":"stub-call"}])
    } else {
        json!([])
    };
    let result = json!({
        "type":"result","session_id":"stub-session","subtype":"success","is_error":false,
        "stop_reason":if structured { "tool_use" } else { "end_turn" },
        "terminal_reason":"completed","num_turns":2,
        "structured_output":if structured { completion.clone() } else { Value::Null },
        // With a structured result the terminal text is only the reviewer's prose.
        "result":if structured { "I found no defects.".to_owned() } else { completion.to_string() },
        "permission_denials":denials,
        "subagent_stats":{"spawned":0},"safety_stops":0,
        "usage":{"input_tokens":40,"output_tokens":11}
    });
    repo.runner(
        "offline-native-repository-claude",
        &format!(
            r#"
if [ "$#" = 1 ] && [ "$1" = "--version" ]; then
  echo '2.1.339 (Claude Code)'
  exit 0
fi
expect() {{ [ "$1" = "$2" ] || exit 60; }}
expect "$7" --restricted; expect "$8" --tools; expect "$9" 'Read,Grep,Glob'
expect "${{10}}" --json-schema; case "${{11}}" in *'"anchor_id"'*) ;; *) exit 60 ;; esac
expect "${{12}}" --permission-mode; expect "${{13}}" dontAsk
expect "${{14}}" --append-system-prompt; expect "${{16}}" --model
expect "${{17}}" {NATIVE_MODEL}
[ "$#" -eq 17 ] || exit 61
[ ! -e .git ] || exit 62
request=$(cat) || exit 63
case "$request" in *'"assigned_paths":["display.py"]'*) ;; *) exit 63 ;; esac
case "$request" in *'-shown = LIMIT\n'*'+shown = LIMIT + 2\n'*) ;; *) exit 63 ;; esac
grep -q 'LIMIT = 3' lib/limits.py || exit 70
[ ! -e secrets ] || exit 72
cat <<EVENTS
{init}
{call}
EVENTS
cat <<'EVENTS'
{refusal}
{returned}
{prose}
{answer}
{result}
EVENTS
"#
        ),
    )
}

#[test]
fn native_claude_reads_the_repository_by_default_and_fails_closed_outside_it() {
    let repo = repository_with_withheld_entries();
    let completion = verdicts(&[clean("display.py")]);
    let args = [
        "review",
        "--base",
        "main",
        "--profile",
        "native",
        "--trusted-local",
        "--no-metrics",
    ];
    let run = |mode: &str, code: i32| {
        native_settings(&repo, &native_repository_fixture(&repo, mode, &completion));
        native_run(&repo, code, &args, false)
    };

    let report = run("settled", 0);
    assert_eq!(report["status"], "clean");
    assert_eq!(report["runtime"]["adapter"], "claude_code");
    assert_eq!(report["repository_context"]["exported_files"], 3);
    assert_eq!(report["repository_context"]["omitted_files"], 4);
    assert_eq!(report["repository_context"]["tool_calls"], 1);
    assert_eq!(report["repository_context"]["denied_tool_calls"], 0);

    // The harness refused the read outside the tree: nothing was disclosed.
    let report = run("refused", 0);
    assert_eq!(report["status"], "clean");
    assert_eq!(report["repository_context"]["tool_calls"], 0);
    assert_eq!(report["repository_context"]["denied_tool_calls"], 1);

    for (mode, reason) in [
        ("outside", "without a recorded refusal"),
        ("bash", "other than the read-only file tools"),
        (
            "ambient_tools",
            "tools must be exactly the read-only file tools",
        ),
        // A reviewer that only writes its answer has not submitted one.
        (
            "unstructured",
            "did not finish with a matching successful terminal result",
        ),
    ] {
        let report = run(mode, 3);
        assert_eq!(report["status"], "incomplete", "{mode}");
        assert!(
            report["reasons"].to_string().contains(reason),
            "{mode}: {}",
            report["reasons"]
        );
    }
}

fn automatic_repo(paths: &[&str], check: bool) -> Repo {
    let repo = Repo::new();
    let mut policy = "[limits]\nmax_files=1\n".to_owned();
    if check {
        policy.push_str(&format!(
            "[tiers]\nhigh=['a.txt']\n[checks]\ncount=\"grep -qx after-a.txt a.txt && echo checked >> '{}'\"\n",
            repo.root().join(".git/check-count").display()
        ));
    }
    repo.write(".revkit/config.toml", &policy);
    for path in paths {
        repo.write(path, &format!("before-{path}\n"));
    }
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    for path in paths {
        repo.write(path, &format!("after-{path}\n"));
    }
    repo.checkpoint("head");
    repo
}

fn omp_completion(completion: &Value, terminal: bool) -> String {
    let message = json!({"type":"message_end","message":{
        "role":"assistant","stopReason":"stop","model":"scripted-model",
        "provider":"fixture-observed","usage":{"input":420,"output":25,"cost":{"total":0.125}},
        "content":[{"type":"text","text":completion.to_string()}]}});
    format!(
        "cat <<'EVENTS'\n{message}\n{{\"type\":\"agent_end\",\"isTerminal\":{terminal},\"yielded\":true}}\nEVENTS\n"
    )
}

fn automatic_runner(repo: &Repo, responses: &[String]) -> PathBuf {
    let mut script = r#"
dir=$(dirname -- "$0")
n=1
while [ -e "$dir/request-$n" ]; do n=$((n+1)); done
cat > "$dir/request-$n" || exit 61
case "$n" in
"#
    .to_owned();
    for (index, response) in responses.iter().enumerate() {
        script.push_str(&format!("{})\n{response}\n;;\n", index + 1));
    }
    script.push_str("*) exit 99;;\nesac\n");
    repo.runner("automatic-reviewer", &script)
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(bytes))
}

fn read_request(repo: &Repo, number: usize) -> Vec<u8> {
    fs::read(repo.root().join(format!(".git/request-{number}"))).unwrap()
}

fn request_json(bytes: &[u8]) -> Value {
    let (_, projection) = std::str::from_utf8(bytes)
        .unwrap()
        .split_once("\n{")
        .unwrap();
    serde_json::from_str(&format!("{{{projection}")).unwrap()
}

fn save_receipt(repo: &Repo, report: &Value) -> Vec<u8> {
    let bytes = repo.cli_stdout(
        0,
        &[
            "receipt",
            "export",
            "--run",
            report["run_id"].as_str().unwrap(),
        ],
    );
    fs::write(repo.root().join(".git/automatic-receipt.json"), &bytes).unwrap();
    bytes
}

fn verify_automatic_receipt(repo: &Repo, code: i32, extra: &[&str]) -> Value {
    let args = [
        "verify",
        "--base",
        "main",
        "--receipt",
        ".git/automatic-receipt.json",
        "--format",
        "json",
    ];
    repo.cli(code, &[&args[..], extra].concat())
}

#[test]
fn automatic_review_settles_disjoint_units_and_verifies_findings_or_clean_receipts() {
    for findings in [true, false] {
        let repo = automatic_repo(&["a.txt", "b.txt"], true);
        let plan = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
        assert_eq!(plan["input_binding"]["capacity_version"], 1);
        assert!(plan["input_binding"]["prompt_sha256"].is_null());
        assert_eq!(plan["admission"]["status"], "admitted");
        assert_eq!(plan["capacity"]["unassigned_selected_paths"], json!([]));
        let units = plan["capacity"]["units"].as_array().unwrap();
        assert_eq!(units.len(), 2);
        let paths = ["a.txt", "b.txt"];
        let responses: Vec<_> = paths
            .iter()
            .map(|path| {
                let row = if findings {
                    finding(path, "a2")
                } else {
                    clean(path)
                };
                omp_completion(&verdicts(&[row]), true)
            })
            .collect();
        let runner = automatic_runner(&repo, &responses);
        let code = if findings { 2 } else { 0 };
        let status = if findings { "findings" } else { "clean" };
        let report = repo.review(code, &runner, &["--run-checks", "--context", "diff"]);
        assert_eq!(report["status"], status);
        assert_eq!(report["input_binding"], plan["input_binding"]);
        assert_eq!(report["checks"][0]["status"], "passed");
        assert_eq!(
            fs::read_to_string(repo.root().join(".git/check-count")).unwrap(),
            "checked\n"
        );
        let runs = report["unit_runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2);
        for (index, path) in paths.iter().enumerate() {
            let bytes = read_request(&repo, index + 1);
            let request = request_json(&bytes);
            assert_eq!(request["assigned_paths"], json!([path]));
            assert_eq!(request["patches"].as_array().unwrap().len(), 1);
            assert_eq!(request["patches"][0]["path"], *path);
            assert_eq!(units[index]["paths"], json!([path]));
            assert_eq!(units[index]["prompt_sha256"], sha256(&bytes));
            assert_eq!(
                runs[index],
                json!({
                    "paths":[path], "status":status, "request_sha256":sha256(&bytes),
                    "model":"scripted-model", "provider":"fixture-observed",
                    "usage":{"input":420,"output":25},"estimated_cost_usd":0.125
                })
            );
            assert_eq!(
                report["coverage"][path],
                if findings {
                    "settled_with_findings"
                } else {
                    "settled_no_findings"
                }
            );
        }
        assert!(!repo.root().join(".git/request-3").exists());
        assert_eq!(report["usage"], json!({"input":840,"output":50}));
        assert_eq!(report["estimated_cost_usd"], 0.25);
        let evidence = report["findings"].as_array().unwrap();
        assert_eq!(evidence.len(), if findings { 2 } else { 0 });
        if findings {
            for (item, path) in evidence.iter().zip(paths) {
                assert_eq!(item["path"], path);
                assert_eq!(item["line"], 1);
                assert_eq!(item["excerpt"], format!("after-{path}"));
                assert_eq!(item["commit"], plan["comparison"]["head"]);
            }
            assert_ne!(evidence[0]["id"], evidence[1]["id"]);
        }
        let bytes = save_receipt(&repo, &report);
        let receipt: Value = serde_json::from_slice(&bytes).unwrap();
        for (unit, run) in receipt["evidence"]["units"]
            .as_array()
            .unwrap()
            .iter()
            .zip(runs)
        {
            assert_eq!(
                unit,
                &json!({"paths":run["paths"],"status":run["status"],"request_sha256":run["request_sha256"]})
            );
        }
        assert_eq!(receipt["evidence"]["units"].as_array().unwrap().len(), 2);
        let verified = verify_automatic_receipt(&repo, code, &[]);
        assert_eq!(
            verified["status"],
            if findings { "findings" } else { "current" }
        );
        // Verification does not re-run the check.
        assert_eq!(
            fs::read_to_string(repo.root().join(".git/check-count")).unwrap(),
            "checked\n"
        );
        if findings {
            let text = std::str::from_utf8(&bytes).unwrap();
            let (prefix, rest) = text.split_once("\"evidence\":").unwrap();
            let (recorded, _) = rest.rsplit_once(",\"evidence_sha256\":").unwrap();
            let request_digest = runs[0]["request_sha256"].as_str().unwrap();
            for forged in [
                recorded.replacen(request_digest, &"0".repeat(64), 1),
                recorded.replacen("\"paths\":[\"a.txt\"]", "\"paths\":[\"b.txt\"]", 1),
            ] {
                assert_ne!(forged, recorded);
                repo.write(
                    ".git/automatic-receipt.json",
                    &format!(
                        "{prefix}\"evidence\":{forged},\"evidence_sha256\":\"{}\"}}",
                        sha256(forged.as_bytes())
                    ),
                );
                let refused = verify_automatic_receipt(&repo, 4, &[]);
                assert_eq!(refused["status"], "stale");
                assert!(
                    refused["reason"]
                        .as_str()
                        .unwrap()
                        .contains("unit evidence")
                );
            }
        }
    }
}

#[test]
fn automatic_review_stops_after_a_later_incomplete_malformed_or_unavailable_unit() {
    for mode in ["incomplete", "malformed", "unavailable"] {
        let repo = automatic_repo(&["a.txt", "b.txt", "c.txt"], false);
        let mut first = omp_completion(&verdicts(&[clean("a.txt")]), true);
        let second = match mode {
            "incomplete" => omp_completion(&json!({"complete":false,"verdicts":[]}), true),
            "malformed" => "echo 'not JSON'".to_owned(),
            "unavailable" => {
                // The configured executable vanishes after the admitted first
                // session, so the second cannot launch at all.
                first.push_str("rm \"$0\"\n");
                "exit 99".to_owned()
            }
            _ => unreachable!(),
        };
        let runner = automatic_runner(&repo, &[first, second]);
        let report = repo.review(3, &runner, &[]);
        assert_eq!(report["status"], "incomplete", "{mode}");
        assert_eq!(
            report["coverage"],
            json!({
                "a.txt":"settled_no_findings","b.txt":"unsettled","c.txt":"unsettled"
            }),
            "{mode}"
        );
        let runs = report["unit_runs"].as_array().unwrap();
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0]["status"], "clean");
        assert_eq!(runs[1]["paths"], json!(["b.txt"]));
        assert_eq!(
            runs[1]["status"],
            if mode == "unavailable" {
                "unavailable"
            } else {
                "incomplete"
            }
        );
        assert!(runs[1]["request_sha256"].is_string());
        assert_eq!(
            runs[2],
            json!({
                "paths":["c.txt"],"status":null,"request_sha256":null,
                "model":null,"provider":null,"usage":null
            })
        );
        assert_eq!(
            repo.root().join(".git/request-2").exists(),
            mode != "unavailable"
        );
        assert!(!repo.root().join(".git/request-3").exists());
        let bytes = save_receipt(&repo, &report);
        let receipt: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            receipt["evidence"]["units"][2],
            json!({
                "paths":["c.txt"],"status":null,"request_sha256":null
            })
        );
        let verified = verify_automatic_receipt(&repo, 3, &[]);
        assert_eq!(verified["status"], "incomplete");
        assert_eq!(verified["recorded_status"], "incomplete");
    }
}

#[test]
fn automatic_review_identity_drift_preserves_findings_without_settling_paths() {
    let repo = automatic_repo(&["a.txt", "b.txt", "c.txt"], false);
    let first = omp_completion(&verdicts(&[finding("b.txt", "a2")]), true);
    // First run anchors evidence on b.txt while all units settle.
    let runner = automatic_runner(
        &repo,
        &[
            omp_completion(&verdicts(&[clean("a.txt")]), true),
            first,
            omp_completion(&verdicts(&[clean("c.txt")]), true),
            omp_completion(&verdicts(&[clean("a.txt")]), true),
            omp_completion(&verdicts(&[clean("b.txt")]), true)
                .replace("scripted-model", "changed-model"),
            omp_completion(&verdicts(&[clean("a.txt")]), true),
            omp_completion(&verdicts(&[finding("b.txt", "a2")]), true)
                .replace("scripted-model", "changed-model"),
        ],
    );
    let before = repo.review(2, &runner, &[]);
    let after = repo.review(3, &runner, &[]);
    assert_eq!(
        after["coverage"],
        json!({"a.txt":"settled_no_findings","b.txt":"unsettled","c.txt":"unsettled"})
    );
    assert_eq!(after["unit_runs"][1]["status"], "incomplete");
    assert_eq!(after["unit_runs"][1]["model"], "changed-model");
    assert_eq!(after["unit_runs"][1]["estimated_cost_usd"], 0.125);
    assert!(after["estimated_cost_usd"].is_null());
    assert!(after["unit_runs"][2]["status"].is_null());
    let compare = repo.cli(
        0,
        &[
            "lifecycle",
            "--before",
            before["run_id"].as_str().unwrap(),
            "--after",
            after["run_id"].as_str().unwrap(),
            "--format",
            "json",
        ],
    );
    assert_ne!(
        compare["entries"][0]["observation"],
        "absent_on_covered_path"
    );
    save_receipt(&repo, &after);
    assert_eq!(
        verify_automatic_receipt(&repo, 3, &[])["status"],
        "incomplete"
    );

    // An anchored finding from the changed-identity unit is still partial evidence.
    let partial = repo.review(3, &runner, &[]);
    assert_eq!(partial["coverage"]["b.txt"], "unsettled");
    assert_eq!(partial["findings"][0]["path"], "b.txt");
    assert_eq!(partial["findings"][0]["id"], before["findings"][0]["id"]);
    save_receipt(&repo, &partial);
    assert_eq!(
        verify_automatic_receipt(&repo, 3, &[])["status"],
        "incomplete"
    );
}

#[test]
fn automatic_review_omits_unknown_aggregate_usage_counters_in_reports_and_metrics() {
    let repo = automatic_repo(&["a.txt", "b.txt"], false);
    let first = omp_completion(&verdicts(&[clean("a.txt")]), true);
    let second = omp_completion(&verdicts(&[clean("b.txt")]), true);
    let partial = second
        .replace("\"input\":420,", "")
        .replace("\"output\":25", "\"output\":0")
        .replace("\"total\":0.125", "\"total\":0");
    let runner = automatic_runner(&repo, &[first.clone(), second, first, partial]);
    let complete = repo.review(0, &runner, &[]);
    assert_eq!(complete["usage"], json!({"input":840,"output":50}));
    assert_eq!(complete["estimated_cost_usd"], 0.25);
    let report = repo.review(0, &runner, &[]);
    assert_eq!(report["usage"], json!({"output":25}));
    assert!(report["estimated_cost_usd"].is_null());
    assert_eq!(
        report["unit_runs"][0]["usage"],
        json!({"input":420,"output":25})
    );
    assert_eq!(report["unit_runs"][1]["usage"], json!({"output":0}));
    let summary = repo.cli(0, &["metrics", "show", "--format", "json"]);
    assert_eq!(
        summary["estimated_cost"],
        json!({"usd":0.25,"estimated_attempts":1,"unknown_attempts":1})
    );
    let usage = &summary["usage"];
    assert_eq!(
        usage["input"],
        json!({"reported_sum":840,"reported_attempts":1,"unknown_attempts":1})
    );
    assert_eq!(
        usage["output"],
        json!({"reported_sum":75,"reported_attempts":2,"unknown_attempts":0})
    );
}

#[test]
fn lifecycle_rejects_saved_coverage_without_matching_unit_request_evidence() {
    let repo = automatic_repo(&["a.txt", "b.txt"], false);
    let runner = automatic_runner(
        &repo,
        &[
            omp_completion(&verdicts(&[finding("a.txt", "a2")]), true),
            omp_completion(&verdicts(&[clean("b.txt")]), true),
            omp_completion(&verdicts(&[clean("a.txt")]), true),
            omp_completion(&verdicts(&[clean("b.txt")]), true),
        ],
    );
    let before = repo.review(2, &runner, &[]);
    let after = repo.review(0, &runner, &[]);
    let id = after["run_id"].as_str().unwrap();
    let path = repo.root().join(format!(".git/revkit/{id}.json"));
    let original = fs::read(&path).unwrap();
    let args = [
        "lifecycle",
        "--before",
        before["run_id"].as_str().unwrap(),
        "--after",
        id,
        "--format",
        "json",
    ];
    assert_eq!(
        repo.cli(0, &args)["entries"][0]["observation"],
        "absent_on_covered_path"
    );
    for mutation in [
        "missing",
        "mismatched",
        "reordered",
        "not_run",
        "contradictory_coverage",
    ] {
        let mut saved: Value = serde_json::from_slice(&original).unwrap();
        match mutation {
            "missing" => saved["unit_runs"][0]["request_sha256"] = Value::Null,
            "mismatched" => saved["unit_runs"][0]["request_sha256"] = json!("0".repeat(64)),
            "reordered" => saved["unit_runs"].as_array_mut().unwrap().swap(0, 1),
            "not_run" => {
                saved["unit_runs"][0]["status"] = Value::Null;
                saved["unit_runs"][0]["request_sha256"] = Value::Null;
                saved["coverage"]["a.txt"] = json!("unsettled");
            }
            "contradictory_coverage" => saved["coverage"]["a.txt"] = json!("unsettled"),
            _ => unreachable!(),
        }
        fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        assert_eq!(repo.cli(1, &args)["kind"], "error", "{mutation}");
    }
}

#[test]
fn automatic_review_uses_one_deadline_and_never_restarts_the_clock_for_later_units() {
    let repo = automatic_repo(&["a.txt", "b.txt", "c.txt"], false);
    let responses: Vec<_> = ["a.txt", "b.txt"]
        .iter()
        .map(|path| {
            format!(
                "sleep 2\n{}",
                omp_completion(&verdicts(&[clean(path)]), true)
            )
        })
        .collect();
    let runner = automatic_runner(&repo, &responses);
    let report = repo.review(3, &runner, &["--timeout-seconds", "3"]);
    assert_eq!(report["unit_runs"][0]["status"], "clean");
    assert_eq!(report["unit_runs"][1]["status"], "incomplete");
    assert_eq!(report["unit_runs"][2]["status"], Value::Null);
    assert!(
        report["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| { reason.as_str().unwrap().contains("timeout") })
    );
    assert_eq!(
        report["coverage"],
        json!({
            "a.txt":"settled_no_findings","b.txt":"unsettled","c.txt":"unsettled"
        })
    );
    assert!(!repo.root().join(".git/request-3").exists());
}

#[test]
fn automatic_review_accepts_a_budget_above_the_old_maximum_and_default_quiet_sessions() {
    let repo = automatic_repo(&["a.txt", "b.txt"], false);
    let first = format!(
        "sleep 0.1\n{}",
        omp_completion(&verdicts(&[clean("a.txt")]), true)
    );
    let second = format!(
        "sleep 0.1\n{}",
        omp_completion(&verdicts(&[clean("b.txt")]), true)
    );
    let runner = automatic_runner(&repo, &[first.clone(), second.clone(), first, second]);
    for args in [&[][..], &["--timeout-seconds", "1800"][..]] {
        let report = repo.review(0, &runner, args);
        assert_eq!(
            report["coverage"],
            json!({"a.txt":"settled_no_findings","b.txt":"settled_no_findings"})
        );
        save_receipt(&repo, &report);
        assert_eq!(verify_automatic_receipt(&repo, 0, &[])["status"], "current");
    }
}

#[test]
fn automatic_review_inactivity_timeout_preserves_findings_and_stops_later_units() {
    let repo = automatic_repo(&["a.txt", "b.txt", "c.txt"], false);
    let first = omp_completion(&verdicts(&[finding("a.txt", "a2")]), true);
    let pid_file = repo.root().join(".git/descendant");
    let second = format!(
        "{}\nsleep 10 &\necho $! > {}\nwait",
        omp_completion(&verdicts(&[finding("b.txt", "a2")]), true),
        shell_quote(&pid_file)
    );
    let runner = automatic_runner(&repo, &[first, second]);
    let report = repo.review(3, &runner, &["--idle-timeout-seconds", "1"]);
    assert_descendant_stopped(&pid_file);
    assert_eq!(
        report["coverage"],
        json!({"a.txt":"settled_with_findings","b.txt":"unsettled","c.txt":"unsettled"})
    );
    assert_eq!(report["findings"].as_array().unwrap().len(), 2);
    assert!(report["reasons"].as_array().unwrap().iter().any(|reason| {
        reason
            .as_str()
            .unwrap()
            .contains("output inactivity timeout")
    }));
    assert!(report["unit_runs"][2]["status"].is_null());
    assert!(!repo.root().join(".git/request-3").exists());
    save_receipt(&repo, &report);
    assert_eq!(
        verify_automatic_receipt(&repo, 3, &[])["status"],
        "incomplete"
    );
}

#[test]
fn automatic_review_completes_when_diagnostic_reader_disconnects_or_stops_draining() {
    use std::io::{ErrorKind, Write};
    use std::os::fd::AsRawFd;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    for blocked in [false, true] {
        let repo = automatic_repo(&["a.txt", "b.txt"], false);
        let first = format!(
            "while [ ! -e \"$dir/release-review\" ]; do sleep 0.05; done\n{}",
            omp_completion(&verdicts(&[clean("a.txt")]), true)
        );
        let runner = automatic_runner(
            &repo,
            &[first, omp_completion(&verdicts(&[clean("b.txt")]), true)],
        );
        let (reader, mut writer) = std::io::pipe().unwrap();
        let mut reader = Some(reader);
        let mut child = isolated_command(env!("CARGO_BIN_EXE_revkit"))
            .current_dir(repo.root())
            .env("HOME", repo.root().join(".git"))
            .args([
                "review",
                "--base",
                "main",
                "--trusted-local",
                "--harness",
                runner.to_str().unwrap(),
                "--model",
                "fixture/model",
                "--format",
                "json",
                "--timeout-seconds",
                "10",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::from(writer.try_clone().unwrap()))
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !repo.root().join(".git/request-1").exists() {
            if start.elapsed() > Duration::from_secs(5) || child.try_wait().unwrap().is_some() {
                let _ = child.kill();
                let _ = child.wait();
                panic!("first review unit did not start");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if blocked {
            // Fill the connected pipe while the first reviewer waits, then
            // restore blocking mode before allowing the second unit to start.
            let fd = writer.as_raw_fd();
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            assert!(flags >= 0);
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
                0
            );
            for bytes in [&[b'x'; 4096][..], &b"x"[..]] {
                loop {
                    match writer.write(bytes) {
                        Ok(n) => assert!(n > 0),
                        Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                        Err(error) => panic!("could not fill diagnostic pipe: {error}"),
                    }
                }
            }
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) }, 0);
        } else {
            drop(reader.take());
        }
        repo.write(".git/release-review", "");
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(5) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("diagnostic sink blocked review completion");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0), "blocked={blocked}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            report["coverage"],
            json!({"a.txt":"settled_no_findings","b.txt":"settled_no_findings"})
        );
        save_receipt(&repo, &report);
        assert_eq!(verify_automatic_receipt(&repo, 0, &[])["status"], "current");
    }
}

#[test]
fn automatic_review_retains_the_full_denominator_when_the_eight_unit_budget_is_exhausted() {
    let paths = [
        "a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt", "g.txt", "h.txt", "i.txt",
    ];
    let repo = automatic_repo(&paths, false);
    let plan = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    assert_eq!(plan["unit"], json!(paths));
    assert_eq!(plan["capacity"]["units"].as_array().unwrap().len(), 8);
    assert_eq!(
        plan["capacity"]["unassigned_selected_paths"],
        json!(["i.txt"])
    );
    assert_eq!(plan["review_readiness"]["model_admitted_paths"], 8);
    assert_eq!(plan["review_readiness"]["selected_not_admitted"], 1);
    assert!(
        plan["admission"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("unit_budget"))
    );
    let responses: Vec<_> = paths[..8]
        .iter()
        .map(|path| {
            let row = if *path == "a.txt" {
                finding(path, "a2")
            } else {
                clean(path)
            };
            omp_completion(&verdicts(&[row]), true)
        })
        .collect();
    let report = repo.review(3, &automatic_runner(&repo, &responses), &[]);
    assert_eq!(report["unit_runs"].as_array().unwrap().len(), 8);
    assert_eq!(report["coverage"].as_object().unwrap().len(), 9);
    for path in &paths[..8] {
        assert_eq!(
            report["coverage"][path],
            if *path == "a.txt" {
                "settled_with_findings"
            } else {
                "settled_no_findings"
            }
        );
    }
    assert_eq!(report["coverage"]["i.txt"], "unsettled");
    assert!(!repo.root().join(".git/request-9").exists());
    save_receipt(&repo, &report);
    assert_eq!(
        verify_automatic_receipt(&repo, 3, &[])["status"],
        "incomplete"
    );
    let run = report["run_id"].as_str().unwrap();
    let id = report["findings"][0]["id"].as_str().unwrap();
    let waived = repo.cli(
        0,
        &[
            "disposition",
            "record",
            "--base",
            "main",
            "--run",
            run,
            "--finding",
            id,
            "--kind",
            "waiver",
            "--reason",
            "Reviewed by maintainer",
            "--approved-by",
            "Fixture",
            "--authorized",
            "--format",
            "json",
        ],
    );
    assert_eq!(waived["observation"]["status"], "current");
    let saved = repo.cli(
        0,
        &[
            "disposition",
            "show",
            "--base",
            "main",
            "--run",
            run,
            "--finding",
            id,
            "--format",
            "json",
        ],
    );
    assert_eq!(saved["observations"][0]["status"], "current");
}

#[test]
fn review_timeout_does_not_include_trusted_checks() {
    let repo = Repo::new();
    repo.write(".revkit/config.toml", "[checks]\nslow='sleep 2'\n");
    repo.write("a.py", "before = 1\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("a.py", "after = 2\n");
    repo.checkpoint("head");
    let runner = automatic_runner(&repo, &[omp_completion(&verdicts(&[clean("a.py")]), true)]);
    let report = repo.review(0, &runner, &["--run-checks", "--timeout-seconds", "1"]);
    assert_eq!(report["checks"][0]["status"], "passed");
    assert_eq!(report["coverage"]["a.py"], "settled_no_findings");
}

#[test]
fn requirements_overhead_and_legacy_limits_are_explicit() {
    let repo = Repo::new();
    repo.write(".revkit/config.toml", "[limits]\nmax_prompt_bytes=10000\n");
    repo.write("a.py", "before = 1\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    repo.write("a.py", "after = 2\n");
    repo.checkpoint("head");
    let requirements = "r".repeat(10000);
    let plan = repo.cli(
        0,
        &[
            "plan",
            "--base",
            "main",
            "--requirements",
            &requirements,
            "--format",
            "json",
        ],
    );
    assert_eq!(plan["capacity"]["units"], json!([]));
    assert_eq!(
        plan["capacity"]["unassigned_selected_paths"],
        json!(["a.py"])
    );
    assert!(
        plan["admission"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("requirements_byte_limit"))
    );
    let runner = automatic_runner(&repo, &[]);
    let report = repo.review(3, &runner, &["--requirements", &requirements]);
    assert_eq!(report["coverage"]["a.py"], "unsettled");
    assert!(!repo.root().join(".git/request-1").exists());

    repo.git(&["checkout", "-q", "main"]);
    for (config, expected) in [
        ("[limits]\n", true),
        ("[limits]\nmax_prompt_bytes=200000\n", false),
    ] {
        repo.write(".revkit/config.toml", config);
        let base = repo.checkpoint("trusted byte policy");
        let doctor = repo.cli(
            0,
            &[
                "doctor",
                "--base",
                &base,
                "--harness",
                runner.to_str().unwrap(),
                "--format",
                "json",
            ],
        );
        assert_eq!(doctor["legacy_unit_limits_supported"], expected);
    }
}

#[test]
fn whole_review_transports_large_utf8_requests_and_accepts_new_requirements_budget() {
    let repo = Repo::new();
    repo.write("base.txt", "unchanged\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "change"]);
    let contents = format!("{}\n", "δ".repeat(58)).repeat(1100);
    repo.write("large.txt", &contents);
    repo.checkpoint("head");
    let requirements = format!("Preserve the exact Unicode text: {}\n", "é".repeat(4500));
    assert!(requirements.len() > 8 * 1024);
    let plan = repo.cli(
        0,
        &[
            "plan",
            "--base",
            "main",
            "--requirements",
            &requirements,
            "--format",
            "json",
        ],
    );
    assert_eq!(plan["admission"]["status"], "admitted");
    let planned_bytes = plan["capacity"]["units"][0]["admission"]["prompt_bytes"]
        .as_u64()
        .unwrap();
    assert!(planned_bytes > 128 * 1024 && planned_bytes <= 160 * 1024);
    let runner = automatic_runner(
        &repo,
        &[omp_completion(&verdicts(&[clean("large.txt")]), true)],
    );
    let report = repo.review(
        0,
        &runner,
        &["--requirements", &requirements, "--context", "diff"],
    );
    let captured = read_request(&repo, 1);
    assert_eq!(captured.len() as u64, planned_bytes);
    let request = request_json(&captured);
    assert_eq!(request["requirements"], requirements);
    assert_eq!(request["assigned_paths"], json!(["large.txt"]));
    assert_eq!(report["unit_runs"][0]["request_sha256"], sha256(&captured));
    assert_eq!(plan["input_binding"]["prompt_sha256"], sha256(&captured));
    assert_eq!(report["coverage"]["large.txt"], "settled_no_findings");
    save_receipt(&repo, &report);
    assert_eq!(
        verify_automatic_receipt(&repo, 0, &["--requirements", &requirements])["status"],
        "current"
    );
    let legacy = repo.cli(
        1,
        &[
            "unit-plan",
            "--base",
            "main",
            "--path",
            "large.txt",
            "--requirements",
            &requirements,
            "--format",
            "json",
        ],
    );
    assert!(
        legacy["error"]["message"]
            .as_str()
            .unwrap()
            .contains("8 KiB")
    );
    let too_many = "é".repeat(32 * 1024 + 1);
    let refused = repo.cli(
        1,
        &[
            "plan",
            "--base",
            "main",
            "--requirements",
            &too_many,
            "--format",
            "json",
        ],
    );
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("64 KiB")
    );
}

#[test]
fn check_evidence_is_explicit_exact_and_keeps_portable_receipts_private() {
    let repo = Repo::new();
    repo.write(
        ".revkit/config.toml",
        "[checks]\nfunctional='sh verify.sh'\n",
    );
    repo.write("value.py", "VALUE = 1\n");
    repo.write(
        "verify.sh",
        "grep -qx 'VALUE = 1' value.py || { printf 'functional mismatch: expected 1\\n' >&2; exit 1; }\n",
    );
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "feature"]);
    repo.write("value.py", "VALUE = 2\n");
    let head = repo.checkpoint("head");
    // A dirty checkout would pass the check, but the pinned committed head fails.
    repo.write("value.py", "VALUE = 1\n");
    let plain = repository_stub(
        &repo,
        r#"
set -- revkit-check-evidence-*.json
[ ! -e "$1" ] || exit 71
case "$(cat)" in *'check-observation file'*) exit 72;; esac
"#,
        &[],
        &verdicts(&[clean("value.py")]),
    );
    let report = repo.review(5, &plain, &["--run-checks", "--context", "repository"]);
    assert_eq!(report["checks"][0]["status"], "failed");
    assert!(report["checks"][0].get("diagnostics").is_none());
    assert!(report["repository_context"].get("check_evidence").is_none());

    let captured = repo.root().join(".git/observed-check-evidence.json");
    let reader = repository_stub(
        &repo,
        &format!(
            r#"
set -- revkit-check-evidence-*.json
[ "$#" -eq 1 ] && [ -f "$1" ] || exit 73
grep -q 'functional mismatch: expected 1' "$1" || exit 74
grep -q '"head":"{head}"' "$1" || exit 75
grep -q 'VALUE = 2' value.py || exit 76
cp "$1" {} || exit 77
case "$(cat)" in *"Read the additional Revkit check-observation file $1"*) ;; *) exit 78;; esac
"#,
            shell_quote(&captured)
        ),
        &[("grep", json!({"pattern":"functional mismatch","path":"."}))],
        &verdicts(&[finding("value.py", "a2")]),
    );
    let report = repo.review(
        5,
        &reader,
        &[
            "--run-checks",
            "--include-check-evidence",
            "--context",
            "repository",
        ],
    );
    assert_eq!(report["status"], "findings");
    assert_eq!(report["checks"][0]["status"], "failed");
    assert_eq!(report["checks"][0]["exit_code"], 1);
    assert_eq!(
        report["checks"][0]["diagnostics"]["stderr"]["tail"],
        "functional mismatch: expected 1\n"
    );
    let binding = &report["repository_context"]["check_evidence"];
    let observed = fs::read(captured).unwrap();
    let attachment: Value = serde_json::from_slice(&observed).unwrap();
    assert_eq!(attachment["head"], head);
    assert_eq!(attachment["checks"], report["checks"]);
    assert_eq!(binding["sha256"], sha256(&observed));
    assert_eq!(binding["bytes"], observed.len());
    assert_eq!(binding["check_count"], 1);

    let receipt = save_receipt(&repo, &report);
    let portable: Value = serde_json::from_slice(&receipt).unwrap();
    assert_eq!(
        portable["evidence"]["repository_context"]["check_evidence"],
        *binding
    );
    assert!(!String::from_utf8_lossy(&receipt).contains("functional mismatch"));
    assert!(
        portable["evidence"]["checks"][0]
            .get("diagnostics")
            .is_none()
    );
    assert_eq!(
        verify_automatic_receipt(&repo, 5, &[])["status"],
        "checks_failed"
    );

    // A changed attachment digest cannot be hidden merely by rehashing the
    // unsigned receipt: the exact unit request still binds the original.
    let text = std::str::from_utf8(&receipt).unwrap();
    let (prefix, rest) = text.split_once("\"evidence\":").unwrap();
    let (recorded, _) = rest.rsplit_once(",\"evidence_sha256\":").unwrap();
    let forged = recorded.replacen(binding["sha256"].as_str().unwrap(), &"0".repeat(64), 1);
    repo.write(
        ".git/automatic-receipt.json",
        &format!(
            "{prefix}\"evidence\":{forged},\"evidence_sha256\":\"{}\"}}",
            sha256(forged.as_bytes())
        ),
    );
    assert_eq!(verify_automatic_receipt(&repo, 4, &[])["status"], "stale");

    let mut modified = report.clone();
    modified["checks"][0]["diagnostics"]["stderr"]["tail"] = json!("altered");
    repo.write(
        &format!(".git/revkit/{}.json", report["run_id"].as_str().unwrap()),
        &modified.to_string(),
    );
    repo.cli_stdout(
        1,
        &[
            "receipt",
            "export",
            "--run",
            report["run_id"].as_str().unwrap(),
        ],
    );
}

#[test]
fn check_evidence_bounds_diagnostic_tails_and_marks_unavailable_output() {
    let repo = Repo::new();
    repo.write(
        ".revkit/config.toml",
        r#"[checks]
binary = "printf '%5000s' ''; printf '\\377END'"
oversized = "head -c 1048577 /dev/zero"
"#,
    );
    repo.write("value.py", "VALUE = 1\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "feature"]);
    repo.write("value.py", "VALUE = 2\n");
    repo.checkpoint("head");
    let stub = repository_stub(
        &repo,
        r#"
set -- revkit-check-evidence-*.json
[ "$#" -eq 1 ] && [ -f "$1" ] || exit 71
grep -q '"lossy_utf8":true' "$1" || exit 72
grep -q '"status":"unavailable"' "$1" || exit 73
cat >/dev/null
"#,
        &[],
        &verdicts(&[clean("value.py")]),
    );
    let report = repo.review(
        5,
        &stub,
        &[
            "--run-checks",
            "--include-check-evidence",
            "--context",
            "repository",
        ],
    );
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks[0]["name"], "binary");
    assert_eq!(checks[0]["status"], "passed");
    let preview = &checks[0]["diagnostics"]["stdout"];
    assert_eq!(preview["captured_bytes"], 5004);
    assert_eq!(preview["omitted_prefix_bytes"], 908);
    assert_eq!(preview["lossy_utf8"], true);
    assert!(preview["tail"].as_str().unwrap().ends_with("\u{fffd}END"));
    assert_eq!(checks[1]["name"], "oversized");
    assert_eq!(checks[1]["status"], "unavailable");
    assert!(checks[1]["reason"].as_str().is_some());
    assert!(checks[1].get("diagnostics").is_none());
    save_receipt(&repo, &report);
    assert_eq!(
        verify_automatic_receipt(&repo, 5, &[])["status"],
        "checks_failed"
    );
}

#[test]
fn check_evidence_is_shared_once_across_units_and_verified_offline() {
    let repo = automatic_repo(&["a.txt", "b.txt"], true);
    let responses: Vec<_> = ["a.txt", "b.txt"]
        .iter()
        .map(|path| {
            format!(
                r#"
set -- revkit-check-evidence-*.json
[ "$#" -eq 1 ] && [ -f "$1" ] || exit 71
grep -q '"status":"passed"' "$1" || exit 72
grep -q "check-observation file $1" "$dir/request-$n" || exit 73
cp "$1" "$dir/attachment-$n" || exit 74
{}"#,
                omp_completion(&verdicts(&[clean(path)]), true)
            )
        })
        .collect();
    let runner = automatic_runner(&repo, &responses);
    let report = repo.review(
        0,
        &runner,
        &[
            "--run-checks",
            "--include-check-evidence",
            "--context",
            "repository",
        ],
    );
    let first = fs::read(repo.root().join(".git/attachment-1")).unwrap();
    assert_eq!(
        first,
        fs::read(repo.root().join(".git/attachment-2")).unwrap()
    );
    assert_eq!(
        report["repository_context"]["check_evidence"]["sha256"],
        sha256(&first)
    );
    assert_eq!(
        report["unit_runs"][0]["request_sha256"],
        sha256(&read_request(&repo, 1))
    );
    assert_eq!(
        report["unit_runs"][1]["request_sha256"],
        sha256(&read_request(&repo, 2))
    );
    assert_eq!(
        fs::read_to_string(repo.root().join(".git/check-count")).unwrap(),
        "checked\n"
    );
    save_receipt(&repo, &report);
    assert_eq!(verify_automatic_receipt(&repo, 0, &[])["status"], "current");
    assert_eq!(
        fs::read_to_string(repo.root().join(".git/check-count")).unwrap(),
        "checked\n"
    );
}

#[test]
fn check_evidence_refuses_missing_authority_or_diff_context_before_checks_run() {
    let repo = automatic_repo(&["a.txt"], true);
    let stub = repo.runner("unexpected-reviewer", "exit 99");
    let args = [
        "review",
        "--base",
        "main",
        "--trusted-local",
        "--harness",
        stub.to_str().unwrap(),
        "--model",
        "fixture/model",
        "--include-check-evidence",
    ];
    repo.cli_stdout(1, &[&args[..], &["--context", "repository"]].concat());
    repo.cli_stdout(
        1,
        &[&args[..], &["--run-checks", "--context", "diff"]].concat(),
    );
    assert!(!repo.root().join(".git/check-count").exists());
}

#[test]
fn check_evidence_with_no_model_request_stays_local() {
    let repo = Repo::new();
    repo.write(
        ".revkit/config.toml",
        "[checks]\ncheck='printf local-observation'\n",
    );
    repo.write("readme.md", "Before\n");
    repo.checkpoint("base");
    repo.git(&["checkout", "-qb", "feature"]);
    repo.write("readme.md", "After\n");
    repo.checkpoint("head");
    let stub = repo.runner("unexpected-model", "exit 99");
    let report = repo.review(
        0,
        &stub,
        &[
            "--run-checks",
            "--include-check-evidence",
            "--context",
            "repository",
        ],
    );
    assert_eq!(report["status"], "checks_only");
    assert_eq!(
        report["checks"][0]["diagnostics"]["stdout"]["tail"],
        "local-observation"
    );
    assert!(report.get("repository_context").is_none());
    let receipt = save_receipt(&repo, &report);
    assert!(!String::from_utf8_lossy(&receipt).contains("local-observation"));
    assert_eq!(verify_automatic_receipt(&repo, 0, &[])["status"], "current");
}

fn observation_document(repo: &Repo) -> Value {
    let plan = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    json!({
        "kind": "operator_observations",
        "schema_version": 1,
        "base": plan["comparison"]["base"],
        "head": plan["comparison"]["head"],
        "observations": [{
            "side": "head",
            "kind": "measured",
            "environment": "isolated browser, 320 px",
            "fixture": "synthetic test account",
            "scenario": "open the menu",
            "claim": "operator-private measurement",
            "limitations": "single viewport; no desktop observation"
        }]
    })
}

#[test]
fn operator_observations_bind_exact_bytes_and_each_request_without_disclosing_receipt_content() {
    let repo = automatic_repo(&["a.txt", "b.txt"], true);
    let document = observation_document(&repo);
    let bytes = serde_json::to_string_pretty(&document).unwrap();
    repo.write(".git/observations.json", &bytes);
    let responses: Vec<_> = ["a.txt", "b.txt"]
        .iter()
        .map(|path| {
            format!(
                r#"
case " $* " in *' --no-tools --tools=read,grep,glob '*) ;; *) exit 70;; esac
set -- revkit-operator-observations-*.json
[ "$#" -eq 1 ] && [ -f "$1" ] || exit 71
cmp "$1" "$dir/observations.json" || exit 72
grep -q "operator-observation file $1" "$dir/request-$n" || exit 73
grep -q "check-observation file" "$dir/request-$n" || exit 74
! grep -q "operator-private measurement" "$dir/request-$n" || exit 75
cp "$1" "$dir/attachment-$n" || exit 76
{}"#,
                omp_completion(&verdicts(&[clean(path)]), true)
            )
        })
        .collect();
    let runner = automatic_runner(&repo, &responses);
    let report = repo.review(
        0,
        &runner,
        &[
            "--context",
            "repository",
            "--observations",
            ".git/observations.json",
            "--run-checks",
            "--include-check-evidence",
        ],
    );
    let binding = &report["repository_context"]["observations"];
    assert_eq!(binding["head"], document["head"]);
    assert_eq!(binding["base"], document["base"]);
    assert_eq!(binding["sha256"], sha256(bytes.as_bytes()));
    assert_eq!(binding["bytes"], bytes.len());
    assert_eq!(binding["observation_count"], 1);
    for number in [1, 2] {
        assert_eq!(
            fs::read(repo.root().join(format!(".git/attachment-{number}"))).unwrap(),
            bytes.as_bytes()
        );
        assert_eq!(
            report["unit_runs"][number - 1]["request_sha256"],
            sha256(&read_request(&repo, number))
        );
    }
    assert!(!report.to_string().contains("operator-private measurement"));
    let receipt = save_receipt(&repo, &report);
    assert!(!String::from_utf8_lossy(&receipt).contains("operator-private measurement"));
    assert_eq!(
        verify_automatic_receipt(&repo, 0, &[])["observation_content"],
        "commitment_only"
    );
    assert_eq!(
        verify_automatic_receipt(&repo, 0, &["--observations", ".git/observations.json"])["observation_content"],
        "matched"
    );
    repo.write(".git/observations.json", &document.to_string());
    assert_eq!(
        verify_automatic_receipt(&repo, 4, &["--observations", ".git/observations.json"])["status"],
        "stale"
    );
    assert_eq!(
        fs::read_to_string(repo.root().join(".git/check-count")).unwrap(),
        "checked\n"
    );
    let text = std::str::from_utf8(&receipt).unwrap();
    let (prefix, rest) = text.split_once("\"evidence\":").unwrap();
    let (recorded, _) = rest.rsplit_once(",\"evidence_sha256\":").unwrap();
    let forged = recorded.replacen(binding["sha256"].as_str().unwrap(), &"0".repeat(64), 1);
    repo.write(
        ".git/automatic-receipt.json",
        &format!(
            "{prefix}\"evidence\":{forged},\"evidence_sha256\":\"{}\"}}",
            sha256(forged.as_bytes())
        ),
    );
    assert_eq!(verify_automatic_receipt(&repo, 4, &[])["status"], "stale");

    fs::write(repo.root().join(".git/automatic-receipt.json"), &receipt).unwrap();
    repo.git(&[
        "commit",
        "--allow-empty",
        "-qm",
        "same tree, different head",
    ]);
    let refused = repo.cli(
        1,
        &[
            "receipt",
            "restamp",
            "--base",
            "main",
            "--receipt",
            ".git/automatic-receipt.json",
            "--format",
            "json",
        ],
    );
    assert_eq!(
        refused["error"]["message"],
        "Operator observations are comparison-specific; a fresh review is required"
    );
    let target = repo.cli(0, &["plan", "--base", "main", "--format", "json"]);
    let mut stamped: Value = serde_json::from_slice(&receipt).unwrap();
    stamped["restamp"] = json!({
        "comparison": target["comparison"],
        "inputs": target["input_binding"]
    });
    repo.write(".git/automatic-receipt.json", &stamped.to_string());
    assert_eq!(
        verify_automatic_receipt(&repo, 4, &[])["reason"],
        "Operator observations are pinned to the original comparison"
    );
}

#[test]
fn operator_observations_are_not_shared_without_an_explicit_flag() {
    let repo = automatic_repo(&["a.txt"], false);
    let document = observation_document(&repo);
    repo.write(".git/observations.json", &document.to_string());
    let runner = repository_stub(
        &repo,
        r#"
set -- revkit-operator-observations-*.json
[ ! -e "$1" ] || exit 71
case "$(cat)" in *'operator-observation file'*) exit 72;; esac
"#,
        &[],
        &verdicts(&[clean("a.txt")]),
    );
    let report = repo.review(0, &runner, &["--context", "repository"]);
    assert!(report["repository_context"].get("observations").is_none());
    save_receipt(&repo, &report);
    assert!(
        verify_automatic_receipt(&repo, 0, &[])
            .get("observation_content")
            .is_none()
    );
    assert_eq!(
        verify_automatic_receipt(&repo, 4, &["--observations", ".git/observations.json"])["reason"],
        "Receipt has no operator observation binding"
    );
}

#[test]
fn operator_observations_reject_invalid_inputs_before_checks_or_model_dispatch() {
    let repo = automatic_repo(&["a.txt"], true);
    let good = observation_document(&repo);
    let marker = repo.root().join(".git/model-called");
    let stub = repo.runner(
        "unexpected-reviewer",
        &format!("touch {}; exit 99", shell_quote(&marker)),
    );
    let args = [
        "review",
        "--base",
        "main",
        "--trusted-local",
        "--harness",
        stub.to_str().unwrap(),
        "--model",
        "fixture/model",
        "--run-checks",
        "--observations",
        ".git/observations.json",
    ];
    repo.write(".git/observations.json", &good.to_string());
    let refusal = repo.cli(
        1,
        &[&args[..], &["--context", "diff", "--format", "json"]].concat(),
    );
    assert_eq!(
        refusal["error"]["message"],
        "--observations requires repository context"
    );
    let mut bad = Vec::new();
    for (field, value, reason) in [
        ("head", json!("not-the-head"), "comparison does not match"),
        ("base", json!(null), "comparison does not match"),
        (
            "schema_version",
            json!(2),
            "Unsupported operator observation",
        ),
        ("observations", json!([]), "between 1 and 64"),
        (
            "observations",
            json!(vec![good["observations"][0].clone(); 65]),
            "between 1 and 64",
        ),
        (
            "unexpected",
            json!(true),
            "Invalid operator observation JSON schema",
        ),
    ] {
        let mut document = good.clone();
        document[field] = value;
        bad.push((document.to_string(), reason));
    }
    for (field, value, reason) in [
        (
            "kind",
            json!("unknown"),
            "Invalid operator observation JSON schema",
        ),
        (
            "side",
            json!("neither"),
            "Invalid operator observation JSON schema",
        ),
        ("environment", json!(" "), "nonblank text"),
        ("fixture", json!("x".repeat(4097)), "nonblank text"),
        (
            "scenario",
            json!({"path":"/some/file"}),
            "Invalid operator observation JSON schema",
        ),
        (
            "claim",
            json!(null),
            "Invalid operator observation JSON schema",
        ),
        ("limitations", json!(""), "nonblank text"),
        (
            "extra",
            json!("unexpected"),
            "Invalid operator observation JSON schema",
        ),
    ] {
        let mut document = good.clone();
        document["observations"][0][field] = value;
        bad.push((document.to_string(), reason));
    }
    let row = &good["observations"][0];
    let positional = json!([
        row["side"],
        row["kind"],
        row["environment"],
        row["fixture"],
        row["scenario"],
        row["claim"],
        row["limitations"]
    ]);
    let mut nested = good.clone();
    nested["observations"] = json!([positional]);
    bad.push((
        nested.to_string(),
        "Invalid operator observation JSON schema",
    ));
    bad.push((
        json!([
            good["kind"],
            good["schema_version"],
            good["base"],
            good["head"],
            good["observations"]
        ])
        .to_string(),
        "Invalid operator observation JSON schema",
    ));
    bad.push(("x".repeat(65537), "exceeds 64 KiB"));
    bad.push(("{".to_owned(), "Invalid operator observation JSON schema"));
    for (invalid, reason) in bad {
        repo.write(".git/observations.json", &invalid);
        let rejected = repo.cli(
            1,
            &[&args[..], &["--context", "repository", "--format", "json"]].concat(),
        );
        assert!(
            rejected["error"]["message"]
                .as_str()
                .unwrap()
                .contains(reason),
            "{rejected}"
        );
    }
    repo.write(".git/real-observations.json", &good.to_string());
    fs::remove_file(repo.root().join(".git/observations.json")).unwrap();
    std::os::unix::fs::symlink(
        "real-observations.json",
        repo.root().join(".git/observations.json"),
    )
    .unwrap();
    let linked = repo.cli(
        1,
        &[&args[..], &["--context", "repository", "--format", "json"]].concat(),
    );
    assert_eq!(
        linked["error"]["message"],
        "Observations must be a regular local file"
    );
    assert!(!repo.root().join(".git/check-count").exists());
    assert!(!marker.exists());
}
