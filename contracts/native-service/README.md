# Native senior proving service rehearsal

Experimental direct settlement from zkSYS 5757 to NEVM 57. This directory is isolated from v32 contracts and launch scripts. It contains no production addresses, signing authority or live token transfers.

## Run

Use the server repository containing commit `4726f87e` and the Syscoin Era fork containing `9aad6882`. Initialize the server submodule `integration-tests/test-contracts/lib/openzeppelin-contracts` and Era's `lib/forge-std` and both OpenZeppelin v4 submodules. With Foundry and solc 0.8.28 installed, run

```sh
contracts/native-service/test.sh /path/to/syscoin/era-contracts
```

Set `SOLC` to a local compiler path if necessary. The runner stages pinned Git objects in a temporary directory and applies `v33-direct.patch` there. Existing v32 test targets stay unchanged. The patch replaces the Gateway route in that temporary copy only. Its signed duty format is incompatible with v32.

## Tested boundaries

The v33 Executor and native adapter process one synthetic committed batch per proof. The gate recomputes the statement and requires a matching signed duty receipt ID. The identity is Keccak over the recursion hash and full statement, independent of the worker. A late receipt lets the same endorsed package retry. Publication occurs after the verified batch count advances.

Two bootstrap duties qualify a senior account. The roster draw selects a non-sequencer operator. During paid service both the sequencer and the selected operator sign the package. A NEVM outbox sends a Bridgehub request whose execution and registry chain IDs both equal 5757. The receiver requires the aliased outbox sender and rejects duplicate credit. After two paid duties the senior account claims the fixture bonus.

The test simulates committed state, proof-index responses at `0x67`, membership updates, timelock roles, an empty priority queue, roster inclusion, draw entropy and Bridgehub transport. It exercises actual gate and receiver checks. It does not verify a native proof or perform a cross-chain delivery on live nodes. Gas totals include setup and multiple simulated transactions.

## Decisions before deployment

- Confirm the proposed replacement of the wrapper's work with independent endorsement. In this test the endorser is also the worker and is distinct from the sequencer. Both service flags remain required. Account and operator sign the subscription. The operator signs the child duty including the receipt ID, slot, attempt and assignment. Fixture signatures use test-only ECDSA identities.
- Implement persistent assignment, slot ownership, retries and dispatcher recovery. A receipt proves the statement under the selected profile. It cannot identify who computed the proof.
- Confirm quota, service period, beneficiary policy and deployment roles. The original issuer lets the senior account choose a nonzero claim receiver. The subscribed beneficiary does not constrain that choice. The issuance curve, token, membership and reward-weight contracts are unchanged.
- Pin authorized deployed code and addresses, verify exclusive prover roles and priority-mode behavior, and qualify finality, sender aliasing, relay funding and retries. Run real proofs through registered batches and the child claim in one network test before enabling payments.
