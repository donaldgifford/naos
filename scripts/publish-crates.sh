#!/usr/bin/env bash
#
# Publish this workspace's crates to crates.io, each at the version its
# Cargo.toml says, leaving out a crate whose version is there already.
#
# `cargo publish --workspace` stops at the first crate that is refused and
# will not go on from there when it is run again: it refuses the whole
# workspace because the first crate "already exists". So a release that
# was cut off could not be finished. This can be run as often as needed.
#
# Usage: scripts/publish-crates.sh [--dry-run]
#
# The token is cargo's own: $CARGO_REGISTRY_TOKEN, or `cargo login`.

set -euo pipefail

# In the order they depend on each other: naos-api first, and naos before
# naos-manager, whose tests use it. naos-macos is a placeholder and is
# `publish = false`.
readonly CRATES=(naos-api naos naos-linux naos-manager)

dry_run=""
if [[ "${1:-}" == "--dry-run" ]]; then
  dry_run="--dry-run"
elif [[ $# -gt 0 ]]; then
  echo "usage: $0 [--dry-run]" >&2
  exit 2
fi

# The version of a crate of this workspace.
version_of() {
  cargo metadata --no-deps --format-version 1 |
    jq -r --arg name "$1" '.packages[] | select(.name == $name) | .version'
}

# Whether crates.io has this version of this crate. Any answer but "yes"
# and "no such version" is a failure: a crate must not be published twice
# because the registry could not be asked.
is_published() {
  local status
  status="$(curl --silent --output /dev/null --write-out '%{http_code}' \
    --user-agent "naos-release" \
    "https://crates.io/api/v1/crates/$1/$2")"
  case "${status}" in
    200) return 0 ;;
    404) return 1 ;;
    *)
      echo "crates.io answered ${status} for $1 $2" >&2
      exit 1
      ;;
  esac
}

for crate in "${CRATES[@]}"; do
  version="$(version_of "${crate}")"
  if [[ -z "${version}" ]]; then
    echo "there is no crate ${crate} in this workspace" >&2
    exit 1
  fi
  if is_published "${crate}" "${version}"; then
    echo "${crate} ${version} is on crates.io already"
    continue
  fi
  echo "publishing ${crate} ${version}"
  # shellcheck disable=SC2086 # empty, or one flag
  cargo publish -p "${crate}" ${dry_run}
done
