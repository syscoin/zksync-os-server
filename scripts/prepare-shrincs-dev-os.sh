#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo "Usage: $0 NEW_CHECKOUT [ZKSYNC_OS_REPOSITORY]" >&2
  exit 2
fi

destination=$1
repository=${2:-https://github.com/syscoin/zksync-os.git}
revision=7dec280158143aa4008d52bd3351627c44873bff

mkdir -- "$destination"
git -C "$destination" init --quiet
git -C "$destination" fetch --quiet --no-tags --depth=1 -- "$repository" "$revision"
git -C "$destination" checkout --quiet --detach "$revision"
