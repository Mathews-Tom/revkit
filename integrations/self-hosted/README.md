# RevKit self-hosted GitHub advisory worker

The worker takes GitHub pull request deliveries and posts advisory Checks using a RevKit profile you control. The bundle contains the Python worker, setup wizard and offline rehearsal fixtures. It does not contain the RevKit CLI, a model harness, credentials or worker state.

A new ready-for-review delivery can requeue the same commits if the earlier attempt went stale before review started and the comparison was recorded by a receiver that tracks ready deliveries. Replayed deliveries do not requeue a comparison. Comparisons retained from older workers without delivery history do not requeue automatically; review eligible comparisons manually. An attempt that reached review or has an unknown outcome is never automatically retried. Stop both services before upgrading and install the receiver and controller from the same bundle.

## Verify before extracting

Download `revkit-worker-<version>.tar.gz`, `RELEASE-MANIFEST.json` and `RELEASE-MANIFEST.json.sig`. Follow the [worker bundle verification guide](https://github.com/Mathews-Tom/revkit/blob/main/docs/release-verification.md#verify-only-the-worker-bundle) **before extracting or running anything from the archive**. Obtain the verifier, current project signer policy and expected release identity independently of the download, and confirm the signer fingerprint and key status through an established owner-controlled channel. Stop if verification fails.

## Install from the extracted bundle

No Git checkout is needed to run the worker. On macOS or Linux, create separate non-admin controller and reviewer accounts. Install administrator-controlled Python 3.11+, Git 2.31+, OpenSSL, and the **matching RevKit CLI release** separately. In the reviewer account, configure the approved model harness and RevKit profile with an absolute harness executable path. That account supplies the subscription or API billing, not the GitHub App or PR author.

After verification, set `version` to the verified release version. As the controller, extract into a new directory and start the wizard. Replace the example reviewer account, executable paths and profile with your own. Use a private service directory that does not yet exist.

```sh
(
  set -eu
  extract_dir=$(mktemp -d)
  tar -xzf "revkit-worker-$version.tar.gz" -C "$extract_dir"
  cd "$extract_dir/revkit-worker-$version"
  /absolute/path/to/python3 -EsB integrations/self-hosted/setup_worker.py \
    --reviewer revkit-review \
    --python /absolute/path/to/python3 --git /absolute/path/to/git \
    --revkit /absolute/path/to/revkit --profile worker-profile \
    --service-dir "$HOME/.revkit-worker"
)
```

For privileged installation, the administrator must use their own verified copy of the bundle in an administrator-controlled directory. Do not install the runtime or grant sudo access using code from the controller's extraction directory.

The wizard guides helper setup, a narrowly scoped GitHub App with its webhook inactive, and an offline synthetic review and delivery rehearsal. It only prepares local state; it does not start services or enable the webhook. Follow the [worker activation guide](https://github.com/Mathews-Tom/revkit/blob/main/docs/user-guide.md#install-and-activate-the-worker-services): activate the webhook, then subscribe to **Pull request** events. Verify both a signed ping and a newly queued PR comparison before starting the controller.
