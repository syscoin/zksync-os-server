# Syscoin v33 deposit replay fixture

The test uses chain 5757, settlement chain 57, protocol 0.33.2 and Syscoin PoDA.
Its parent is an isolated Anvil chain with genesis
`0xf7ac45794e828c41a3bca1afe2603e32f6b6ed85ed8618327a860e91a301aff6`.
The public NEVM genesis check in the node remains mandatory.

## Reproduce the inputs

Use Syscoin Era contracts at `0f16ce3e602b13c69a86c12a8edef85902f7d9b3`.
Follow `tools/zksync-os-genesis-gen/qualification/README.md` with
`--syscoin-direct-5757`. The unmodified genesis file has SHA-256
`8f9777759c12a8410299de96a239f4da09772136c3022c6e6a7abada99013c16`.
The selected 5757-v33.2 profile has SHA-256
`701d60562c8984b1d8fc64fdfee965e5931d4ec7496267928ec83f77d272cff9`.

The upgrade and first three zero-value requests come from the isolated
`l1-contracts/test/gkr-settlement/registration.py` rehearsal. For the fourth
request the local test payer called Bridgehub `requestL2TransactionDirect`
to transfer 2 SYS to the reference Pali sender, with empty calldata, no factory
dependencies, 2,500,000 L2 gas and 800 gas per pubdata byte. Both funded requests
use the L2 recipient as the refund address. On the local parent, the UI generated
the same calldata and value through both wallet interfaces. An unlocked Anvil
account submitted those bytes as a legacy transaction at 10 gwei. This checks
the Bridgehub call. NEVM Frame submission still requires a separate test.

Each deposit prepaid 0.0009375 SYS at 375,000,000 wei per unit of L2 gas.
Each request used 348,000 gas. The 0.000807 SYS refund and the 2 SYS
principal together credited 2.000807 SYS. The transaction value on the parent
was 2.0009375 SYS before the separate parent execution fee.

All logs are from the same registration. A new deployment can produce different
hashes and addresses. Check the registration and the matching transaction
receipts before refreshing these files.

## Replay

```sh
cargo test --locked -p zksync_os_batch_verification --lib registered_v33_reopens_5757
```

The service block initializes the settlement chain. The external node replays
this block and signs the version 5 commit data, including its local chain
configuration hash. The archived logs supply the inputs for this test. They
predate the new encoding, so the test does not demonstrate L1 acceptance.

The next block consumes the four ordered requests. The test rebuilds parent state from
the archived service record, reopens the historical RocksDB tree twice and
checks the balance, statement, serialized commit data, pubdata and witness.
It rejects the wrong settlement chain and an already advanced parent.
Each new stored commitment must equal the full guest statement.

## Spend the reopened credit

Two independent, disposable Pali accounts signed the two first-use Frames.
The replay never imports a wallet's account allocation. All funding comes
from the recorded priority requests on the same registered diamond.

| Batch | Input | Required result |
| --- | --- | --- |
| 1 | Genesis upgrade and settlement-chain setup | Parent 57 |
| 2 | Requests 0 through 3 | Payment account credited 2.000807 SYS |
| 3 | Request 4 to the deterministic deployment factory | Reference implementation deployed at `0x71e9258f6075db445bb4efef14c1336610e0d0c3` |
| 4 | `payment.hex` | Recipient credited 12,345 wei, payer charged 4,749,288,000 wei |
| 5 | Request 5 | Withdrawal account credited 2.000807 SYS |
| 6 | `withdrawal.hex` | One 1 SYS withdrawal message for chain 57 and a fee of 1,034,256,000 wei |

Request 4 uses the 5757 bootstrap deployment calldata, a zero salt,
10,000,000 L2 gas, 800 gas per pubdata byte and zero call value. Its
parent base cost is 0.00375 SYS. Request 5 repeats the parameters of
request 3 with the withdrawal account as the recipient. The registered
implementation initially has no code. The L2 test sets a base fee of
1,000 wei per gas for batches 3 through 6 and zero pubdata price.
The ordinary payment tips 5,000 wei per gas. The withdrawal tips zero.

The account test workflow regenerates the chain 5757 manifest and compares
its implementation address, deployment salt, initialization hash and runtime
hash with `account.json`. The registered replay checks the deployment request
and the code actually installed. Updating the account requires new deposit
destinations, signed transactions and guest statements together.

Both signed inputs use [Pali e341791f](https://github.com/syscoin/pali-wallet/commit/e341791f99080b86a59f928cc56fe254829925b6).
The payment must equal the first transaction in the workflow's
`--proxy-priced-value-5757` export, byte for byte. The withdrawal uses
the Pali stateless fixture signer with a separate test owner, the same first-use
template and a native InteropCenter transfer to
`0x4747474747474747474747474747474747474747` on 57. Its message preimage hashes to
`de0d8504651ff8d42fb94059d6cdd8cce450c8eab7725787e6a7be6e6c4af2ab`.
Both keys are public test material. Never fund these accounts on live networks.

The native Frame workflow regenerates both signed inputs with its pinned
Pali checkout. To check the withdrawal locally, set `PALI` to a checkout
with its locked ethers dependency installed and run from the Server root.

```sh
node contracts/test/check-registered-withdrawal.mjs "$PALI" \
  lib/batch_verification/src/verifier/fixtures/syscoin-5757
```

The check rebuilds the call from the registered recipient, SYS asset and
bundle salt. Pali selects its proof budget and signs with the stateless test
key. The output must match `withdrawal.hex` byte for byte. The host replay
below checks the resulting L2 message. Final L1 execution and payment need
separate evidence.

The previous isolated registration is available in [Server f4b3b94a](https://github.com/syscoin/zksync-os-server/tree/f4b3b94a866c3989880facaaaf583b0e54343a2b/lib/batch_verification/src/verifier/fixtures/syscoin-5757).
Its claims and restart records do not apply to this registration.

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
