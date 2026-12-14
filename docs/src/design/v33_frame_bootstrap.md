# zkSYS V33 Frame bootstrap

This is the wallet-account bootstrap inventory for zkSYS **5757**, settling directly on NEVM **57**. It does not change the genesis overlay, proof parameters, settlement/deposit contracts, protocol-owned predeploys, or legacy networks. It is not a deployment receipt.

With the compiler and Foundry pinned by the Native frame account workflow, generate the offline review manifest:

```sh
python3 contracts/frame-bootstrap.py --solc /path/to/solc-0.8.28 > frame-bootstrap.json
```

| Artifact | Scope |
| --- | --- |
| CREATE2 factory at `0x4e59…956c` | Existing prerequisite. Verify its runtime hash independently against the launch chain / qualified genesis. Do not deploy another factory. |
| Native SHRINCS PROOF verifier `0x0102` | Provided by the zkOS execution profile, not a Solidity deployment. Qualify it through the ordinary public-target node path. |
| Frame account implementation | The only shared wallet contract in this manifest. It is deployed through the checked factory, using the pinned creation bytes and salt. Verify the resulting immutable runtime hash. |
| Frame account proxy | Deployed per account. The initial owner commitment completes the init code. The address is bound to the implementation and its runtime hash. |
| Guardian recovery module | Deployed per account only if recovery is configured. Its account, guardian set, threshold, delay and expiry window come from the constructor, not from global bootstrap. |

There is no ERC-4337 EntryPoint, bundler, SimpleAccount or wallet paymaster deployment in this Server profile. In particular, protocol L1 transaction fields historically named `paymaster` are not a reason to deploy a wallet paymaster or to change protocol transaction encoding. Multicall3 is not a prerequisite for Frame auth or guardian recovery; an application may define it independently if it demonstrably needs it. The private `ordinary_private_fixture --prepare-release-genesis` example does not produce the 5757 release image.

## Spending and recovery on the same account

Set protection on the deployed proxy. Its address and balance stay in place.
The wallet uses separate SHRINCS keys for the owner and approver. Both prove
the same transaction digest through `0x0102`. The account checks the proofs
and the mandatory rotation before the requested call. With zero delay it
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

A configured guardian can freeze spending and clear the pending request.
A threshold vote also freezes the account. Recovery replaces commitments at
the same address after the separate recovery delay. If spending-key consent
is enabled, one surviving key must approve the exact proposal. A single-key
account with that option cannot recover from losing its only key. A protected
account can use either spending key. Without that option the guardian threshold
can take control after the delay. A freeze persists through proposal expiry.
A fresh proposal can be made with a new salt.

With both spending keys enrolled, the first freeze sets
`guardianReplacementAt()` to the block timestamp plus the longer of the
spending delay and the module's recovery delay plus execution window.
Repeated freezes and later votes leave that time unchanged. A later proposal
can therefore still be pending when replacement becomes available.
Until a replacement succeeds, the current module can complete recovery
under its existing rules. Recovery clears the deadline.

At or after the deadline, both spending keys can sign a zero-tip
`replaceFrozenGuardian(address,uint256,uint96)` for a different deployed
module, the current policy epoch and the exact deadline. It must be the
only application call and the two keys rotate. The account requires
identical module runtime code, which binds the account, threshold, recovery
delay and window. The wallet must also verify the deployment and guardian
identity held in storage. The single-guardian module exposes
`singleGuardian()` for that check. Replacement preserves spending
protection, clears the freeze and consent, and increments the policy epoch.
An account without an approver has no dual-key replacement path.

The recovery epoch is the policy version. Installing a policy or completing
recovery invalidates votes on previous versions, even if the module address
stays the same. The owner and approver each have a separate key rotation
counter. These counters do not measure elapsed time.

Alerts give the holder time to act. They cannot guarantee delivery or detect
offline reuse of signing state. Two keys under one recovery phrase share the
same backup risk. Use a separately controlled account for independent custody.
Restore signing without assuming that a missing local journal grants access
to fresh compact slots. Existing immutable proxies created with different
implementation bytes cannot acquire this policy. Verify the new bootstrap
before deriving or funding addresses.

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
| 6 | Reach recovery threshold | Proposal | Earliest recovery time |
| 7 | Consent to recovery | Proposal | 0 |
| 8 | Recover | Proposal | 0 |

Kind 3 records approval in the rotation frame. It can survive a reverted
application with receipt status zero. Show the approval separately from the
payment result. Confirm a transfer from the application outcome and transfer logs.

Kind 5 can include an expired digest because expiry leaves it in storage
until the freeze clears it. A repeated explicit freeze emits no second
notice. Kind 6 also freezes spending. Successful guardian replacement emits
kind 3 followed by kind 1.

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

The qualified template still has an optional ERC-1271 validator hook. That hook is not a native custom PROOF verifier: it neither checks a pinned verifier runtime nor preserves the native rollover rule. Do not expose it as the custom verifier setting for this release. A later template revision must specify and test claim/key encoding, canonical digest binding, pinned verifier runtime, the rollover invariant and a return to the native policy through guardian recovery; it requires fresh wallet, genesis and proof qualification before addresses are generated for release.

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
