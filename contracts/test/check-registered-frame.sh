#!/usr/bin/env bash
# The registered deposit, payment and withdrawal commit to the old CREATE2 address.
# Rebuild those bytes from the pinned historical tree independently of new accounts.
set -euo pipefail
legacy=${1:?expected historical server checkout}/contracts
wallet=${2:?expected registered wallet checkout}
out=${3:?expected output directory}
registered=lib/batch_verification/src/verifier/fixtures/syscoin-5757
mkdir -p "$out"
python3 "$legacy/frame-bootstrap.py" --solc "$SOLC" > "$out/frame-bootstrap.json"
echo "471248bb6f7a0cc5c3411674c2ba3ada21756064d00a73bac4db0d1012f7c746  $out/frame-bootstrap.json" | shasum -a 256 -c
jq -e --slurpfile expected "$registered/account.json" \
  '(.sharedDeployments.frameAccountImplementation | del(.initCode)) == $expected[0]' "$out/frame-bootstrap.json"
for chain in 57 5700; do
    python3 "$legacy/frame-bootstrap.py" --chain-id "$chain" --solc "$SOLC" > "$out/nevm-$chain.json"
done
echo "18b5dcddb4aef370e1b0de7c3448e8ceb92f0ab4813add7feadb3dfcbe6e4913  $out/nevm-57.json" | shasum -a 256 -c
echo "d6b6c95b45f601221e0e9b366580601577b881b401be14abc4dfd48258efad01  $out/nevm-5700.json" | shasum -a 256 -c
node contracts/test/check-nevm-guardian.mjs "$out" "$wallet"
template="$out/account-template.hex"
jq -er '.perAccount.frameAccount.initCodePrefix' "$out/frame-bootstrap.json" > "$template"
node "$wallet/scripts/shrincs-dev/eip8141-native-account-fixture.mjs" \
  "$template" "$(cast keccak "$(cat "$template")")" --proxy-priced-value-5757 > "$out/frames.json"
EELS_CHAIN_ID=5757 "$legacy/test/eels/run.sh" "$out/frames.json" \
  "$wallet/scripts/shrincs-dev/private-signer.wasm" "$out/5757-node-fixture.json"
echo "20fe22514236d9f9e715dac5543c13f3b2e96a2b0a5776f2d2e539dd41275774  $out/5757-node-fixture.json" | shasum -a 256 -c
jq -er '.transactions[0].raw' "$out/5757-node-fixture.json" | cmp - "$registered/payment.hex"
node contracts/test/check-registered-withdrawal.mjs "$wallet" "$registered"
