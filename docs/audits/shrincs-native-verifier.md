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

Each of the 16 cases also ran through a contract that recorded the success bit and
a hash of the return data in storage. Forward execution and the RISC-V guest agreed
on those writes. The test guest with the fixed-size SHA-256 verifier had app.bin
SHA-256 `4fd480d2c2e881455192767cf6575b0a316e8ccef7c9b01cdc313e17d0f758d1`.

## Private payment block

The prepared checkout builds a separate RV32 program for the one-payment block.
These commands execute the native and RV32 paths on the same transactions.

```sh
cargo fetch --locked
cargo fetch --manifest-path zksync_os/Cargo.toml --locked
python3 scripts/development/build-private-payment-guest.py /tmp/shrincs-private-payment-guest
SHRINCS_PRIVATE_PAYMENT_GUEST=/tmp/shrincs-private-payment-guest ZKSYNC_USE_CUDA_STUBS=1 \
  cargo test --offline --locked --release -p zksync_os_api \
  --features dev-frame-payment --test dev_frame --test dev_payment
```

The guest checks storage reads against the parent flat-tree commitment and
derives the child commitment. Its output binds the parent and child roots and
next free slots, transaction identity, chain and block context, action status,
and fees. The host compares it with the independently applied state changes.
The fixture exercises a funded first spend, a successor using the stateless
fallback, and an authorized transfer whose action reverts.

For a fresh wallet session, build `--example private_payment_ledger` with the
same package and feature. Pali starts the pinned local executable and submits
signed frames over its standard input. The operator receives the sender address
and signed bytes. Pali retains the signing key and checks its nonce, successor
commitment and recipient balance against that session’s ledger. The process
keeps the private chain in memory.

For a persistent private chain, use `scripts/development/private-payment-node.py`
from the prepared OS checkout. The operator supplies a genesis file with the
initial account and balance, an authentication key, and the reviewed native
and RV32 executable hashes. The loopback JSON-RPC service records signed
transactions, receipts and state roots in SQLite. It re-executes the journal on
startup and checks the resulting roots before accepting another payment.
`scripts/development/test-private-payment-node.py --help` describes the
regression test inputs. Pali uses an encrypted account backup, pairs with the
operator, and retrieves receipts after a restart.

The node accepts an operator-owned, single-link regular pairing-key file with
mode 0400 or 0600. It checks the opened file descriptor and rejects macOS ACL
grants. The regression suite covers symlinks, hard links, FIFOs, broad mode
bits, and a real macOS extended read grant.

A stopped node can also export prover input for a specific committed wallet
payment. Supply the same genesis, guest, native executable and data directory
as the running service, plus `--export-witness-height HEIGHT` and
`--export-witness-dir NEW_DIRECTORY`. The operator replays the full journal
and checks the payment receipt before publishing `witness.u32le` and
`statement.json`. The statement includes the parent and child roots, transfer
status, fees and public input. Compare the verifier's output to that public
input and the receipt for the intended payment.

The guest builder captures the indexed Git tree before compiling. It checks out those
exact source bytes into a private directory and normalizes source paths and target
crate identities. The manifest records the source tree and SHA-256 digests of the
binary, text and ELF. The private payment machine uses the binary and text. A
macOS arm64 build and a Linux x86-64 build produced matching bytes for both files.

| Machine input | SHA-256 |
| --- | --- |
| `app.bin` | `c023a3a416fa65b0aaf9c84ee4c3622838e1f8ad5744d063f9a7b06ee48e3034` |
| `app.text` | `d88e22a9af55834d2b82da46bd614041d24de0d7d95ccd35e18536d2adbe4342` |

Each machine ran the funded first spend, stateless successor and reverted action.
The build records the host-specific ELF separately for debugging.

The separate development block API consumes a Pali-signed type-6 native payment
from an OS transaction queue. It reads the funded sender from the parent state,
checks the proof and the previously installed commitment, charges fees, advances
the nonce and writes the signed successor. The tests reopen the returned state for
a second spend. When the action cannot pay the transfer after fee escrow, the
nonce and key rotation persist. A failed authorization leaves the ledger untouched.

This profile supports one payment per private block and plain value transfers to
accounts without code. The authorization write is a zkSYS extension. The draft
executes VERIFY as STATICCALL and only APPROVE has protocol-defined side effects.
The profile has its own test gas schedule. Public V32 RPC admission, Ethereum
frame receipts and a settlement proof for this payment program are outside the
verified path. [EIP-8141 validation rules](https://eips.ethereum.org/EIPS/eip-8141)
