#!/usr/bin/env bash
set -euo pipefail

stage=${1:?staged artifact directory required}
commit=${2:?approved commit required}
target=${3:?Rust target required}
arch=${4:?native architecture required}

record_qualified() {
  printf 'Qualified %s SHA-256: %s\n' "$1" "$2"
  if [[ -n ${GITHUB_OUTPUT:-} ]]; then
    printf '%s_sha256=%s\n' "$1" "$2" >> "$GITHUB_OUTPUT"
  fi
}

if ! [[ "$commit" =~ ^[0-9a-f]{40}$ ]]; then
  printf 'Expected a full approved release commit.\n' >&2
  exit 1
fi
test "$(uname -m)" = "$arch"
rust_host=$(rustc -vV)
test "$(sed -n 's/^host: //p' <<< "$rust_host")" = "$target"
uname -srm
printf '%s\n' "$rust_host"

info="$stage/build-info.txt"
test "$(sed -n 's/^commit=//p' "$info")" = "$commit"
version=$(sed -n 's/^version=//p' "$info")
if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  printf 'Expected exactly one staged release version.\n' >&2
  exit 1
fi
crate="revkit-$version.crate"
digest=$(awk -v crate="$crate" '$2 == crate { print $1 }' "$info")
if ! [[ "$digest" =~ ^[0-9a-f]{64}$ ]]; then
  printf 'Expected exactly one staged crate SHA-256.\n' >&2
  exit 1
fi
# Independent qualification binds the bytes to digests outside the artifact.
if (( $# >= 5 )); then
  test "$digest" = "$5"
fi

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
cp "$stage/$crate" "$root/$crate"
(cd "$root" && printf '%s  %s\n' "$digest" "$crate" | shasum -a 256 -c -)
tar -xzf "$root/$crate" -C "$root"
jq -e --arg commit "$commit" '.git.sha1 == $commit and .git.dirty != true' \
  "$root/revkit-$version/.cargo_vcs_info.json"
export CARGO_HOME="$root/cargo" CARGO_TARGET_DIR="$root/target"
cargo install --locked --path "$root/revkit-$version" --root "$root/install"
binary="$root/install/bin/revkit"
observed_version=$("$binary" --version)
test "$observed_version" = "revkit $version"
printf '%s\n' "$observed_version"
"$binary" --help
shasum -a 256 "$root/$crate" "$binary"
record_qualified crate "$digest"

worker=$(PYTHONPATH=scripts python3 -B -c '
import sys
from release_manifest import requires_worker, worker_name
version = sys.argv[1]
if requires_worker(version):
    print(worker_name(version))
' "$version")
if [[ -n "$worker" ]]; then
  digest=$(awk -v worker="$worker" '$2 == worker { print $1 }' "$info")
  if ! [[ "$digest" =~ ^[0-9a-f]{64}$ ]]; then
    printf 'Expected exactly one staged worker bundle SHA-256.\n' >&2
    exit 1
  fi
  if (( $# >= 5 )) && [[ "$digest" != "${6-}" ]]; then
    printf 'Supply the independently approved SHA-256 for the staged worker bundle.\n' >&2
    exit 1
  fi
  cp "$stage/$worker" "$root/$worker"
  (cd "$root" && printf '%s  %s\n' "$digest" "$worker" | shasum -a 256 -c -)
  mkdir "$root/worker"
  python3 - "$root/$worker" "$root/worker" "$commit" <<'PY'
import sys
import tarfile

with tarfile.open(sys.argv[1], "r:gz") as archive:
    if archive.pax_headers.get("comment") != sys.argv[3]:
        raise SystemExit("Worker bundle commit does not match the approved release.")
    archive.extractall(sys.argv[2], filter="data")
PY
  test "$(id -u)" -ne 0
  (
    cd "$root/worker/${worker%.tar.gz}/integrations/self-hosted"
    python3 -B setup_worker.py --help
    REVKIT_SELF_HOSTED_E2E_BIN="$binary" python3 -B -m unittest -v \
      test_handoff.HandoffTest.test_pinned_pack_reaches_real_revkit_without_the_sender_workspace \
      test_controller.ControllerTest.test_signed_delivery_reaches_advisory_check_via_controller
  )
  record_qualified worker "$digest"
elif [[ -n ${6-} ]]; then
  printf 'This staged release version has no worker bundle.\n' >&2
  exit 1
fi
