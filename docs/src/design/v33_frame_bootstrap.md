# zkSYS V33 Frame bootstrap

This is the wallet-account bootstrap inventory for zkSYS **5757**, settling directly on NEVM **57**. It does not change the genesis overlay, proof parameters, settlement/deposit contracts, protocol-owned predeploys, or legacy networks. It is not a deployment receipt.

Use the compiler and Foundry pinned by the Native frame account workflow to
generate the five offline review manifests. Select the chain and account
profile together before deriving a funding address.

```sh
solc=/path/to/solc-0.8.28
python3 contracts/frame-bootstrap.py --solc "$solc" --chain-id 5757 --profile shared > frame-bootstrap.json
for chain in 57 5700; do
  python3 contracts/frame-bootstrap.py --solc "$solc" --chain-id "$chain" --profile ordinary > "nevm-ordinary-$chain.json"
  python3 contracts/frame-bootstrap.py --solc "$solc" --chain-id "$chain" --profile guardian > "nevm-$chain.json"
done
```

Check each SHA-256 against `.github/workflows/native-frame-account.yml`.
Omitting both options still selects 5757 shared. For compatibility, omitting
`--profile` on 57 or 5700 still generates the Guardian manifest.

| Chain IDs | Profile | Implementation |
| --- | --- | --- |
| 5757 | shared | `0xdeef7ecc03f37e06cdd4535bafcb9a62ea070797` |
| 57 and 5700 | ordinary | `0xdeef7ecc03f37e06cdd4535bafcb9a62ea070797` |
| 57 and 5700 | guardian | `0x53a368f6e7aaa269d4338be64f25e81cc3d66a8b` |

The ordinary NEVM profiles share implementation and proxy bytecode with
5757. Each manifest carries its own execution chain ID, which enters the
initial owner commitment. Only the 5757 manifest includes `settlementChainId`.
CI checks the pinned Pali profile selection and all five predicted proxy
addresses offline with one synthetic owner and deployment salt. These
test addresses must never receive funds.

The recovery creation prefix before constructor arguments has Keccak-256
`0x4268f0a4914164960e8c655b0a4e8d5bce8421b43299f5dbbf2ae9cac126194e`.

| Artifact | Scope |
| --- | --- |
| CREATE2 factory at `0x4e59…956c` | Existing prerequisite. Verify its runtime hash independently against the launch chain / qualified genesis. Do not deploy another factory. |
| Native SHRINCS PROOF verifier `0x0102` | Provided by the zkOS execution profile, not a Solidity deployment. Qualify it through the ordinary public-target node path. |
| Frame account implementation | The only shared wallet contract in this manifest. It is deployed through the checked factory, using the pinned creation bytes and salt. Verify the resulting immutable runtime hash. |
| Frame account proxy | Deployed per account. The initial owner commitment completes the init code. The address is bound to the implementation and its runtime hash. |
| Guardian recovery module | Deployed per account only if recovery is configured. Its account, guardian set, threshold, delay and expiry window come from the constructor, not from global bootstrap. |

There is no ERC-4337 EntryPoint, bundler, SimpleAccount or wallet paymaster deployment in this Server profile. In particular, protocol L1 transaction fields historically named `paymaster` are not a reason to deploy a wallet paymaster or to change protocol transaction encoding. Multicall3 is not a prerequisite for Frame auth or guardian recovery; an application may define it independently if it demonstrably needs it. The private `ordinary_private_fixture --prepare-release-genesis` example does not produce the 5757 release image.

## Optional shared Permit2 deployment

For a launch with Permit2, include the separate Permit2 review manifest alongside
the Frame inventory for that chain. Both use the same CREATE2 factory. Permit2
is shared once per chain, independent of proxy creation. Frame authentication,
recovery, genesis and historical wallet manifests remain unchanged. Neither
manifest authorizes deployment or grants any token or router allowance.

Use the workflow's pinned Foundry and two compiler versions. The Permit2 build
uses solc 0.8.17 and the rehearsal uses 0.8.28. Prepare the pinned
[Uniswap source](https://github.com/Uniswap/permit2/tree/a9f1e5cd88aa4899b027861837498353857a1f50)
and its Solmate submodule outside the server checkout. From the server root run

```sh
src=$(mktemp -d)
git clone https://github.com/Uniswap/permit2.git "$src"
git -C "$src" checkout --detach a9f1e5cd88aa4899b027861837498353857a1f50
git -C "$src" submodule update --init lib/solmate
python3 contracts/test/check-permit2-bootstrap.py --permit2 "$src" \
  --solc /path/to/solc-0.8.17 --test-solc /path/to/solc-0.8.28
for chain in 57 5700 5757; do
  python3 contracts/permit2-bootstrap.py --permit2 "$src" --solc /path/to/solc-0.8.17 \
    --chain-id "$chain" > "permit2-$chain.json" || exit 1
done
```

The compiler reads pinned Git blobs. Its creation code must match the
[verified Permit2 creation bytes](https://etherscan.io/address/0x000000000022D473030F116dDEE9F6B43aC78BA3#code)
with Keccak-256 `0xe2be1e05eedf35dacd66c65c862f8150ff9ab4b6b24b9bbe62be71b6b16cf0f8`.
The [upstream salt](https://github.com/Uniswap/permit2/blob/a9f1e5cd88aa4899b027861837498353857a1f50/script/DeployPermit2.s.sol)
and checked factory yield `0x000000000022D473030F116dDEE9F6B43aC78BA3` on
NEVM 57, Tanenbaum 5700 and zkSYS V33 5757. The constructor caches the
chain ID and domain, so each runtime hash differs. Never copy another
chain's runtime.

Review the intended chain and factory code before any separately authorized
deployment. For a vacant target the factory input is the 32-byte salt followed
by the creation code, with zero value. If code is present, require an exact
match and skip deployment. Stop on any discrepancy. To check an existing or
new deployment, collect `eth_chainId`, both `eth_getCode` results and Permit2's
`DOMAIN_SEPARATOR()` at one independently verified block. Save the following
JSON shape with actual lowercase hex values and rerun the same generator with
`--check-deployed snapshot.json`.

```json
{
  "chainId": 5757,
  "blockHash": "0x…",
  "code": {
    "0x4e59b44847b379578588920ca78fbf26c0b4956c": "0x…",
    "0x000000000022d473030f116ddee9f6b43ac78ba3": "0x…"
  },
  "domainSeparator": "0x…"
}
```

An unchecked manifest only describes the expected deployment. The offline
check validates supplied bytes and leaves block provenance and finality to
the operator. Before enabling a router, verify its own deployment separately.
Review and revoke ERC-20 approvals and Permit2 allowances independently.
A change of signing key cannot cancel stored allowances.

## Compatibility with Ethereum Frames

The wallet can share the Frame encoder and Guardian policy with a future
Ethereum account. This implementation requires zkSYS SHRINCS for both the
PROOF target and the claim. The [EIP-8141 draft](https://eips.ethereum.org/EIPS/eip-8141#protocol-verifiers)
uses a different key, witness and claim for leanSPHINCS at `0x81a3`.
An Ethereum deployment needs its own authentication checks, gas calculations
and verified deployment manifest. A verifier address supplied at registration
would leave the other checks unchanged.

## Checked calls

The wallet chooses which calls require a boolean success result. For these it
encodes a single `executeChecked` operation in a zero-value SENDER frame
targeting the account. The first four bytes are `0x4e9b1d08`, derived from
`bytes4(keccak256("PaliFrameAccount.executeChecked.packed.v1"))`. The next
20 bytes are the target address. The remainder is the original calldata,
up to 24 KiB, with no padding or length prefix. The frame already delimits
the payload. Dapps supply ordinary calls through `wallet_sendCalls`.

The account forwards the payload to another contract as the owner. It reverts unless the call succeeds and returns exactly
one 32-byte word equal to 1. The account never interprets the inner selector.
Call methods with no return value directly.

Only an authenticated self frame after rotation in the same transaction can
use this operation. It is disabled under Guardian protection. Use the standard
`0x04` join flag between application frames and leave the rotation outside
the group. A failed check restores all application state, including prior
allowances. The fees, transaction nonce and owner rotation persist. A successful
return alone cannot establish that a swap delivered the expected amount.

## Receiving tokens

A deployed Frame account has code. Safe ERC-721 and ERC-1155 transfers therefore
ask it to acknowledge delivery. The receiver handles single NFTs and single or
batched ERC-1155 transfers even under a freeze. Receiving needs no signature,
changes no spending permissions and does not rotate keys. Acknowledging a token
does not establish its authenticity. Unsolicited tokens can arrive.

The proxy reports ERC-165, ERC-721 Receiver, ERC-1155 Receiver and ERC-1271.
An ERC-1271 interface check describes the available method. The current policy
still decides whether a particular signature is valid.

Ordinary ERC-20 transfers need no callback. ERC-721 safe transfers call
`onERC721Received`. ERC-1155 uses `onERC1155Received` for single transfers
and `onERC1155BatchReceived` for batches. The combined receiver ID is
`0x4e2312e0`. The fourth function, `supportsInterface`, reports these
interfaces. ERC-1155 batch receipt is independent of wallet transaction batching.

Use ERC-20 `transfer` where supported. The account does not register an
[ERC-777](https://eips.ethereum.org/EIPS/eip-777) recipient with ERC-1820.
Native `send` to a deployed proxy reverts. The proxy also rejects
[ERC-1363](https://eips.ethereum.org/EIPS/eip-1363) transfer and approval
callbacks. An application that expects the proxy to act on an allowance
must use a different integration.

Both implementation addresses and all derived proxy addresses change with this
revision. Recompute the address before funding. Keep the old profile for any
existing deposits. The registered 5757 deposit replay uses the original
implementation and signed transactions. The reference workflow checks that
replay separately from new address derivation.

## Sign-in and destination confirmation

For a single-owner proxy, [ERC-1271](https://eips.ethereum.org/EIPS/eip-1271)
`isValidSignature` checks a message without paying a fee or advancing the owner.
The wallet reviews a SIWE request (`personal_sign`) or a typed bridge request for recipient confirmation or native registration
(`eth_signTypedData_v4`). The relying party supplies the exact personal-message
or typed-data digest and enforces its own challenge, origin and expiry checks.
The account binds that digest to its chain ID, proxy address and current owner
rotation. A validator, freeze, secondary approval or recovery policy disables
this single-owner check.

The owner commitment binds the hashes of independent message and payment
public keys. The 5,857-byte witness contains the payment public-key hash
(32 bytes), message public key (48 bytes) and stateless signature (5,777
bytes). The account verifies this through ordinary read-only EVM calls.
Before deployment the wallet wraps the witness per
[ERC-6492](https://eips.ethereum.org/EIPS/eip-6492). Simulate the pinned
factory call and verification together. A login never requires sending a
transaction. Test both states with `PaliFrameMessage.t.sol` and the workflow's
pinned wallet fixture.

The account program and initial commitment determine its address. Regenerate
the launch manifest and derived receiving addresses together before funding.

## Spending and recovery on the same account

Set protection on the deployed proxy. Its address and balance stay in place.
The wallet uses separate SHRINCS keys for the owner and approver. During setup
Pali verifies a stateless confirmation from the proposed approval key.
Installing or replacing a guardian also requires that account's owner
and, when protected, its approver to confirm the specific invitation in
Pali. These wallet checks cannot authorize a transaction. The contract
enforces the existing spending policy until the change succeeds.
To spend, both keys prove the same digest through `0x0102`.
The account checks both proofs and key rotations before executing the call.
With zero delay both keys sign immediately. With a delay the owner can
queue only an exact digest, with zero tip and a capped fee. The request
cannot pay the recipient. Both keys authorize the matching call at or after
the deadline and before the seven-day window closes. Both can sign
`cancelProtected(bytes32)` for the queued digest before the window closes.
A different queue at the same nonce requires fresh approval.
The active policy also applies to requests to weaken it.
Review existing token allowances before enabling protection.
They can permit transfers outside the account.

The delay uses the inclusion block's L2 timestamp. The zkOS proof binds
the batch timestamps and NEVM bounds them at commit. A late batch or
late alert reduces the time available to respond. A 48-hour policy does
not guarantee 48 hours of notice.

### Recovery on the same proxy

Pali’s single guardian starts recovery by voting for the exact replacement
keys. The proposal binds the chain, module, account, commitments, rotations,
policy epoch and salt. The vote leaves spending and queued payments alone.
If the threshold is reached at time `T`, the execution window opens at
`T + protectionDelay + delay` (inclusive) and closes `window` seconds later
(exclusive). After expiry, start a new proposal with a fresh salt.

| Account | Who finishes if a key is required? | Who can veto and remove the guardian? | After recovery |
| --- | --- | --- | --- |
| Regular | Owner | Owner | Module removed |
| Protected | Either spending key | Both keys together | Both roles, module and policy retained |

At execution, the new owner rotation must exceed the live owner rotation.
The same rule applies independently to the approval key when installed.
Both checks include rotations during the delay and the key used for consent.
Pali initially leaves two steps of headroom per role. If the owner starts at
10 and targets 12, a consent rotation from 11 to 12 would make that request
stale. If no permitted signer remains, veto where appropriate or let the request
expire and prepare a fresh proposal. A failed callback cannot install either key.
The account enforces increasing counters. Only the wallet knows how it
derived the keys from its seed. Preserve the wallet signing journal.

When a key is required, `decideRecovery(module, epoch, proposal, opensAt, true)`
approves and installs the keys in one call. Consent lasts only for that call.
Waiting never waives the key requirement. When it is off, the guardian can
finish alone and anyone can submit `execute(bytes32)` for the exact proposal
during the window.

Read both contracts at one canonical block. Match `recoveryState()` to
`recoveryEpoch()` and recompute the proposal ID from `currentRequest()`.
Decisions bind the exact opening time and use zero tip. Protected decisions
with one signature also obey the single-key fee cap.

Only Protected accounts allow `freeze(epoch)`. This separate vote clears the
queue and pauses spending for seven days. With Pali’s default 48-hour spending
and 48-hour recovery delays and seven-day window, recovery opens on day 4
and expires on day 11. A freeze starting at `T` ends on day 7, leaving three
days to finish while frozen. Normal spending resumes at `freezeUntil()`. Neither
expiry changes keys or renews a used freeze.

`decideRecovery(..., false)` vetoes the current proposal, removes the guardian
and ends any freeze in one action. A named proposal can be rejected immediately
or even after expiry while still current. During the window, transaction order
decides between veto and completion. For a live freeze alone, use proposal zero
and `opensAt = freezeUntil()`.

During a freeze both keys can jointly authorize
`replaceFrozenGuardian(module, epoch, freezeUntil)` to end it and keep the
timing policy. Replacement, policy edits and even reinstalling the same
policy reset the one-use freeze. Ordinary edits follow current spending
rules. Rotations, proposals and recovery preserve the spent marker
(`freezeUntil() != 0`).

Recovery installs new keys at the same address and ends any freeze. Recovery,
veto, replacement and policy installation each clear the queue, advance the
epoch and invalidate earlier proposals.

Sysnode alerts are optional. They cannot detect offline signing-state reuse.
A missing journal grants no fresh compact slots. Keys under one phrase share
backup risk. Earlier immutable proxies cannot acquire this policy. Check
the bootstrap before deriving or funding addresses.

### Private setup gas measurements

In synthetic 5757 zkOS tests, deploying the first proxy and a one-guardian
module used 8,524,237 gas with a compact signature or 8,858,893 with a stateless
signature. Activation required a separate transaction using 432,640–432,652 gas.
The last deployment frame used 33,097 execution and 7,787,700 state gas. At
7,787,699 state gas deployment reverted but the owner key rotated. Pali budgets
400,000 execution and 8,000,000 state gas for this frame, with a deployment
fee cap of `11,000,000 × 2 × baseFee`. These private SYS-funded measurements
do not establish public prices.

## Guardian activity

The account proxy emits `GuardianActivity(uint8 indexed kind, bytes32 indexed request, uint256 detail)`.
Read events at the proxy address and keep their block, transaction and log indices.
A transaction can emit multiple events. For example, releasing a queued policy change
can emit both an approval and the new policy.

| Kind | Action | Request | Detail |
| --- | --- | --- | --- |
| 1 | Set or clear policy | Signing digest | Delay in seconds |
| 2 | Queue protected action | Queued digest | Earliest execution time |
| 3 | Approve with both keys | Signing digest | 0 |
| 4 | Cancel | Queued digest | 0 |
| 5 | Emergency freeze | Last stored queue digest, or zero | Freeze expiry |
| 6 | Reach recovery threshold | Proposal | Opening time |
| 7 | Approve and recover | Proposal | 0 |
| 8 | Recover | Proposal | 0 |
| 9 | Decline and remove guardian | Current proposal or zero | Retired policy epoch |

Kind 3 records approval in the rotation frame. It can survive a reverted
application with receipt status zero. Show the approval separately from the
payment result. Confirm a transfer from the application outcome and transfer logs.

Kind 5 can include an expired digest because expiry leaves it in storage
until the freeze clears it. Kind 6 announces the proposal without pausing
spending. A replacement during a freeze emits kind 3 then kind 1. Recovery
with a spending key emits kinds 7 and 8 in the same receipt. Guardian-only
completion emits kind 8. A rejection emits kind 9.

## Prepaid fees on 5757

The four V33 host dependencies use zkOS
`062f5ae9e9629b8177c3b6e0d07fef5336d92215` for 5757 development qualification.
This revision includes the SHA-aware runner and pins the priced Linux guest
at `fe795895f441db4df8fa77307a090a09e8cb2951`. The Docker image and
release binaries select the 5757 host. For a local sequencer or external node,
use `--features zk_os_api_0_5_6/zksys-5757`. Run
`python3 scripts/check-v33-frame-fee-overlay.py` to verify the locked
sources and exercise priced estimates, reservations and registration.
A build without this profile cannot select 5757 using RPC configuration.

The admission tests keep two prepaid payment pairs in
`lib/multivm/tests/fixtures`. Each file starts with the initial storage slots
and bytecode preimages for its own funded tank and account, followed by two
signed transactions. Counts and variable lengths use little-endian u32.
The v1 case uses the initial state and pair from
[zkOS `check_prepaid_pair`](https://github.com/syscoin/zksync-os/blob/ce73b7d1dc7d311b55f3e033739dd89e0f6aafb8/api/tests/canonical_frame_blocks.rs)
with `eels-pali-5757-server-v1.json` and `pali-5757-prepaid-v1.hex`.
At 1,007 units per gas the deployed v1 payment reserves 966,341,368 units
for a 30,100 proof gas budget. The earlier pair reserves 946,201,368 units
for 10,100 proof gas. The test checks the reservation separately from the
receipt charge and remaining tank credit.

The ordinary 5757 listener requires the pinned state root and batch-zero
hash, the authenticated Frame marker and a configured Bridgehub. Server
checks the NEVM 57 genesis and resolves the registered diamond, protocol
0.33.2, PoDA scheme 5 and stored batch zero at one finalized block. The
private 31337 loopback configuration cannot enable public payments.

At 100 native units per gas, the signature check including the warm call costs
10,100 gas for compact depths 1 through 8, 20,100 for depths 9 through 255,
and 80,100 for stateless signatures. These are per-check costs. Pali's
5757 Guardian client budgets 30,100 for a compact proof on a deployed
account without an approval key to cover fixed transaction costs. Its
548-byte compact proofs on deployment or under dual protection use 10,100.
Deployment, rotation and application execution have separate budgets.
The zkOS bootloader verifies the signature in native Rust. The independent
reference VM tests in `contracts/test/eels/README.md` use a separate gas
schedule.

The fee guest uses the existing ZkSysGasTank contract. A fresh chain needs
the matching deployment, token permissions and funded prepaid credits.
The approved genesis contains no example balances. Check the CREATE2
factory, salt and creation bytes including the token proxy argument.
The tank runtime at `0xb49943ea232624dd4aa63e18186076c6c99a68ef` must hash
to `0x041faf31b2f3576502f25fd5d106eaf411611e42dc996c28872abe487cb6e269`.
The initial token admin and ProxyAdmin owner is
`0x622a54Ea3a123127cA5fe8B98DE90E957471093A`. Changing that address changes
both the proxy constructor and the token initializer. The resulting token
address also changes the tank address and its immutable runtime.

Use the official Pali and Era release checkouts with Era's OpenZeppelin v4
submodules, the Server history and the matching zkOS source. With cached
solc 0.8.28 and Foundry, run

```sh
python3 scripts/check-v33-prepaid-tank.py ../zksync-os ../pali-wallet ../era-contracts
```

This rebuilds the four CREATE2 addresses offline and checks the selected
Pali commit, Server fixture and pinned guest. Check the deployed implementation,
admin and burner permission separately.

An ordinary priced application estimate uses canonical state at the selected
block or the sealed parent for pending. The estimator probes the fully
prepaid region and the native fallback separately, retaining the execution
price and the native fee cap. SYS value always requires real SYS. A parent
change invalidates the result. A policy check repeats the successful probe
against the same view. The returned gas covers the app call alone. Pali must
also budget for deployment, signature validation, key rotation and the
signed Frame's other steps at the selected native price.

For a self-paid Frame, Server runs the signed guest on the parent, matches
the observed fee to the transaction and reserves the full amount in one
asset. The pool admits only the current nonce. Replacements require the same
parent and asset and must pass the usual fee bump. Recheck after head changes.
Only a successful execution against the selected deployment, followed by
proof settlement, qualifies a public send.

The manifest is deliberately read-only. Before use in a launch procedure, verify the registered 5757 genesis and 57 settlement identities separately. Run the exact candidate through the ordinary listener, peer replay, receipt indexing and proof settlement. Confirm native signing, required commitment rotation despite a reverting app call, and guardian recovery. The public-domain reference run is not that qualification.

The template has an optional ERC-1271 validator hook. That hook is not a native custom PROOF verifier: it neither checks a pinned verifier runtime nor preserves the native rollover rule. Do not expose it as the custom verifier setting for this release. A later template revision must specify and test claim/key encoding, canonical digest binding, pinned verifier runtime, the rollover invariant and a return to the native policy through guardian recovery; it requires fresh wallet, genesis and proof qualification before addresses are generated for release.

### Fee asset observation

The VM pairs a host-only fee observation with each included Frame by its
original attempt index and canonical hash. This identifies the payer, asset,
reserve, base, tip and refund even when the application also changes the
credit balance. Server checks the hash and payer before attaching metadata.

For a no-blob Frame, the transaction's `gasPrice` and receipt's
`effectiveGasPrice` report the execution price returned by `GASPRICE`.
It is the smaller of `baseFee + tip` and `floor(maxFee / maxGas)`.
The final charge uses the gas actually consumed and can exceed
`gasUsed * effectiveGasPrice`. With a zero tip the product is exact.

RPC receipts include the exact charge `frameFeePaid` and, when the VM
observed it, `frameFeeAsset`: `{"kind":"nativeSys"}` or
`{"kind":"prepaidZkSys","tank":"0x…"}`. These are optional JSON metadata,
not new EIP-8141 receipt fields. Old RocksDB rows still decode, and rows
without an observed asset omit the asset rather than assuming SYS. The
existing trailing metadata format is extended for new records; this is
not a claim that older binaries can read the new records after downgrade.

### Otterscan fee reporting

`ots_getBlockTransactions`, `ots_searchTransactionsBefore` and
`ots_searchTransactionsAfter` preserve `payer`, `frameFeePaid` and
`frameFeeAsset` on the receipt when available. Zero is a recorded payment.
An absent amount is unknown.

Both Otterscan block detail methods retain `totalFees` for compatibility.
It sums base units across assets. Use `totalFeesByAsset` for accounting.
Each entry carries `asset`, `totalFees`, `transactionCount` and
`estimatedCount`. A null asset means the unit is unknown. Each prepaid tank
has its own entry. `estimatedFeeCount` counts historical gas-product estimates
across all entries. A missing transaction body with no recorded charge
also counts as an estimate in the unknown group.

## NEVM account selection

On NEVM, Pali selects the ordinary implementation when `accountProfile`
is absent. The `nevm-ordinary-review-v1` manifest follows this convention.
It retains the zero management tip limit. Setting `accountProfile` to
`nevm-guardian-v1` opts new accounts into the Guardian implementation.
This changes the proxy creation code and therefore the funding address
even with the same salt and initial owner. Retain the original profile
for access to prior addresses.

A protected account pays for queueing before the second signer approves the
payment. The installed single-key limit bounds the entire fee for that request
and for single-key Protected recovery consent. The account also caps the
signed tip at 10,000 wei per gas on those actions, recovery veto and frozen
Guardian replacement. This limits the portion a single signer can direct to
a producer and allows the current default Sysgeth miner to include the request.
The eventual payment requires both signatures and has its own signed fee terms.

Pali selects 10,000 wei per gas for these management calls. A higher base fee
can leave too little of the total fee available for the tip. Review a fresh
quote if the old one no longer fits and the request remains unsigned. A miner
requiring a higher tip can exclude these calls. The cap also prevents a tip
bump above it for a pending transaction. Check pending status before retrying.

The review manifest grants no deployment authority. Verify the selected
implementation, chain identity, complete wallet flows and recovery on the
intended network before allowing funding or activating either host.
