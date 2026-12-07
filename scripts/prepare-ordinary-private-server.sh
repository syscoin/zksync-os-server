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
git -C "$destination" checkout --quiet --detach ea7e4b6ee4b11acee2ee043e01c576da773cd115
git -C "$destination" apply --index "$scripts/patches/zksync-os-server-ordinary-local-frame.patch"
cp "$scripts/patches/zksync-os-ordinary-local-frame.patch" "$destination/scripts/patches/"
git -C "$destination" add -- scripts/patches/zksync-os-ordinary-local-frame.patch
actual=$(git -C "$destination" write-tree)
if [[ "$actual" != 76b7edc73657dd85afe10ea73ff3fbc6bcdcca16 ]]; then
  echo "Unexpected ordinary private server tree $actual" >&2
  exit 1
fi
printf 'Prepared ordinary private server %s in %s\n' "$actual" "$destination"
