#!/usr/bin/env bash
set -euo pipefail
umask 077
registry_token=${CARGO_REGISTRY_TOKEN:-}
unset CARGO_REGISTRY_TOKEN
unset ACTIONS_ID_TOKEN_REQUEST_TOKEN ACTIONS_ID_TOKEN_REQUEST_URL
: "${APPROVED_COMMIT:?Approved release commit required}"
: "${RELEASE_ID:?Approved draft release ID required}"
: "${EXPECTED_MANIFEST_SHA256:?Approved release manifest SHA-256 required}"
: "${RELEASE_ALLOWED_SIGNERS:?Independently enrolled release signer policy required}"
: "${RUNNER_TEMP:?Runner temporary directory required}"
[[ "$GITHUB_REPOSITORY" == Mathews-Tom/revkit && "$GITHUB_REF_TYPE" == tag ]]
[[ "$APPROVED_COMMIT" =~ ^[0-9a-f]{40}$ && "$RELEASE_ID" =~ ^[1-9][0-9]*$ ]]
[[ "$EXPECTED_MANIFEST_SHA256" =~ ^[0-9a-f]{64}$ ]]
version=$(env -u GH_TOKEN cargo metadata --locked --offline --no-deps --format-version 1 | jq -er '.packages[] | select(.name == "revkit") | .version')
[[ "$GITHUB_REF_NAME" == "v$version" && "$(git rev-parse HEAD)" == "$APPROVED_COMMIT" ]]
trust=$(mktemp -d "$RUNNER_TEMP/revkit-trust.XXXXXX")
trap 'rm -rf "$trust"' EXIT
printf '%s\n' "$RELEASE_ALLOWED_SIGNERS" > "$trust/allowed_signers"
policy=(--allowed-signers "$trust/allowed_signers")
if [[ -n "${RELEASE_REVOKED_KEYS:-}" ]]; then
    printf '%s\n' "$RELEASE_REVOKED_KEYS" > "$trust/revoked"
    policy+=(--revocations "$trust/revoked")
fi
policy+=(--expected-manifest-sha256 "$EXPECTED_MANIFEST_SHA256")
packet="$RUNNER_TEMP/revkit-release-packet"
common=(--version "$version" --commit "$APPROVED_COMMIT" --packet "$packet")
case "${1:-}" in
    download)
        # The packet verifier requires the exact artifact set for the approved release version.
        python3 scripts/publish_distribution.py download "${common[@]}" --release-id "$RELEASE_ID"
        python3 scripts/publish_distribution.py verify "${common[@]}" "${policy[@]}"
        ;;
    verify)
        python3 scripts/publish_distribution.py verify "${common[@]}" "${policy[@]}"
        ;;
    publish-crate)
        : "${EXPECTED_SHA256:?Previously verified source package digest required}"
        CARGO_REGISTRY_TOKEN="$registry_token" python3 scripts/publish_distribution.py publish-crate "${common[@]}" "${policy[@]}" --expected-crate-sha256 "$EXPECTED_SHA256"
        ;;
    publish-github)
        python3 scripts/publish_distribution.py publish-github "${common[@]}" "${policy[@]}" --release-id "$RELEASE_ID"
        ;;
    verify-public)
        public_packet="$RUNNER_TEMP/revkit-public-release-packet"
        python3 scripts/publish_distribution.py download --version "$version" --commit "$APPROVED_COMMIT" --packet "$public_packet" --release-id "$RELEASE_ID" --published
        python3 scripts/publish_distribution.py verify --version "$version" --commit "$APPROVED_COMMIT" --packet "$public_packet" "${policy[@]}"
        ;;
    *) printf 'Unknown release workflow operation\n' >&2; exit 1 ;;
esac
