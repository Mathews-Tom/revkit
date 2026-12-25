#!/usr/bin/env bash
set -euo pipefail

stage=${1:?staged artifact directory required}
commit=${2:?approved commit required}
target=${3:?Rust target required}
arch=${4:?native architecture required}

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
# Independent qualification binds the bytes to a digest outside the artifact.
if (( $# == 5 )); then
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
