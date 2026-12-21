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
parent, the base cost added 0.001125 SYS. The first five captures are unmodified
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

## Spend the reopened credit

Two independent, disposable Pali accounts signed the two first-use Frames.
The replay never imports a wallet's account allocation. All funding comes
from the recorded priority requests on the same registered diamond.

| Batch | Input | Required result |
| --- | --- | --- |
| 1 | Genesis upgrade and settlement-chain setup | Parent 57 |
| 2 | Requests 0 through 3 | Payment account credited 2 SYS |
| 3 | Request 4 to the deterministic deployment factory | Reference implementation deployed at `0xa0dd91464fa6603deb78245996041a6decdad8fb` |
| 4 | `payment.hex` | Recipient credited 12,345 wei, payer charged 4,749,042,000 wei |
| 5 | Request 5 | Withdrawal account credited 2 SYS |
| 6 | `withdrawal.hex` | One 1 SYS withdrawal message for chain 57 and a fee of 1,034,203,000 wei |

Request 4 uses the 5757 bootstrap deployment calldata, a zero salt,
10,000,000 L2 gas, 800 gas per pubdata byte and zero call value. Its
parent base cost is 0.00375 SYS. Request 5 repeats the parameters of
request 3 with the withdrawal account as the recipient. The registered
implementation initially has no code. The L2 test sets a base fee of
1,000 wei per gas for batches 3 through 6 and zero pubdata price.
The ordinary payment tips 5,000 wei per gas. The withdrawal tips zero.

The first payment is the first signed transaction from the
[Server wallet export](https://github.com/syscoin/zksync-os-server/actions/runs/50598159261)
with SHA-256 `2a0da0d50310c037950126491bb68cc523fb745d63b2ec04bf8e7cf106c056c8`.
The withdrawal is an earlier isolated Pali browser fixture for a native
InteropCenter transfer to `0x4747474747474747474747474747474747474747` on 57.
Its message preimage must hash to
`108a14693df26b18664bb53f29f026465aadd1b83e3563d22dea91f82d66c228`.
These signed test vectors are for offline replay only.

Run the extended test with the release host's 5757 feature. The basic
deposit test can pass on a host that cannot process either Frame.

```sh
expected="$PWD/lib/batch_verification/src/verifier/fixtures/syscoin-5757/guest-statements.sha256"
export ZKSYS_REGISTERED_WITNESS_DIRECTORY="$(mktemp -d)/inputs"
cargo test --locked -p zksync_os_batch_verification --lib \
  --features zk_os_forward_system_0_5_6/zksys-5757 \
  registered_5757_spends -- --ignored
(cd "$ZKSYS_REGISTERED_WITNESS_DIRECTORY" && sha256sum --check "$expected")
```

The optional export requires a new directory beneath an existing parent.
Each numbered subdirectory holds the witness as little-endian 32-bit words
and the 32-byte public input. The statement file pins the SHA-256 of each
binary public input matched to the 5757 guest in a local CPU replay.
The CI step regenerates and checks the host statements. It does not
prove the batches or execute the guest. A process restart across on-chain
commit, revert, recommit and execution, finalized settlement, claim and
recipient and operator payouts remain separate checks.
