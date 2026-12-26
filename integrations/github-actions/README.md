# RevKit GitHub Actions pilot

Run an advisory review of one private pull request from a **separate, private, maintainer-only control repository**. You operate the workflow, runner, credentials, and budget. This is not a hosted service, a managed GitHub App, a required check, or a substitute for human review. It never writes to the target repository.

> **Company accounts on GitHub Free:** Private repositories do not get usable environment secrets or protected environments. This workflow uses Actions **repository secrets** in the control repo. Treat every control-repo writer as trusted with those secrets: someone who can change a workflow may be able to expose them. Anyone who can see the control repo's Actions summaries must be cleared to see target code. If you can't maintain that boundary, don't install the pilot. Don't put the model key in the target repository or substitute a personal login.

## Guided install

Use a trusted copy of this directory containing `setup.py`, `workflow.yml`, `review.py`, `openrouter_smoke.py`, `openrouter_review.py`, and the executable `fixture_codex.py`. On macOS or Linux, install Python 3.11+, Git, and GitHub CLI (`gh`). Use an existing authenticated `github.com` session with admin access to the control repo and read access to the target. The wizard neither asks for credentials nor uses that session for writes.

```sh
python3 /path/to/revkit/integrations/github-actions/setup.py --help
python3 /path/to/revkit/integrations/github-actions/setup.py /path/to/control-checkout
```

Give the physical path of the control checkout root (`pwd -P` in that checkout). The wizard uses the checkout's canonical `github.com` `origin`, checks that the control repo is private and active and you administer it, and verifies its default branch and Actions availability. Then it asks for the private target, allowed base branch, and one approved Codex model ID. Different owners are allowed. It displays the proposed paths, settings, secret scopes and billing; answering `y` writes only the listed local additions. Answering no, leaving the confirmation blank, or closing input before confirmation creates no files and exits nonzero.

The wizard doesn't stage, commit, push, add secrets, or enable live reviews. Re-running with identical files and inputs changes nothing; a changed file (including an already enabled `config.json`), unexpected execute mode, or symlink is a conflict, not something the wizard will overwrite. Inspect any conflict and reconcile it manually. After generation, review the six paths in your checkout—including untracked files—then land the reviewed additions on the control repo's default branch.

## Manual install

1. In the private control repo, confirm admin access, trusted writers, appropriately restricted read access, and Actions enabled. Use an ephemeral GitHub-hosted Linux runner only if company policy permits it. Verify the target is a different active private repo and the chosen base branch exists. Confirm any organization restrictions permit the pinned workflow dependencies and the read-only token described below. Do not weaken organization policy to run the pilot.
2. Copy these paths from this directory into the control checkout. Check all destinations and their parent directories first; don't follow symlinks or overwrite an existing file. Preserve the executable bit on `fixture_codex.py`.

   | From this directory | Into the control checkout |
   | --- | --- |
   | `workflow.yml` | `.github/workflows/revkit-pr-review.yml` |
   | `review.py` | `.revkit-actions/review.py` |
   | `fixture_codex.py` | `.revkit-actions/fixture_codex.py` |
   | `openrouter_smoke.py` | `.revkit-actions/openrouter_smoke.py` |
   | `openrouter_review.py` | `.revkit-actions/openrouter_review.py` |
   | Create using the example below | `.revkit-actions/config.json` |

3. Set the five JSON fields below to your approved values. Use canonical GitHub `OWNER/NAME` for each repo, an exact Git branch name (not `refs/heads/...`), and one Codex model ID your company project can access. The model shown is an example, not an entitlement check. Keep `enabled` false. There are no credentials in this file.

   ```json
   {
     "control_repository": "control-owner/review-control",
     "target_repository": "target-owner/private-source",
     "base_branch": "main",
     "model": "gpt-5.4",
     "enabled": false
   }
   ```

4. Inspect and land the six files on the control repo's default branch. The workflow uses checksummed RevKit `0.7.0`, Codex CLI `0.177.4` for direct OpenAI, and checksummed OMP `19.8.14` for Terra. For an existing install, review the workflow and script changes without replacing `config.json`.

## Verify before sending company code

In the **control repo**, open **Actions**, select the workflow defined in `revkit-pr-review.yml`, and choose **Run workflow** from the control repo's default branch. There is no automatic PR trigger. Inspect the run's **Summary** in the control repo; don't copy confidential findings into the target or share them with uncleared readers.

1. **`fixture` (default):** Leave `pr_number` blank. No secrets are needed; the synthetic Git comparison uses the bundled scripted Codex fixture without an API call. Expect an anchored finding on the added `return -1` in `example.py` and settled synthetic coverage. This tests the workflow mechanics, not model quality. Fix a failing fixture before proceeding.
2. **`api-smoke`:** Only after approval for the API route and spend, create the Actions repository secret `OPENAI_API_KEY` in the control repo under **Settings → Secrets and variables → Actions → New repository secret**. Enter an approved key from the company's OpenAI API project directly in GitHub. Leave `pr_number` blank and do not provide a target token. This sends only the synthetic comparison to the pinned Codex CLI using the configured model. Confirm the outcome and billing against the expected API project before enabling company-code review.
3. **`review`:** Only after approvals for the target repository, branch, model, data handling, and budget, create a short-lived [fine-grained personal access token](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/managing-your-personal-access-tokens#creating-a-fine-grained-personal-access-token). Choose the target resource owner and select **only** the target repository, with **Contents: Read-only** and **Pull requests: Read-only** (GitHub also includes **Metadata: Read-only**). Obtain any organization approval the token needs. Store it as `REVKIT_TARGET_TOKEN` in the same control repo Actions secrets settings. If the scoped token or approved key is unavailable, stop; don't fall back to a classic token, broader permissions, or another account/provider. Review and land a change to `"enabled": true` on the control repo's default branch. Dispatch `review` with one positive `pr_number` and keep ordinary human review in place.

Never paste an API key or token into this wizard, chat, source/config files, or shell arguments. The runner minutes count against the control repo owner's Actions usage; `api-smoke` and `review` bill the approved OpenAI API project. A job deadline doesn't cap provider spend. Set the pilot's invocation and API budget limits before use and check actual usage afterward.

### OpenRouter: synthetic smoke only

`openrouter-smoke` does not run Codex or RevKit's live reviewer. It sends one built-in synthetic comparison through the OpenRouter Responses API. It does not read PRs, use `config.json` to select a provider, or enable OpenRouter as a route for `review`. The synthetic finding checks transport and output handling, not model quality or real PR review coverage. OpenRouter charges the account or organization that owns the experiment key, not the workflow dispatcher or PR author's subscription.

1. Create an inference key dedicated to this experiment in the approved OpenRouter workspace. Set a non-resetting limit no higher than **$1**, with at least **$0.01** remaining, and a short expiry. In that workspace disable input/output logging and confirm OpenRouter input/output data-use consent is off. Confirm the OpenAI Standard endpoint, applicable retention, and billed usage are approved. Do not use a management key or a workspace that routes this call through your own upstream key.
2. In the **private control repo → Settings → Secrets and variables → Actions → New repository secret**, add **`OPENROUTER_API_KEY`**. Do not put the key in `OPENAI_API_KEY` or the target repo. This mode does not use `REVKIT_TARGET_TOKEN`.
3. Dispatch `openrouter-smoke` from the control repo's default branch. Leave `pr_number` blank. Set `approve_openrouter_smoke` only to authorize one synthetic inference request. Rerunning a job is refused. The runner first fetches free key metadata, makes at most one inference POST, and then checks generation metadata. It requests `openai/gpt-5.4-mini` on OpenAI Standard, denies provider fallback and data collection, caps output at 512 tokens, and sends no tools.
4. The summary passes only if it confirms the expected `trial.py:2` finding and reconciles generation ID, upstream, tier, provider-reported token usage, and billed cost. The job briefly retries a generation metadata lookup that returns HTTP 404; it never retries inference. If accounting is still missing, the job remains unqualified. Reconcile that generation in [OpenRouter Activity](https://openrouter.ai/activity) before considering a new dispatch. Revoke the experiment key and remove the Actions secret when finished.

### Terra: synthetic PR qualification and live review

1. For **`openrouter-pr-smoke`**, apply the same workspace privacy checks as above. Install a separate repository secret, **`OPENROUTER_REVIEW_API_KEY`**, from the approved OpenRouter workspace. Use a non-resetting inference key capped at **$1** with at least **$0.03** remaining. Leave `pr_number` and `openrouter_head` blank and check `approve_openrouter_review` for one fresh dispatch. No target token or live configuration is needed. RevKit reviews two locally generated Git commits, not a GitHub PR. Expect `example.py:3`, **1 / 1** settled coverage, an OpenAI Standard Terra generation ID, and verified billing.
2. For **`openrouter-review`**, first qualify the synthetic comparison. Separately approve the target repository, base, PR, workspace billing, and transfer of the selected source to both OpenRouter and OpenAI. Use the scoped `REVKIT_TARGET_TOKEN`, set `enabled: true` in the reviewed `config.json`, and set the control repo Actions variable **`REVKIT_ENABLE_OPENROUTER_REVIEW`** to `true`. Then dispatch with one `pr_number`, the exact approved PR head SHA in `openrouter_head`, and `approve_openrouter_review` checked. The default `review` mode still uses direct OpenAI; the routes do not fall back to one another.
3. Terra receives one diff-only prompt bound to RevKit's admitted input. The route pins `openai/gpt-6.1-terra` to OpenAI Standard (at most $1/$5 per million input/output tokens), caps the admitted prompt at 16 KiB and output at 2,048 tokens, and rejects unverified route or usage and charges above $0.03. The credential is not passed to OMP; the bridge sends no OMP system context or tools. Only OpenRouter accounting 404s are retried. Verify charges in OpenRouter Activity before a new dispatch after a failure.
4. To disable this lane, remove `REVKIT_ENABLE_OPENROUTER_REVIEW`. To stop all Terra usage, revoke the dedicated key and remove `OPENROUTER_REVIEW_API_KEY` as well.

## Scope, output, and rollback

- Live review is limited to an open, non-draft, same-repository PR targeting the configured base. The workflow compares the API-reported base and head commits and rechecks both before reporting. It fetches the head as Git data without checking out or running PR code. Trusted base policy can narrow the scope; paths denied by policy are not sent or counted as selected. The preview must admit a nonempty scope that fits one bounded review request. If the trusted base requires configured project checks, this workflow refuses before contacting the model rather than running or ignoring those checks. A refused PR is not a reason to widen the trust boundary.
- Paid modes require a fresh **Run workflow** dispatch, not GitHub's re-run button. The control repo must still be private and the dispatch must match its current default-branch SHA before inference. Live modes also check current PR eligibility and repeat the checks before reporting. A concurrent change after the final check cannot be locked out; stale review results are withheld. Verified Terra billing is shown separately even if review execution or verdict validation fails.
- Codex receives selected comparison context; confirm that sending this code and the applicable provider retention terms are approved. GitHub retains the bounded findings and coverage in the private control repo's Actions summary under your organization's Actions policies. There are no target comments, checks, raw transcript uploads, or automated merges. The GitHub credentials are used only by the workflow coordinator for reads and aren't passed to the review process.
- Read the summary's status and selected/settled coverage. A finding is advisory; a clean result doesn't prove correctness. `incomplete`, `unavailable`, `stale`, and `refused` are not clean reviews. For a stale comparison, dispatch again only against the intended current PR and within the allowed budget.
- Keep the pilot to the one approved repo and a fixed invocation limit (for example, around 20 ordinary PRs). Track actionable findings, false positives, incomplete reviews, operator time, runner usage, and provider-billed cost before considering wider use.
- To stop live use, disable the workflow in the control repo's Actions UI and cancel any active runs. Revoke the `REVKIT_TARGET_TOKEN` in GitHub and the dedicated `OPENAI_API_KEY` in the provider project, then remove both repository secrets from the control repo. Revert `enabled` to `false` before any future smoke-only use, or revert the installation to remove it. Credential revocation and disabling the workflow don't delete existing runs or summaries; handle retained runs under company policy.
