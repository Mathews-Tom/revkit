# Revkit

![Revkit proof sheet: a numbered Git diff and its cited finding](assets/banner.svg)

Review committed changes before you open a pull request. Revkit starts a fresh reviewer session using your OMP or Claude Code installation, checks finding locations against Git, and tells you which files it could review.

## Quickstart

You need Git, stable Rust and [OMP](https://github.com/can1357/oh-my-pi) configured for a model you can use. Review only checkouts you trust and source you are authorized to send to the selected model provider. Revkit is not a sandbox.

```sh
cargo install --locked revkit
revkit --version

# In the Git checkout you want to review:
revkit setup
revkit plan
revkit review
```

`setup` registers a checkout you trust. `plan` previews the comparison and selected paths without starting a reviewer. `review` compares committed `HEAD` to its merge base with the locally known remote default branch. Use `--base main` if you need to choose a base yourself. It ignores uncommitted changes, does not push, and does not run project checks by default.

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
| Standalone Codex CLI | Offline JSONL import via `revkit inspect-result`; Revkit does not launch it. |
| Antigravity | Offline import of a single-turn event stream or final verdict JSON; Revkit does not launch it. |

After `setup` once, switch between registered OMP and Claude Code profiles with `revkit review --profile NAME --context diff`. Keep the same comparison, requirements, and context. See [profile setup and context defaults](docs/user-guide.md#runtime-profiles).

[Offline HTML guide: Use Revkit and Develop Revkit](explainers/overview.html). Clone or download the repository and open `explainers/overview.html` from disk; keep the sibling HTML files together.

[Command reference](https://github.com/Mathews-Tom/revkit/blob/main/docs/user-guide.md) · [Contributing](https://github.com/Mathews-Tom/revkit/blob/main/CONTRIBUTING.md) · [Release verification](https://github.com/Mathews-Tom/revkit/blob/main/docs/release-verification.md) · [License](https://github.com/Mathews-Tom/revkit/blob/main/LICENSE)
