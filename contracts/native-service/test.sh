#!/usr/bin/env bash
set -euo pipefail
if [[ $# != 1 ]]; then
  echo "Usage: $0 /path/to/syscoin/era-contracts" >&2
  exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
server=$(git -C "$here" rev-parse --show-toplevel)
era=$(cd "$1" && pwd)
base=4726f87e205a5869250dc3aefc2ce0f6ead1fed8
executor=9aad6882acd81cd95bd605c33ce88ec3143d86fa
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
cd "$scratch"

# Build solely from pinned Git objects. Keep both the v32 source and its test targets intact.
git -C "$server" archive "$base" contracts/src/zksys | tar -x
git apply "$here/v33-direct.patch"
git -C "$era" archive "$executor" l1-contracts/contracts system-contracts/contracts l2-contracts/contracts | tar -x
for name in forge-std openzeppelin-contracts-v4 openzeppelin-contracts-upgradeable-v4; do
  mkdir -p "lib/$name"
  git -C "$era/lib/$name" archive "$(git -C "$era" rev-parse "$executor:lib/$name")" | tar -x -C "lib/$name"
done
oz=integration-tests/test-contracts/lib/openzeppelin-contracts
mkdir -p lib/openzeppelin-contracts
oz_checkout="$server/$oz"
if [[ ! -e "$oz_checkout/.git" ]]; then
  oz_checkout="$(git -C "$server" rev-parse --path-format=absolute --git-common-dir)/modules/$oz"
fi
git -C "$oz_checkout" archive "$(git -C "$server" rev-parse "$base:$oz")" contracts | tar -x -C lib/openzeppelin-contracts
mkdir test
cp "$here/"*.sol test/
cat > foundry.toml <<'CONFIG'
[profile.default]
src = "test"
test = "test"
via_ir = true
optimizer = true
optimizer_runs = 200
remappings = [
    "era/=l1-contracts/contracts/",
    "l2-contracts/=l2-contracts/contracts/",
    "@openzeppelin/contracts/=lib/openzeppelin-contracts/contracts/",
    "@openzeppelin/contracts-v4/=lib/openzeppelin-contracts-v4/contracts/",
    "@openzeppelin/contracts-upgradeable-v4/=lib/openzeppelin-contracts-upgradeable-v4/contracts/",
    "forge-std/=lib/forge-std/src/",
]
CONFIG
forge test --root "$scratch" --offline --use "${SOLC:-0.8.28}" --match-contract DirectServiceTest -vv
