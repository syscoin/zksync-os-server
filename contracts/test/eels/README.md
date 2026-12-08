# Native account reference execution

This private qualification runs a prefunded zkSYS account through Ethereum’s Bogota reference VM. The VM registers the Syscoin SHRINCS claim verifier at `0x0102` using Pali’s checksum-pinned WASM. The first signed transaction deploys the account and installs its guardian module. The second signs with the restored-wallet fallback and calls a reverting contract. The test reads the account after each transaction and decodes its receipt from the receipt trie.

Use Python from the locked Bogota environment at commit `4e1f4b2e6ffb207fdbb9dc57d4ceff126554f173`, solc 0.8.28, and Foundry 1.7.1. Set `PALI` to a checkout of the wallet at `dbfc816a36b126726ef023216420962632c5a3fb` with its locked JavaScript dependencies installed. Run these commands from the server repository root.

```sh
export EELS_PYTHON=/path/to/execution-specs/.venv/bin/python
export SOLC=/path/to/solc-0.8.28
work=$(mktemp -d)
"$EELS_PYTHON" contracts/test/eels/run.py --emit-template "$SOLC" > "$work/template.hex"
hash=$(cast keccak "$(cat "$work/template.hex")")
node "$PALI/scripts/shrincs-dev/eip8141-native-account-fixture.mjs" "$work/template.hex" "$hash" --proxy > "$work/frames.json"
contracts/test/eels/run.sh "$work/frames.json" "$PALI/scripts/shrincs-dev/private-signer.wasm" "$work/native-node-fixture.json"
```

The fixture uses an execution price of 250,000 gas for native verification. The EELS run charges 818,338 gas for deployment and guardian installation and 400,460 gas for the following reverted action. Both transactions leave the signed successor installed. The node’s public mempool limits, zkSYS guest execution and settlement require separate qualification. Run `contracts/test-frame-account.sh` for the guardian voting and recovery tests.

The optional final argument exports the compiled genesis allocation, signed transactions, frame receipts, and expected account state. Hosted CI publishes the same JSON in the `native-frame-node-fixture` artifact after checking its SHA-256. Each expected block contains one transaction. Its header gas accounts for the two gas dimensions while receipt gas tracks the amount charged.
