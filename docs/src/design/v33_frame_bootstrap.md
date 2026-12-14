# zkSYS V33 Frame bootstrap

This is the wallet-account bootstrap inventory for zkSYS **5757**, settling directly on NEVM **57**. It does not change the genesis overlay, proof parameters, settlement/deposit contracts, protocol-owned predeploys, or legacy networks. It is not a deployment receipt.

With the compiler and Foundry pinned by the Native frame account workflow, generate the offline review manifest:

```sh
python3 contracts/frame-bootstrap.py --solc /path/to/solc-0.8.28 > frame-bootstrap.json
```

Check the manifest SHA-256 against `.github/workflows/native-frame-account.yml`.
The compact candidate derives implementation `0x4ef5f15fe8625cc3f852896ad4ab530aad491cb7`.
The recovery creation prefix before constructor arguments has Keccak-256
`0xdf669f8f94689ca76e589523573b6741cf5b6a1751c30af0c1ab1fcbc0682795`.

| Artifact | Scope |
| --- | --- |
| CREATE2 factory at `0x4e59…956c` | Existing prerequisite. Verify its runtime hash independently against the launch chain / qualified genesis. Do not deploy another factory. |
| Native SHRINCS PROOF verifier `0x0102` | Provided by the zkOS execution profile, not a Solidity deployment. Qualify it through the ordinary public-target node path. |
| Frame account implementation | The only shared wallet contract in this manifest. It is deployed through the checked factory, using the pinned creation bytes and salt. Verify the resulting immutable runtime hash. |
| Frame account proxy | Deployed per account. The initial owner commitment completes the init code. The address is bound to the implementation and its runtime hash. |
| Guardian recovery module | Deployed per account only if recovery is configured. Its account, guardian set, threshold, delay and expiry window come from the constructor, not from global bootstrap. |

There is no ERC-4337 EntryPoint, bundler, SimpleAccount or wallet paymaster deployment in this Server profile. In particular, protocol L1 transaction fields historically named `paymaster` are not a reason to deploy a wallet paymaster or to change protocol transaction encoding. Multicall3 is not a prerequisite for Frame auth or guardian recovery; an application may define it independently if it demonstrably needs it. The private `ordinary_private_fixture --prepare-release-genesis` example does not produce the 5757 release image.

## Compatibility with Ethereum Frames

The wallet can share the Frame encoder and Guardian policy with a future
Ethereum account. This implementation requires zkSYS SHRINCS for both the
PROOF target and the claim. The [EIP-8141 draft](https://eips.ethereum.org/EIPS/eip-8141#protocol-verifiers)
uses a different key, witness and claim for leanSPHINCS at `0x81a3`.
An Ethereum deployment needs its own authentication checks, gas calculations
and verified deployment manifest. A verifier address supplied at registration
would leave the other checks unchanged.

## Spending and recovery on the same account

Set protection on the deployed proxy. Its address and balance stay in place.
The wallet uses separate SHRINCS keys for the owner and approver. During setup
Pali checks the approval key with a separate stateless challenge over
the account and proposed policy. This wallet check cannot authorize a
transaction. To spend, both keys prove the same digest through `0x0102`.
The account checks both proofs and key rotations before executing the call.
With zero delay it
requires both signatures immediately. With a positive delay the owner can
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

One `PaliFrameRecovery` module supports both policies. Any guardian can
freeze spending and clear the payment queue immediately. Reaching the vote
threshold also freezes the account. Let `F` be the first freeze time, `T`
the threshold time for the exact proposal, `S` the spending delay (zero
without an approver), `R` the recovery delay and `W` the execution window.
Expiry leaves spending frozen. Retry identical terms with a fresh salt.

**Consent required** (`requiresSpendingKey() == true`). From threshold until
expiry, the owner or approver can sign `approveRecovery(bytes32)`. Execution
requires that consent and `T + R <= now < T + R + W`. Losing the sole
spending key prevents recovery. With both keys, the holder can instead
sign a single zero-tip `replaceFrozenGuardian(address,uint256,uint96)`
at or after `guardianReplacementAt() = F + max(S, R + W)`. Bind a different
module, current epoch and exact deadline. The account checks identical
runtime code and rotates both keys. Verify the new CREATE2 deployment and
stored guardian identity, including `singleGuardian()` for a one-member module.
Replacement unfreezes the account and preserves spending protection.

**Timeout** (`requiresSpendingKey() == false`). Only one threshold proposal
can be live. The guardian threshold can take control without a spending key
from `fallbackAt = T + S + R` until `expiresAt = fallbackAt + W` (exclusive).
While frozen, sign one zero-tip `decideRecovery(module, epoch, proposal, opensAt, approve)`
call. Recheck `decisionAllowed` before signing.

- Approve with one spending key from `approveAt = T + S` until fallback
  (exclusive). Bind `opensAt` to `approveAt`. The protected single-key fee
  cap applies. This permits early execution of the exact proposal.
- Decline from `retireAt = F + S` with **all** spending keys. Bind `opensAt`
  to `retireAt` and name the current proposal even after expiry, or zero
  for a freeze without a proposal. This removes the guardian and unfreezes
  the account without a payment, preserving spending protection.

Repeated freezes and new votes never reset the exit deadline. An earlier
freeze never shortens proposal notice. Anyone can submit the separate
`execute` call with the approved or eligible terms. Once execution is possible,
ordering determines whether recovery or a competing exit succeeds. Recovery
replaces the spending keys, keeping the module and policy on dual-key accounts
and clearing the module on single-key accounts. Recovery, replacement and
removal clear consent and advance the policy epoch independently of key rotations.

Pali can restore the latest request directly from the chain. Read the account
and installed module at one canonical block. Match the epoch and recompute
`proposalId` from `currentRequest()` and `recoveryState()`. Check
`recoveryConsent()` separately. In required mode an earlier consent may
remain valid after another proposal reaches threshold. Keep the earlier
review to reconstruct its terms and check `status(id)` before execution.
Sysnode alerts are optional. They cannot detect offline signing-state reuse.
A missing journal grants no fresh compact slots. Keys under one phrase share
backup risk. Earlier immutable proxies cannot acquire this policy. Check
the bootstrap before deriving or funding addresses.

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
| 5 | First explicit freeze | Last stored queue digest, or zero | 0 |
| 6 | Reach recovery threshold | Proposal | Required-mode ready time or timeout fallback time |
| 7 | Consent to recovery | Proposal | 0 |
| 8 | Recover | Proposal | 0 |
| 9 | Decline and remove guardian | Current proposal or zero | Retired policy epoch |

Kind 3 records approval in the rotation frame. It can survive a reverted
application with receipt status zero. Show the approval separately from the
payment result. Confirm a transfer from the application outcome and transfer logs.

Kind 5 can include an expired digest because expiry leaves it in storage
until the freeze clears it. A repeated explicit freeze emits no second
notice. Kind 6 also freezes spending. Successful guardian replacement emits
kind 3 followed by kind 1. A timeout decision emits only kind 7 or 9.
Kind 7 records consent. Check kind 8 for completed recovery.

## Prepaid fees on 5757

The four V33 host dependencies use zkOS
`1f44f31477d409b53adc017ac59673550b6f7eb6` for 5757 development qualification.
This revision includes the SHA-aware runner and pins the priced Linux guest
at `34194ed65f27c15beb460c536b4ee3474fdb641d`. The Docker image and
release binaries select the 5757 host. For a local sequencer or external node,
use `--features zk_os_api_0_5_6/zksys-5757`. Run
`python3 scripts/check-v33-frame-fee-overlay.py` to verify the locked
sources and exercise priced estimates, reservations and registration.
A build without this profile cannot select 5757 using RPC configuration.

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

RPC receipts include the exact charge `frameFeePaid` and, when the VM
observed it, `frameFeeAsset`: `{"kind":"nativeSys"}` or
`{"kind":"prepaidZkSys","tank":"0x…"}`. These are optional JSON metadata,
not new EIP-8141 receipt fields. Old RocksDB rows still decode, and rows
without an observed asset omit the asset rather than assuming SYS. The
existing trailing metadata format is extended for new records; this is
not a claim that older binaries can read the new records after downgrade.
