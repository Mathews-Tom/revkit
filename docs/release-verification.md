# Verify a signed Revkit release

This is the project signing policy for signed distribution. Previously published releases are not retroactively covered by this policy. A successful signature proves authentication under the enrolled project key, not that the build or tests were trustworthy.

## Current public trust record

| Field | Value |
|---|---|
| Policy version | 1 |
| Enrolled (UTC) | 2026-12-02 |
| Release principal | `revkit-release@mathews-tom` |
| Key type | SSH Ed25519 |
| OpenSSH fingerprint | `SHA256:KgiusWshlJpZnO270b/bxI/gBBuPCp15wDhAVN5bxYg` |
| Namespaces | `git`, `revkit-release-manifest-v1` |
| Key status | Active; no enrolled revocations at initial enrollment |

The exact public key is in [release-allowed-signers](release-allowed-signers). Obtain the current policy and any revocation list from reviewed project documentation separately from the release packet. Independently confirm the fingerprint and current key status through an established owner-controlled channel. Do not establish trust from files or fingerprints supplied only by the download being verified.

Check the single enrolled public key's fingerprint using OpenSSH:

```sh
allowed_signers=/absolute/path/to/trusted/release-allowed-signers
awk '{print $3, $4}' "$allowed_signers" | ssh-keygen -lf - -E sha256
```

Require the independently confirmed fingerprint and the exact principal and namespaces above. If key rotation changes the policy, confirm each replacement or additional key independently before using it. Do not use a generic developer-signing trust list.

## Verify the tag and packet

Use a trusted Git checkout and OpenSSH. Independently obtain the expected version, full release commit and tag from the reviewed release record. Supply those values and the paths to the downloaded artifacts, manifest and signature as described in [the release guide](releasing.md#prepare-and-verify-the-signed-release-manifest). Obtain the verifier from reviewed source independently of the packet. Omit `--worker-bundle` for releases before 0.8.0.

```sh
(
  set -eu
  test "$expected_tag" = "v$version"
  git -c gpg.format=ssh -c gpg.ssh.program=/usr/bin/ssh-keygen \
    -c gpg.ssh.allowedSignersFile="$allowed_signers" \
    -c gpg.openpgp.program=/usr/bin/false -c gpg.x509.program=/usr/bin/false \
    verify-tag "refs/tags/$expected_tag"
  test "$(git rev-parse --verify "refs/tags/${expected_tag}^{commit}")" = "$commit"
  python3 scripts/release_manifest.py verify \
    --version "$version" --commit "$commit" \
    --linux-archive "$linux_archive" --crate "$crate" \
    --worker-bundle "$worker_bundle" --manifest "$manifest" \
    --signature "$signature" --allowed-signers "$allowed_signers"
)
```

Require all commands to succeed; stop on any mismatch. If a current revoked-key list or KRL exists, also configure `-c gpg.ssh.revocationFile="$current_revocations"` for Git and `--revocations "$current_revocations"` for the manifest verifier. Never omit known current revocations.

The full manifest verifier checks the exact signed bytes and all declared artifacts against the independently selected version and commit. The signed `.crate` identifies source bytes, not any particular locally built executable. Check registry bytes against the signed package digest before installing from them. Do not extract or install unverified artifacts. See the [release guide](releasing.md) for distribution and platform qualification.

## Verify only the worker bundle

Starting with 0.8.0, download `revkit-worker-<version>.tar.gz`, `RELEASE-MANIFEST.json` and `RELEASE-MANIFEST.json.sig`. Use the independent trust policy and the signed-tag checks above. Instead of downloading both CLI artifacts, run the worker-only verifier from trusted source:

```sh
python3 scripts/release_manifest.py verify-worker \
  --version "$version" --commit "$commit" --worker-bundle "$worker_bundle" \
  --manifest "$manifest" --signature "$signature" --allowed-signers "$allowed_signers"
```

Supply `--revocations "$current_revocations"` when a current revocation list exists. This verifies the worker archive bytes, not an installed CLI. Only after the checks pass, extract the archive into a new operator-owned directory and follow the [worker setup guide](user-guide.md#self-hosted-github-advisory-worker). Install Revkit separately.

## Changes to trust

The release owner publishes reviewed policy changes and communicates new fingerprints independently before signing with a new key. Do not accept a replacement key solely on the authority of a suspected compromised key. Stop using affected releases and follow independently authenticated project incident guidance if a key is lost, withdrawn or suspected compromised. Historical policy records do not override current revocations.
