<div align="center">
  <img src="assets/logo.svg" alt="RevKit logo" width="120">
  <h1>
    <img src="assets/title.svg" alt="RevKit" width="350">
  </h1>
</div>

Review committed changes before you open a pull request. RevKit starts a fresh session of your selected reviewer, checks finding locations against Git, and tells you which files it could review.

## Quickstart

You need Git, stable Rust and one supported coding CLI configured for a model you can use. Review only checkouts you trust and source you are authorized to send to the selected model provider. Revkit is not a sandbox.

### Guided setup in 0.7.0

Once 0.7.0 is published, install it from the registry. To try the candidate before publication, [install from a source checkout](docs/user-guide.md#install-and-identify-your-build) instead.

```sh
cargo install --locked --version '=0.7.0' revkit
revkit --version
```

Confirm `revkit setup --help` lists `--guided`. Use the CLI you already have: OMP, Claude Code, standalone Codex or Antigravity. Claude Code users: [identify the full model ID](docs/user-guide.md#guided-setup) before starting. In the Git checkout you want to review, after committing the change:

```sh
revkit setup --guided
revkit doctor
revkit plan --base main
revkit review --base main
```

Choose a profile name, reviewer and model, then inspect the executable and default source context before deciding whether to trust the checkout. Guided setup does not set a global default. For native Claude Code or Codex, start from an independent terminal rather than inside the author session. Setup, doctor and plan do not launch the reviewer or verify model access, billing or entitlement.

`setup` registers a checkout you trust. `plan` previews the committed comparison and selected paths. `review` uses the locally known remote default branch if you omit `--base`; otherwise replace `main` with your intended base ref. It ignores uncommitted changes, does not push, and does not run project checks by default.

On 0.6.0, use `revkit setup` with OMP or [configure a runtime profile](docs/user-guide.md#runtime-profiles) and run `revkit setup --profile NAME` for another harness.

The demo uses a synthetic two-file change and a scripted reviewer.

![RevKit resolves a finding to preview.py line 2 and settles both paths](assets/demo.gif)

## What You Get

- File-and-line findings in the terminal, or `--format json` and `--format sarif` for tooling.
- Coverage for the selected paths, including paths left unsettled. An incomplete review is not a clean review.
- A saved local run (`revkit findings`) and an exportable receipt (`revkit receipt export`). Offline verification checks consistency against committed inputs, not who ran the review or whether its findings are correct.

## Reviewer Routes

| Route | Use it for |
| --- | --- |
| OMP | Live review with the configured model or an explicit selector. |
| Claude Code | Live review with an explicit profile from an independent terminal. |
| Standalone Codex CLI | In 0.6.0, live review with a [local Codex profile](docs/user-guide.md#standalone-codex-and-antigravity-profiles). Repository review checks that Codex can reach Revkit's snapshot reader; it does not exclude other configured MCP servers. |
| Antigravity | In 0.6.0, live review with a [local Antigravity profile](docs/user-guide.md#standalone-codex-and-antigravity-profiles). Repository reads require opt-in and are audited after execution, not confined. |

On `0.5.3`, Codex and Antigravity are offline-import only. Install [0.6.0](https://github.com/Mathews-Tom/revkit/releases/tag/v0.6.0) for live reviews with those profiles, and check `revkit --version` to confirm which build you’re running.

Run `setup` once per trusted checkout. Switch reviewers with `revkit review --base "$BASE" --head "$HEAD_SHA" --context diff --profile NAME`: change only `NAME` to keep the same comparison and context. Choose `--context repository` only when you authorize the selected reviewer to read the committed export, including eligible unchanged files. See [profile setup, model compatibility and context defaults](docs/user-guide.md#runtime-profiles).

## GitHub Actions pilot

The [operator-owned Actions template and guided setup](integrations/github-actions/README.md) can run advisory reviews of private PRs from a separate maintainer-only control repo. Choose direct OpenAI through Codex or explicitly enable OpenRouter Terra through OMP. Findings stay in the control repo; the workflow does not run PR code or write to the target repo.

For advisory Checks on an operator-managed host, see the [self-hosted GitHub worker](docs/user-guide.md#self-hosted-github-advisory-worker). Releases starting with 0.8.0 distribute its setup scripts in a separate, [verifiable worker bundle](docs/release-verification.md#verify-only-the-worker-bundle). Install the Revkit executable separately.

[Offline HTML guide: Use Revkit and Develop Revkit](explainers/overview.html). Clone or download the repository and open `explainers/overview.html` from disk; keep the sibling HTML files together.

[Command reference](https://github.com/Mathews-Tom/revkit/blob/main/docs/user-guide.md) · [North star](docs/north-star.md) · [Contributing](https://github.com/Mathews-Tom/revkit/blob/main/CONTRIBUTING.md) · [Release verification](https://github.com/Mathews-Tom/revkit/blob/main/docs/release-verification.md) · [License](https://github.com/Mathews-Tom/revkit/blob/main/LICENSE)
