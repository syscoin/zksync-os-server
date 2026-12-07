# Candidate native SLH-DSA-SHAKE-128-24 verifier

The candidate zkOS provides a native SHAKE verifier at `0x0102`. An EVM caller can
call that address directly. The host and proving guest register the same system
function. Its input is a 16-byte public seed and a 16-byte root, each right-padded
to 32 bytes, followed by a 32-byte message and a 3,856-byte signature. With
sufficient resources the return value is a 32-byte word, one for a valid signature
and zero otherwise. Existing SHA2 signatures use `0x0101`.

Protocol-level accounts can invoke the verifier from native transaction validation
without deploying a Pali contract. A native PQ transaction still requires an
envelope and a consensus handler that authenticates the sender, checks the nonce,
charges fees and enforces the account's key state. The candidate provides only
signature verification. Release activation requires a matching guest, verification
key and settlement qualification.

## Reproduce the candidate

From the server repository, specify a fresh checkout path:

```sh
scripts/prepare-slh-shake-os.sh /path/to/new/checkout
cd /path/to/new/checkout
cargo test --release --locked -p basic_system --lib slh_dsa
ZKSYNC_USE_CUDA_STUBS=1 cargo test --release --locked -p precompiles \
  --features forward_system/production test_syscoin_slh_dsa_shake_128_24_profile_routing
```

The preparation script verifies the canonical V32 OS tree before applying the
candidate delta and checks the resulting tree `df21aa3a8d8976b071c4e725da073761a1876200`.
The verifier tests cover independent signed vectors, changed messages and
signatures, invalid input, insufficient resources and cross-profile rejection.
The routing test exercises direct transactions and calls through an EVM forwarder.

## Guest execution check

Two signed transactions called an EVM contract that stored the word returned by
`0x0102`. Starting from the same state, candidate native execution and the
RISC-V guest agreed on public input
`0x0d5269d1441da5c65d7948f0d046f966c51ed226c73587035dc5d2b2995fdd11`
with the valid SHAKE result stored. On the released 57001 guest the address
returned empty data, the stored word was zero, and its baseline native execution
agreed with that guest on
`0xf6b2309c113b6f2048e41be4bd89e7ad7932d9c0aeaa6a8010d5025aed774ac0`.
For two valid SHA2 calls at `0x0101`, both guests and candidate native execution
agreed on
`0xbc2cf29a76141098df5371e1e84a0361f7e789f210cd2c62182ed08f9009e584`.
These checks used guest simulation. Proof generation and settlement remain pending.
