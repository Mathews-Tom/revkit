# Release revkit

The release distributes one signed Linux x86_64 archive through GitHub Releases and one source package through crates.io for Linux x86_64 and macOS arm64. Cargo builds the executable on the user's machine. Keep platform claims scoped to the environments actually verified.

## Bootstrap `revkit` once

1. Land the reviewed release preparation on `main`. In a clean checkout of the exact reviewed commit, confirm `Cargo.toml` and `Cargo.lock` agree on `0.1.0`, then run `cargo package --locked --list` and `cargo publish --locked --registry crates-io --dry-run`. Do not use `--allow-dirty` for a live publish. Check [the crate API](https://crates.io/api/v1/crates/revkit): a 404 means it is unclaimed at that moment, not reserved. Stop if another owner registered it.
2. [Sign in to crates.io](https://crates.io/) as the intended owner through GitHub and [verify your email](https://crates.io/settings/profile). At [API Tokens](https://crates.io/settings/tokens), create an expiring token scoped to **Publish New** (`publish-new`) and crate name `revkit`. Keep it out of GitHub Secrets, files in the checkout, shell arguments and chat.
3. In your own interactive terminal, run the following from that reviewed commit and paste the token only when Cargo prompts. The temporary Cargo home keeps this token separate from existing credentials and is removed on shell exit. **A successful publish permanently creates `revkit` at version `0.1.0`; you cannot replace that version.**

   ```sh
   (
     set -eu
     umask 077
     cargo_home=$(mktemp -d)
     trap 'rm -rf -- "$cargo_home"' EXIT
     export CARGO_HOME="$cargo_home"
     unset CARGO_REGISTRY_TOKEN CARGO_REGISTRIES_CRATES_IO_TOKEN
     cargo login --registry crates-io
     cargo publish --locked --registry crates-io
   )
   ```

4. Verify [revkit 0.1.0](https://crates.io/crates/revkit/0.1.0) under the intended owner and run the shipped workflow from a clean install. Revoke the one-time token in API Tokens. If Cargo reports failure after starting upload, check the registry and index before attempting another publish.

   ```sh
   install_root=$(mktemp -d)
   cargo install --locked --registry crates-io --root "$install_root" revkit --version '=0.1.0'
   "$install_root/bin/revkit" --version
   "$install_root/bin/revkit" --help
   ```

[Why the manual first release is required](https://blog.rust-lang.org/2025/07/11/crates-io-development-update-2025-07/#trusted-publishing) · [Cargo publishing and permanence](https://doc.rust-lang.org/cargo/reference/publishing.html)

## Enable future releases with Trusted Publishing

1. In [GitHub → Settings → Environments](https://github.com/Mathews-Tom/revkit/settings/environments), create `crates-io`. Under **Deployment branches and tags**, choose **Selected branches and tags**. Add a **Tag** rule for `v*`, with no branch rule. Configure two active [tag rulesets](https://github.com/Mathews-Tom/revkit/settings/rules) targeting `v*` before adding registry trust:
   - **Creation:** enable **Restrict creations** only. Give bypass permission only to release maintainers. Leave **Restrict deletions** unchecked here; GitHub selects it by default.
   - **Immutability:** enable **Restrict updates** and **Restrict deletions** with no bypass actors. The creation bypass must not let maintainers move or delete release tags.
2. As the crate owner, open [New trusted publisher](https://crates.io/crates/revkit/settings/new-trusted-publisher) and use these values. The workflow field is the **filename**, not the repository-relative path or the display name.

   | Field | Value |
   | --- | --- |
   | Provider | GitHub |
   | Repository owner | `Mathews-Tom` |
   | Repository name | `revkit` |
   | Workflow | `publish-crate.yml` |
   | Environment | `crates-io` |

3. The signed-distribution workflows use manual dispatch rather than tag-push publication. Keep the existing Trusted Publishing workflow filename and `crates-io` environment. Configure three protected environments for the selected protected signed tag with release-owner approval: `release-packet-read` for draft access, `crates-io` for registry publication, and `github-release` for public GitHub Releases. Never dispatch publication until the signed packet, exact commit and release approval are complete.

[GitHub environment controls](https://docs.github.com/en/actions/how-tos/deploy/configure-and-manage-deployments/manage-environments) · [crates.io Trusted Publishing](https://crates.io/docs/trusted-publishing)

## macOS source installation

The macOS arm64 release is source-only via `cargo install --locked revkit` with the Rust toolchain and Xcode Command Line Tools installed. A prebuilt macOS archive and Apple Developer ID signing/notarization are deferred; do not attach a macOS binary or instruct users to bypass Gatekeeper. Adding that channel later requires a separate scope decision and qualification of the new artifact.

## Prepare and verify the signed release manifest

Use `scripts/release_manifest.py` from independently trusted Revkit source (Python 3.10+ and system OpenSSH with `ssh-keygen -Y verify`). It is not an installed Revkit subcommand. From 0.8.0, schema 2 covers exactly the Linux x86_64 archive, the shared crates.io source package and the architecture-independent worker bundle. Earlier releases use schema 1 with only the first two artifacts; omit `--worker-bundle` for those releases. The script does not sign, publish, fetch, extract, install or run artifacts.

After final platform preparation, independently select the approved full release commit, SemVer version and exact staged artifact paths. Generate an unsigned manifest at a new path:

```sh
python3 scripts/release_manifest.py generate \
  --version "$version" --commit "$commit" \
  --linux-archive "$linux_archive" \
  --crate "$crate" --worker-bundle "$worker_bundle" \
  --output RELEASE-MANIFEST.json
```

The artifact basenames are `revkit-<version>-x86_64-unknown-linux-gnu.tar.gz`, `revkit-<version>.crate` and `revkit-worker-<version>.tar.gz`. The manifest derives the tag `v<version>` and records each artifact basename, kind, target, byte count and SHA-256. Existing output files are not overwritten. Obtain the release owner's approval for the exact inputs before signing. Local automation can then sign the unchanged manifest bytes and the annotated tag through the enrolled dedicated release key in the SSH agent without additional per-signature confirmations. Do not use a development-artifact signature or an unsigned checksum list as release authority.

On macOS the owner can load the dedicated key into the local SSH agent and save its passphrase in Keychain:

```sh
/usr/bin/ssh-add --apple-use-keychain -t 1h ~/.ssh/revkit-release-ed25519
```

The agent can sign on behalf of processes running under the owner's account while the key is loaded. Use a bounded lifetime, and unload the key after the release. The automation must select and check the enrolled public key against the independent trust policy, use a public-only key file with `ssh-keygen -Y sign -f "$public_key" -n revkit-release-manifest-v1 "$manifest"` and Git's SSH signing with `user.signingkey="$public_key"`, fail when the key is unavailable, and verify both signatures. Never copy the private key or its passphrase into the automation, CI, or release packet. Key enrollment does not authorize any release version by itself.

For verification, independently obtain the current approved public keys, fingerprint(s), expected version, full commit, tag and artifact basenames. See the [public release trust record and consumer verification instructions](release-verification.md) for the enrolled key and [allowed-signers policy](release-allowed-signers). Distinct enrolled keys may coexist during an approved rotation. A key or policy bundled with a download is not an independent trust root.

```sh
python3 scripts/release_manifest.py verify \
  --version "$version" --commit "$commit" \
  --linux-archive "$linux_archive" \
  --crate "$crate" --worker-bundle "$worker_bundle" \
  --manifest RELEASE-MANIFEST.json \
  --signature "$signature" --allowed-signers "$allowed_signers"
```

Pass `--revocations "$current_revocations"` when a current OpenSSH revoked-key list or KRL exists. Exit 0 means the exact manifest bytes have a valid signature under the supplied current policy and all supplied artifact identities match. Any invalid signature, schema, expected identity, input or digest fails; do not extract or install on failure. The standalone manifest command does not verify the actual Git tag signature or authenticate how artifacts were built. The distribution packet verifier below additionally verifies the signed annotated tag and its commit; platform and registry qualification remain separate.

Do not push release tags or dispatch publication while rehearsing. Use non-production fixture keys and independently supplied test artifacts locally.

## Stage and promote an approved distribution

For every release-prep PR, complete the required [explainer freshness checklist](../CONTRIBUTING.md#release-checklist). Require the worked fixture, internal links, and pinned citations to pass before publication. Confirm the published tag and README link afterward.

The `stage-distribution.yml` manual workflow runs on `main` only, requires the independently approved full current commit, and builds native macOS arm64 and Linux x86_64 binaries. It uploads binaries for native build evidence, project license, per-target Cargo notices, and build information. The Linux job also uploads the shared Cargo source package and worker bundle, and retains its build's link map, ELF dependency and version metadata, runtime package identities, startup object hashes and Rust library attribution texts for the linked-component assessment. The macOS binary is build evidence only. The workflow does not sign, create a tag or publish.

The notice scanner uses the reviewed license policy in `scripts/release-about.toml`. It cross-checks the exact normal/build dependency graph, binds the notice header to the release version and lockfile digest, retains actual packaged license and copyright texts, and fails on missing graph entries or license text. For local preparation, fetch locked dependencies and install the pinned `cargo-about 0.8.2` scanner before running:

```sh
python3 scripts/prepare_distribution.py notices --target "$target" \
  --output "$stage/THIRD-PARTY-NOTICES.txt"
python3 scripts/prepare_distribution.py archive \
  --version "$version" --binary "$stage/revkit" \
  --notices "$stage/THIRD-PARTY-NOTICES.txt" \
  --linked-notices "$reviewed_linked_notices" --output-dir "$packet"
```

Run `notices` for either target, but use the exact staged Linux binary and Linux notices for `archive`.

The Linux archive contains the exact staged native binary, project `LICENSE`, Linux Cargo notices and a required independently reviewed linked-component notice file (Rust toolchain and any platform/runtime components redistributed with the binary). The scanner alone does not establish that separate obligation. The standard archive name is `revkit-<version>-x86_64-unknown-linux-gnu.tar.gz`. Put the exact staged `.crate` and worker bundle in the same packet. To assemble a worker bundle locally for rehearsal from the approved committed source, use Python 3.11 or later:

```sh
python3 scripts/prepare_worker_bundle.py --version "$version" --commit "$commit" \
  --output "$packet/revkit-worker-$version.tar.gz"
```

The worker bundle contains the wizard, runtime scripts, the fixtures needed for its offline rehearsal, and setup instructions. It contains no executable Revkit build, credentials or service state. It is the same artifact on both platforms.

### Qualify the exact artifacts before signing

1. **Source package — Linux x86_64 and macOS arm64.** Use the staging workflow's two native `verify-source-install` jobs as qualification. Each checks the same `.crate` digest and commit, installs with `--locked` using fresh Cargo, build and installation roots, and runs `revkit --version` and `revkit --help` from that install. Passing jobs for the approved commit and crate digest satisfy both source-install targets. Do not repeat them in separate VMs unless the runners miss a specific supported environment or reproducible failure. If staging's Linux job succeeded but a native install was skipped or unavailable, use the independent qualification workflow below.
2. **Final archive — Linux x86_64.** After assembly, check the archive's contents and match the included binary to the staged binary's digest. Extract the exact archive into an empty directory and run its `revkit --version` and `revkit --help` in a minimal Linux x86_64 environment without Rust, Cargo, or an existing Revkit install. A container on a native CI runner is enough when its runtime represents the oldest Linux environment we claim to support. If we do not advertise a minimum, use the staging runner's Linux distribution in a minimal environment and record the distribution version and glibc version tested; do not infer older compatibility. A stage binary smoke alone does not qualify the assembled archive.
3. **Worker bundle — macOS arm64 and Linux x86_64.** The same `verify-source-install` jobs check the exact staged worker digest, extract it, open the wizard help, and run the bundled offline native review and webhook fixtures with the Revkit binary installed from that release's crate. This does not create service accounts, contact GitHub, or activate services. Keep native launchd and systemd lifecycle evidence separately from artifact qualification.
4. **Keep the evidence.** Record the approved commit, staging run, tested platform and runtime versions, artifact SHA-256 digests, and check results. Qualify changed bytes again before signing. Add an environment only to close a named gap in the support claim; unsupported platforms are not release gates.

These checks qualify the distribution, not the reviewer's account or quality. They do not replace green CI on the release commit, the recorded review by the previous published release, or the owner's approval.

### Run an independent native source install

Dispatch **Qualify staged source installs (no signing or publication)** on `main`. Supply the completed unsigned staging run ID (`stage_run`), the ID of its unexpired `revkit-stage-x86_64-unknown-linux-gnu` artifact (`artifact`), the full approved release commit (`commit`), and the `.crate` SHA-256 from the independently verified unsigned packet (`crate_sha256`). From 0.8.0, also supply the independently approved worker bundle SHA-256 (`worker_sha256`). The release commit does not need to be the current `main` tip; it must match the staging run, artifact and source metadata.

Select `both`, `linux` or `macos` for the missing native evidence. This workflow admits the artifact only when the staging run's Linux job succeeded. In `both` mode one platform's failure does not cancel the other check. Each platform summary identifies the checker commit and the digest of each artifact that passed. A failed worker rehearsal still leaves crate install evidence, but only an explicit worker success for the approved digest counts as worker qualification. Combine results only for the same approved release commit and artifact digests; a Linux-only result does not qualify macOS. The workflow does not rebuild the package, sign, tag or publish.

### Sign and promote the qualified packet

After the owner has authorized the exact release inputs and the local signing operation has created and verified the signed annotated tag and detached manifest signature, the release packet comprises the exact three artifacts in the manifest, `RELEASE-MANIFEST.json` and `RELEASE-MANIFEST.json.sig`. Releases earlier than 0.8.0 have no worker bundle. Independently enroll the public trust policy in owner-controlled GitHub environment variables `REVKIT_GATE_ALLOWED_SIGNERS` and, when applicable, `REVKIT_GATE_REVOKED_KEYS` on each protected publication environment. Use the separate repository variables `REVKIT_RELEASE_ALLOWED_SIGNERS` and `REVKIT_RELEASE_REVOKED_KEYS` for public verification. Cancel all queued or running publication workflows before changing enrolled keys or revocations; restart only with the updated policy and renewed approval. The workflows never obtain the signing key. Confirm the protected environment/tag settings, current owner-controlled policy, permissions and exact release inputs before enabling production use.

With separate explicit owner authority, create a **draft** GitHub release for the signed tag and upload only the frozen packet. Freeze edits to that draft; GitHub has no atomic conditional promotion of the complete asset set. The two publication workflows share a per-tag concurrency group; dispatch and finish the crates.io workflow first, while the draft remains unpublished, then separately authorize GitHub release promotion. Supply the full approved commit, draft release numeric ID and independently approved SHA-256 of the exact manifest bytes, and select its exact tag as the workflow ref.

The protected jobs explicitly check out the fully qualified tag ref with full history. Default checkout from a tag-dispatch event can resolve to the peeled commit instead of the annotated tag object. Retain the annotated object and verify its signature and approved commit; do not substitute a lightweight tag or bypass verification.

- `publish-crate.yml` verifies the signed tag and packet before obtaining the registry token, re-verifies the exact bytes in the protected publishing job, and uploads the frozen source package directly using the documented [Cargo Registry Web API](https://doc.rust-lang.org/cargo/reference/registry-web-api.html#publish). Cargo derives normalized metadata from the actual signed package; the API body includes the original `.crate` bytes, not a rebuilt package. Both target jobs independently retrieve the public source bytes, compare the signed digest and registry index checksum, and install directly from the verified source archive in a fresh root. Upload is never retried automatically.
- `publish-release.yml` separately verifies the draft asset set and signed packet with the current trust policy before promoting the exact draft. It compares remote asset digests with the verified packet before and after the change, retrieves and re-verifies all published assets, and smoke-tests the native Linux binary and included notices on Linux x86_64. Any mismatch or uncertainty stops the workflow; inspect the actual registry/release before retrying or taking incident action. These destination checks do not replace the pre-signing qualification of the exact artifacts.

Use GitHub release and registry settings controlled by the owner. The protected draft reader uses contents-write permission to access drafts but makes read-only requests; the crate uploader gets only repository read and OIDC permission. GitHub release promotion has its own protected write job. No workflow signs, notarizes, creates a tag or changes the trust policy.
