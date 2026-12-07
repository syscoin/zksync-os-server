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

## First funding from Ethereum

An Ethereum account can pay for a deposit to a different zkSYS account. Its L1
signature authorizes the deposit. Subsequent zkSYS spends must be authorized by
the destination account's PQ key. The current native ingress converts the
beneficiary to a 20-byte address and submits empty L2 calldata. The ERC-20
ingress also forwards a 20-byte beneficiary. Neither path transports a full
birth commitment today. [Native ingress](https://github.com/syscoin/zksys-bridge/blob/20ceaab28220dce7c6b6a0d8fb53054adc180eb9/solidity/contracts/NativeIngressRouter.sol#L145-L186) · [ERC-20 ingress](https://github.com/syscoin/zksys-bridge/blob/20ceaab28220dce7c6b6a0d8fb53054adc180eb9/solidity/contracts/IngressRouter.sol#L283-L321)

For a bridge-funded native account, the proposed first deposit authenticates
the destination chain, account policy, signature suite and full 32-byte birth
commitment. The destination verifies the derived address and installs the birth
binding atomically with crediting the funds. Future deposits check the same
immutable binding and preserve the current key and nonce. A conflicting deposit
needs a recoverable principal refund even when a separate sponsor pays for gas.
The fast and canonical paths must agree on the beneficiary and deliver each
deposit once. These are integration requirements for the bridge and zkOS.

## Contract signatures

A contract calling `0x0102` supplies a public key and a digest. A successful
result establishes that the key signed the digest. To authorize a permit for a
particular account, the application also needs that account's authorization
for the key or an authenticated claim bound to the permit. A contract cannot
infer ownership of a stable 20-byte account from the verifier's boolean result.
Ethereum's existing `ECRECOVER` interface uses secp256k1. Draft EIP-8151 proposes
restricting its results for migrated accounts. Draft EIP-8141 discusses a
possible future way to reference a previously verified claim inside the same
transaction. [EIP-8151](https://eips.ethereum.org/EIPS/eip-8151) · [EIP-8141](https://eips.ethereum.org/EIPS/eip-8141#ecrecover-from-claims)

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
