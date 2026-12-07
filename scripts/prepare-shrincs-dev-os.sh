#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo "Usage: $0 NEW_CHECKOUT [ZKSYNC_OS_REPOSITORY]" >&2
  exit 2
fi

destination=$1
repository=${2:-https://github.com/matter-labs/zksync-os.git}
scripts=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
candidate_patch="$scripts/patches/zksync-os-shrincs-dev.patch"
base_commit=69bc430549e88f9264066d14f2001707572c5d33
base_tree=517840e73c263575889ff5b73a7eec79d4a03613
candidate_tree=c729fda038debb51d384684dff6dc76362bcfefd

# Work in a new checkout so the release wrapper cannot reuse a candidate for V32.
mkdir -- "$destination"
git clone --quiet --no-local --no-checkout -- "$repository" "$destination"
git -C "$destination" checkout --quiet --detach "$base_commit"
destination=$(cd "$destination" && pwd)
(cd "$scripts/.." && bash "$scripts/apply-zksync-os-syscoin-v0.4.0-patch.sh" "$destination")
git -C "$destination" add -A
assert_tree() {
  local actual
  actual=$(git -C "$destination" write-tree)
  if [[ "$actual" != "$1" ]]; then
    echo "Unexpected OS tree: expected $1, got $actual" >&2
    exit 1
  fi
}
assert_tree "$base_tree"
git -C "$destination" apply --index "$candidate_patch"
assert_tree "$candidate_tree"
printf 'Prepared SHRINCS development candidate %s in %s\n' "$candidate_tree" "$destination"
