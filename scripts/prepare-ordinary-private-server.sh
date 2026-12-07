#!/usr/bin/env bash
set -euo pipefail
if [[ $# != 1 ]]; then
  echo "Usage: $0 NEW_CHECKOUT" >&2
  exit 2
fi
scripts=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source_repo=$(cd "$scripts/.." && pwd)
mkdir -- "$1"
destination=$(cd "$1" && pwd)
git clone --quiet --local --no-checkout -- "$source_repo" "$destination"
git -C "$destination" checkout --quiet --detach 0e1a58e42ae4364440b29da6cc105f6fa47aba88
git -C "$destination" apply --index "$scripts/patches/zksync-os-server-ordinary-local-frame.patch"
cp "$scripts/patches/zksync-os-ordinary-local-frame.patch" "$destination/scripts/patches/"
git -C "$destination" add -- scripts/patches/zksync-os-ordinary-local-frame.patch
actual=$(git -C "$destination" write-tree)
if [[ "$actual" != 68d62e2ded54de1b1b41de9b97a3ef5c9a9a1492 ]]; then
  echo "Unexpected ordinary private server tree $actual" >&2
  exit 1
fi
printf 'Prepared ordinary private server %s in %s\n' "$actual" "$destination"
