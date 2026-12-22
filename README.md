<div align="center">
  <img src="assets/logo.svg" alt="Revkit Logo" width="120">
  <h1>
    <img src="assets/title.svg" alt="Revkit" width="350">
  </h1>
</div>

Review committed changes before you open a pull request. Revkit starts a fresh session of your selected reviewer, checks finding locations against Git, and tells you which files it could review.

## Quickstart

You need Git, stable Rust and one supported coding CLI configured for a model you can use. Review only checkouts you trust and source you are authorized to send to the selected model provider. Revkit is not a sandbox.

### Published 0.6.0

```sh
cargo install --locked revkit
revkit --version

# In the Git checkout you want to review, with a configured OMP installation:
revkit setup
revkit plan
revkit review
```

For a different harness on 0.6.0, [register its runtime profile](docs/user-guide.md#runtime-profiles), then use `revkit setup --profile NAME` in your checkout instead of `revkit setup`.

### Guided setup (unpublished source build)

[Install from a source checkout](docs/user-guide.md#install-and-identify-your-build) and confirm `revkit setup --help` lists `--guided`; the registry package above does not have this option. You only need the CLI you already use: OMP, Claude Code, standalone Codex or Antigravity. In the Git checkout you want to review, after committing the change:

```sh
revkit setup --guided
revkit doctor
revkit plan --base main
revkit review --base main
```

Choose a profile name, reviewer and model, then inspect the executable and default source context before deciding whether to trust the checkout. Guided setup does not set a global default. For native Claude Code or Codex, start from an independent terminal rather than inside the author session. Setup, doctor and plan do not launch the reviewer or verify model access, billing or entitlement.

`setup` registers a checkout you trust. `plan` previews the committed comparison and selected paths. `review` uses the locally known remote default branch if you omit `--base`; otherwise replace `main` with your intended base ref. It ignores uncommitted changes, does not push, and does not run project checks by default.

The demo uses a synthetic two-file change and a scripted reviewer.

![Revkit resolves a finding to preview.py line 2 and settles both paths](assets/demo.gif)

## What You Get

- File-and-line findings in the terminal, or `--format json` and `--format sarif` for tooling.
- Coverage for the selected paths, including paths left unsettled. An incomplete review is not a clean review.
- A saved local run (`revkit findings`) and an exportable receipt (`revkit receipt export`). Offline verification checks consistency against committed inputs, not who ran the review or whether its findings are correct.

## Reviewer Routes

| Route | Use it for |
| --- | --- |
| OMP | Live review; the default quickstart uses OMP. |
| Claude Code | Live review with an explicit profile from an independent terminal. |
| Standalone Codex CLI | In 0.6.0, live review with a [local Codex profile](docs/user-guide.md#standalone-codex-and-antigravity-profiles). Repository review checks that Codex can reach Revkit's snapshot reader; it does not exclude other configured MCP servers. |
| Antigravity | In 0.6.0, live review with a [local Antigravity profile](docs/user-guide.md#standalone-codex-and-antigravity-profiles). Repository reads require opt-in and are audited after execution, not confined. |

On `0.5.3`, Codex and Antigravity are offline-import only. Install [0.6.0](https://github.com/Mathews-Tom/revkit/releases/tag/v0.6.0) for live reviews with those profiles, and check `revkit --version` to confirm which build you’re running.

Run `setup` once per trusted checkout. Switch reviewers with `revkit review --base "$BASE" --head "$HEAD_SHA" --context diff --profile NAME`: change only `NAME` to keep the same comparison and context. Choose `--context repository` only when you authorize the selected reviewer to read the committed export, including eligible unchanged files. See [profile setup, model compatibility and context defaults](docs/user-guide.md#runtime-profiles).

[Offline HTML guide: Use Revkit and Develop Revkit](explainers/overview.html). Clone or download the repository and open `explainers/overview.html` from disk; keep the sibling HTML files together.

[Command reference](https://github.com/Mathews-Tom/revkit/blob/main/docs/user-guide.md) · [North star](docs/north-star.md) · [Contributing](https://github.com/Mathews-Tom/revkit/blob/main/CONTRIBUTING.md) · [Release verification](https://github.com/Mathews-Tom/revkit/blob/main/docs/release-verification.md) · [License](https://github.com/Mathews-Tom/revkit/blob/main/LICENSE)
