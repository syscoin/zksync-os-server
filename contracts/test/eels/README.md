# Native account reference execution

The [Native frame account workflow](../../../.github/workflows/native-frame-account.yml)
pins the Pali and Bogota revisions. Set `PALI` to that wallet checkout with
its locked ethers dependency. Use the pinned execution-specs environment,
solc 0.8.28 and Foundry 1.7.1. Run from the Server root.

```sh
export EELS_PYTHON=/path/to/execution-specs/.venv/bin/python
export SOLC=/path/to/solc-0.8.28
work=$(mktemp -d)
scripts="$PALI/scripts/shrincs-dev"
"$EELS_PYTHON" contracts/test/eels/run.py --emit-template "$SOLC" > "$work/template.hex"
hash=$(cast keccak "$(cat "$work/template.hex")")
node "$scripts/eip8141-native-account-fixture.mjs" "$work/template.hex" "$hash" --proxy > "$work/frames.json"
contracts/test/eels/run.sh "$work/frames.json" "$scripts/private-signer.wasm" "$work/native-node-fixture.json"

for role in owner approver birth replace retire-solo retire-dual early-solo early timeout-solo timeout-dual; do
  node "$scripts/eip8141-guardian-fixture.mjs" "$work/template.hex" "$role" reference > "$work/$role.json"
  EELS_CHAIN_ID=5757 contracts/test/eels/run.sh "$work/$role.json" "$scripts/private-signer.wasm"
done
```

The five standard profiles export a prefunded allocation, signed transactions,
receipts and expected state when given a third argument. CI checks the artifact
hashes. Each block carries one transaction. The install and revert cases check
that the signed successor survives application failure. Value cases exercise
two direct payments, a revert and a forwarded payment.

| Wallet option | EELS_CHAIN_ID | CI artifact |
| --- | --- | --- |
| `--proxy` | 31337 | `native-frame-node-fixture` |
| `--proxy-value` | 31337 | `native-frame-value-fixture` |
| `--proxy-priced` | 31337 | `native-frame-priced-fixture` |
| `--proxy-priced-value` | 31337 | `native-frame-priced-value-fixture` |
| `--proxy-priced-value-5757` | 5757 | `native-frame-5757-fixture` |

The Guardian cases check proxy events and account state directly in the VM.
The 16-transaction `owner` and `approver` sequences exercise consent using
each surviving key, including a frozen request and an attempted recovery
without consent. Kind 3 records approval even if the application reverts
and transfers nothing. The eight-transaction `birth` sequence enables protection
during deployment, cancels a payment and transitions to recovery only.
The same cancellation must fail if the queued digest changes at the same
nonce. Replaying a first freeze at queue expiry must emit the last stored
digest and leave the original branch unchanged.

The six-transaction `replace` case rejects the signed replacement one second
early, then accepts it at the first freeze's deadline. It checks the paired
approval and policy events, epoch change and a new delayed payment.
The VM starts with two copies of the same recovery runtime and distinct
single-guardian identities in storage. The Foundry tests check the
constructors. Qualify deployment addresses and wallet identity checks
separately.

The six timeout scenarios exercise retirement, early approval and recovery
without a spending key on both single-key and protected accounts. The protected
cases use a two-day spending delay. A failed call one second before fallback
leaves the account frozen. Recovery succeeds at fallback and fails at expiry.
A final payment checks which keys and delay remain in force.

The test harness registers a checksum-pinned SHRINCS WASM verifier at
`0x0102` in the Bogota reference VM and assigns it a fixed 250,000 gas.
This price is local to the reference tests. On zkSYS 5757 the bootloader
verifies SHRINCS in native Rust and meters the selected signature path.
The ten Guardian sequences cover 77 reference transactions. Run
`contracts/test-frame-account.sh` for the timing, threshold, epoch and
chain-only request readback tests.
Foundry seeds proxy state where native Frames are unavailable. Qualify signed
timeout approval and rejection, native fees, public admission, indexing and
proof settlement on the matched zkOS stack separately.
