# SHA-256 SHRINCS development verifier

The isolated zkOS candidate verifies both paths of the Bitcoin SHRINCS draft. The
development hook at `0x0102` accepts a resolved 32-byte message, opens the public
key alias and verifies the signature using the 48-byte draft public key. Wallets
can use a short stateful signature when they hold exclusive signing state and a
5,777-byte stateless signature immediately after restoring a seed. Both verify
under the same public key. [Pinned signature specification](https://github.com/SHRINCS/shrincs-bip/blob/0dc3bf328c2e20527e726a8b09f76b4613740c7e/SHRINCS.md)

The call input is `SHA256(public_key) || resolved_message || public_key || signature`.
A valid call succeeds with empty output. A malformed input, a key mismatch or a bad
signature produces a failed call. Code that uses EIP-8141 proof frames must check
success or failure at this boundary. Check the active guest identity and feature before interpreting a direct call: V32 treats the unregistered address as an empty account and returns success even for invalid inputs. The alias authenticates the public key only.
Account ownership, a blinded rollover commitment and authorization of the next key
belong to the transaction validation layer. The draft assigns no SHRINCS protocol
verifier address. [EIP-8141 proof frames](https://eips.ethereum.org/EIPS/eip-8141#proof-frames)

The hook charges 250,000 execution gas and 100,000,000 native units upfront in its test configuration. On rejection the hook interface exhausts the remaining forwarded gas. The rejected direct-call fixtures use the full 500,000 transaction gas allowance. Production pricing requires calibration against valid
and rejected inputs on both paths. The Bitcoin draft gives an average of about
1,578 SHA-256 compressions for stateless verification and about 1.71 million
for stateless signing. Verification ranges from 467 to 2,792 compressions on a
32-byte message with an empty context. Transaction order does not select a cost.
[Draft cost model](https://github.com/SHRINCS/shrincs-bip/blob/0dc3bf328c2e20527e726a8b09f76b4613740c7e/impl/meta/stateless_params.py)

## Reproduction

Run `scripts/prepare-shrincs-dev-os.sh /path/to/new/checkout` from the server checkout.
The preparation command verifies both the canonical V32 source tree and the resulting
patched tree. The separate checkout exposes the `dev-shrincs-claim` build feature.
The default release path omits this feature. With the repository's Cargo
Airbender plugin installed, run these commands from the prepared OS checkout.

```sh
(cd zksync_os && cargo airbender build --app-name for_tests --release -- --locked --features proving,for_tests,dev-shrincs-claim)
OVERRIDE_ZKSYNC_OS_PATH="$PWD/zksync_os" ZKSYNC_USE_CUDA_STUBS=1 ZKSYNC_RISC_V_RUN=1 \
  cargo test --locked --release -p precompiles --features dev-shrincs-claim dev_shrincs_claim_direct_calls
```

The two positive fixtures use Pali development signatures over EIP-8141 frame
signing hashes. The hook receives the resolved digest. The test invokes it with
ordinary signed transactions.

The same 16-call corpus passed in forward execution and native prover-input
execution. Two valid claims succeeded with empty output and 14 invalid ones
failed. The RISC-V run matched the forward batch storage-diff hash. The test
guest app.bin SHA-256 was
`fd80e292d3378c21d7cbb86552723357a606653f68b65bcf44b39e38d4a30632`.
This was guest execution. Generating a proof for a new guest and verifying it
against settlement are separate release checks.

The candidate supplies the cryptographic claim check. An end-to-end native frame
transaction still needs type-6 decoding and signing-hash rules in the server and
guest, stateful mempool validation, frame execution and receipts, and authenticated
nonce and key rotation across a reverted user call. A future release of that
program needs a matching guest, verifier key and settlement proof.
