#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo "Usage: $0 NEW_CHECKOUT [ZKSYNC_OS_REPOSITORY]" >&2
  exit 2
fi

destination=$1
repository=${2:-https://github.com/syscoin/zksync-os.git}
revision=eb337f4dddec38ccc7b156c5c6d8b910ef218cb2

mkdir -- "$destination"
git -C "$destination" init --quiet
git -C "$destination" fetch --quiet --no-tags --depth=1 -- "$repository" "$revision"
git -C "$destination" checkout --quiet --detach "$revision"

if [[ "$(git -C "$destination" rev-parse 'HEAD^{tree}')" != 7a6a8dadf8a0cf6c435181fd43e2877a93e674cd ]]; then
  echo "Unexpected private development OS tree" >&2
  exit 1
fi
