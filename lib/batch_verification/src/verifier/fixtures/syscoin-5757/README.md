# Syscoin v33 deposit replay fixture

The test uses chain 5757, settlement chain 57, protocol 0.33.2 and Syscoin PoDA.
Its parent is an isolated Anvil chain with genesis
`0xf7ac45794e828c41a3bca1afe2603e32f6b6ed85ed8618327a860e91a301aff6`.
The public NEVM genesis check in the node remains mandatory.

## Reproduce the inputs

Use Syscoin Era contracts at `70f0cf3eb0577b99e77a6d1d14607af5cb2513b7`.
Follow `tools/zksync-os-genesis-gen/qualification/README.md` with
`--syscoin-direct-5757`. The unmodified genesis file has SHA-256
`8f9777759c12a8410299de96a239f4da09772136c3022c6e6a7abada99013c16`.
The selected 5757-v33.2 profile has SHA-256
`f0fd462b7b34f013edd5ccdad4e7ad92728de6fb787be8e7627dbd97a83766e2`.

The upgrade and first three zero-value requests come from the isolated
`l1-contracts/test/gkr-settlement/registration.py` rehearsal. For the fourth
request the local test payer called Bridgehub `requestL2TransactionDirect`
to transfer 2 SYS to the reference Pali sender, with empty calldata, no factory
dependencies, 3,000,000 L2 gas and 800 gas per pubdata byte. At 10 gwei on the
parent, the base cost added 0.001125 SYS. The five captures are unmodified
log objects from this run. A new deployment can produce different hashes and
addresses. Check the registration and the matching transaction receipts before
refreshing these files.

## Replay

```sh
cargo test --locked -p zksync_os_batch_verification --lib registered_v33_reopens_5757
```

The service block initializes the settlement chain. The following block
consumes the four ordered requests. The test rebuilds the parent state from
the archived service record, reopens the historical RocksDB tree twice and
checks the balance, statement, serialized commit data, pubdata and witness.
It rejects the wrong settlement chain and an already advanced parent.
This checks deterministic local batch replay. Full node restart with L1
commit, revert, recommit and execution, public finality, signing, proof
generation and a paid withdrawal require separate qualification.
