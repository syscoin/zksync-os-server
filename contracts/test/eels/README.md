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

for role in owner approver notice-approver birth replace retire-solo retire-dual required-solo freeze-only timeout-solo timeout-dual; do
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

The eleven Guardian scenarios check 92 signed transactions against the proxy and
a preinstalled one-of-one recovery module. The fixture uses a 60-second
recovery delay, a 3,600-second recovery window and a two-day spending delay
when enabled. The threshold vote starts both delays in sequence. A vote alone
leaves payments and the existing queue intact.

| Scenario | What the reference VM checks |
| --- | --- |
| `owner`, `approver` | Each surviving key separately completes required recovery. The proxy emits approval and recovery in the same receipt and installs the proposed keys. The guardian alone cannot finish. |
| `notice-approver` | During notice, a signed queue advances the owner. Approver consent at readiness installs both same-seed replacements two rotations ahead of their vote-time counters. The new keys queue and release a payment. |
| `required-solo` | The regular account pays during notice. Its owner completes recovery and the module detaches. |
| `timeout-solo`, `timeout-dual` | Guardian-only completion fails one second early, succeeds at readiness and fails at expiry. Recovery clears an outstanding payment. |
| `retire-solo`, `retire-dual` | All spending keys together can immediately decline a named request. Declining removes recovery and preserves any spending protection. |
| `freeze-only` | A separate emergency freeze expires after seven days. Neither spending nor expiry rearms it. Both keys reinstall the policy, then decline a new freeze without a proposal. |
| `replace` | Both keys can replace the guardian while frozen. The same signed replacement is rejected at the deadline. |
| `birth` | Enable protection during deployment, cancel a payment, switch to recovery only and pay with the new owner. |

Additional branches replay the same signed approval at readiness, one second
early and at exclusive expiry. They also check queue expiry, changed payment
digests and the original digest in a late freeze event. The VM checks that a
reverted application still consumes the signing key and transfers no funds.

The harness registers a checksum-pinned SHRINCS WASM verifier at `0x0102`
in Bogota at a fixed reference price of 250,000 gas. The native zkSYS 5757
bootloader meters each signature path separately. Generate native inputs by
replacing `reference` with `native` in the Guardian generator command. Run
`contracts/test-frame-account.sh` for constructor, threshold, epoch and
chain-only request readback tests. Qualify public admission, deployment
identity and proof settlement separately.
