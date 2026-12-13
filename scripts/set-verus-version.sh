#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "Usage: $0 <verus-release> <linux-archive-sha256> <rust-version>" >&2
  echo "Example: $0 0.2026.12.06.d8ac11a 48b15010f46aa5a8f9bf3452dd8729643db2b99bd536dc74367310e15a156d0e 1.100.1" >&2
}

if [ "$#" -ne 3 ]; then
  usage
  exit 2
fi

verus_release="$1"
verus_sha256="$2"
rust_version="$3"

if [[ ! "$verus_release" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+\.[0-9a-f]{7,40}$ ]]; then
  echo "Invalid Verus release '$verus_release'. Use the release name without the release/ prefix." >&2
  exit 2
fi

if [[ ! "$verus_sha256" =~ ^[0-9a-f]{64}$ ]]; then
  echo "Invalid archive digest '$verus_sha256'. Use the 64 hexadecimal digits reported by sha256sum." >&2
  exit 2
fi

if [[ ! "$rust_version" =~ ^[0-9A-Za-z][0-9A-Za-z.-]*$ ]]; then
  echo "Invalid Rust version '$rust_version'. Use the channel named in the release's rust-toolchain.toml." >&2
  exit 2
fi

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

ci_workflow=".github/workflows/ci.yml"
readme="verification/README.md"

current_release="$(sed -n 's/^ *VERUS_VERSION: //p' "$ci_workflow")"

if [ "$current_release" = "$verus_release" ]; then
  echo "Verus is already pinned to $verus_release."
  exit 0
fi

export VERUS_RELEASE="$verus_release" VERUS_SHA256="$verus_sha256" RUST_VERSION="$rust_version"
export CURRENT_RELEASE="$current_release" CURRENT_COMMIT="${current_release##*.}" RELEASE_COMMIT="${verus_release##*.}"

perl -0pi -e '
  s/^(\h+VERUS_VERSION: )\S+/$1$ENV{"VERUS_RELEASE"}/m;
  s/^(\h+VERUS_SHA256: )\S+/$1$ENV{"VERUS_SHA256"}/m;
  s/^(.*rustup toolchain install )\S+( --profile minimal)$/$1$ENV{"RUST_VERSION"}$2/m;
' "$ci_workflow"

perl -0pi -e '
  my $current = quotemeta($ENV{"CURRENT_RELEASE"});
  my $current_commit = quotemeta($ENV{"CURRENT_COMMIT"});
  s/$current/$ENV{"VERUS_RELEASE"}/g;
  s/rustup toolchain install \S+ --profile minimal/rustup toolchain install $ENV{"RUST_VERSION"} --profile minimal/g;
  s/$current_commit/$ENV{"RELEASE_COMMIT"}/g;
' "$readme"

pinned_release="$(sed -n 's/^ *VERUS_VERSION: //p' "$ci_workflow")"
pinned_sha256="$(sed -n 's/^ *VERUS_SHA256: //p' "$ci_workflow")"
pinned_rust="$(sed -n 's/^ *rustup toolchain install \([^ ]*\) --profile minimal$/\1/p' "$ci_workflow")"
readme_rust="$(sed -n 's/^rustup toolchain install \([^ ]*\) --profile minimal$/\1/p' "$readme")"

if [ "$pinned_release" != "$verus_release" ] ||
  [ "$pinned_sha256" != "$verus_sha256" ] ||
  [ "$pinned_rust" != "$rust_version" ] ||
  [ "$readme_rust" != "$rust_version" ]; then
  echo "Failed to synchronize the Verus release, archive digest and Rust version." >&2
  exit 1
fi

if grep -F -q -- "$current_release" "$readme" "$ci_workflow" ||
  grep -F -q -- "verus-lang/verus/blob/$CURRENT_COMMIT/" "$readme"; then
  echo "The previous Verus release is still referenced:" >&2
  grep -F -n -- "$current_release" "$readme" "$ci_workflow" >&2 || true
  grep -F -n -- "verus-lang/verus/blob/$CURRENT_COMMIT/" "$readme" >&2 || true
  exit 1
fi

echo "Pinned Verus $verus_release with Rust $rust_version in the CI workflow and the verification README."
