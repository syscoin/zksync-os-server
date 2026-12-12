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

V32's `ZkSysGasTank` was a separate native fee path, not the old wallet paymaster. V33 Frame fee settlement uses the approved payer's native balance; deploying the V32 tank alone would not enable token-credit fees. If token-credit fees are a launch requirement, qualify them independently across execution, forward validation, the proving guest, and settlement. For a chain with existing credits, account for liabilities and withdrawals before changing the fee path. The Frame inventory does not remove or migrate any legacy contract. Sequencer and prover settlement identities and the CTM/Bridgehub setup belong to the separate protocol deployment.

## Fee qualification for the 5757 account flow

Preserve V32's automatic source ordering: fully funded prepaid zkSYS credit
first, otherwise native SYS for the full fee. The base fee and tip never draw
from separate assets. Do not use a Pali-specific Frame flag. Test a funded
tank and zero SYS on Pali by sending the account's entire liquid zkSYS ERC-20
balance, with a nonzero tip inside the fee cap. The application must transfer
the full requested amount; only prepaid credit changes for fees. MetaMask's
native-balance confirmation may still need SYS; it is not a zkSYS consensus
requirement or a zero-SYS MetaMask launch criterion.

Changing only RPC's affordability cap is insufficient. `build_estimate_tx`
currently uses `max_gas_from_balance`, then `execute` simulates an ordinary
call; the guest performs its own priced `required_balance()` check.
A tank-aware priced estimate must not hit a native fee check in the simulated
call. Keep EVM gas-price and native-value semantics intact: no fake SYS
balance and no zero-gas-price substitution for a priced request. The ordinary
RPC still returns gas units; this app-call estimate does not prove the complete
signed Frame. Ordinary Frame admission must separately reserve the approved
payer's actual asset and the guest must settle refund and tip back to the same
ledger. Repeat both controls against matching Server, guest and wallet builds
on the registered profile before a release claim.

The manifest is deliberately read-only. Before use in a launch procedure, verify the registered 5757 genesis and 57 settlement identities separately. Run the exact candidate through the ordinary listener, peer replay, receipt indexing and proof settlement. Confirm native signing, required commitment rotation despite a reverting app call, and guardian recovery. The public-domain reference run is not that qualification.

The qualified template still has an optional ERC-1271 validator hook. That hook is not a native custom PROOF verifier: it neither checks a pinned verifier runtime nor preserves the native rollover rule. Do not expose it as the custom verifier setting for this release. A later template revision must specify and test claim/key encoding, canonical digest binding, pinned verifier runtime, the rollover invariant and a return to the native policy through guardian recovery; it requires fresh wallet, genesis and proof qualification before addresses are generated for release.

### Public Frame ingress and fee admission

At server base `706592b1027a`, ordinary type-6 send is limited to a loopback
31337 fixture. Multivm separately restricts its admission ticket to that
chain, and the mempool still compares the full fee reserve to native
balance. A canonical-5757 proving guest does not change these checks.
Enable public admission only against the verified 5757 genesis with the
approved token and tank runtimes and canonical replay profile.

Bind signed admission to its parent state, nonce, payer, funding source,
maximum fee, and any separate SYS value. Recheck when the parent changes
and charge pending holds and replacements to the correct payer and asset.
Carry the actually charged source to the RPC receipt without changing
the standard EIP-8141 receipt wire. Ordinary priced simulation must not
credit synthetic native balance: a fully funded tank with zero SYS can
pay for an ERC-20 transfer but not for transferring SYS. Verify a Pali
send that moves the entire liquid balance independently of tank fees.

### Priced application estimate migration

The current server source pins OS `2b7a82e741f8`; the 5757-specific staging
base `c940df22599a` is seven descendant commits ahead. Do not update just one
of the API, forward VM, storage helpers, guest, or proof artifact pins to
pick up estimator support. Compose and test a matched release snapshot.

For an ordinary `eth_estimateGas` application request, normalize the fees
first. Preserve the effective execution price observed in `GASPRICE` and use
that price for the tank's full upfront reserve. Preserve the ordinary
maximum-fee requirement on the native fallback interval and always subtract
the actual native call value from SYS alone. At the boundary where credit
stops covering a whole precharge, the application can observe a different
balance. Probe the tank and native intervals separately, then run the final
limit again with the same authenticated fee profile, state and policy
validator. Do not substitute the plain SYS simulator for the final policy
run. The RPC response stays a gas quantity, not a signed Frame quote.

The local OS fixture can run the normal priced wrapper without mutating an
external state, exercise both intervals, and observe its token fee debits and
refunds. It does not activate the production RPC profile. Until the registered
tank and token runtimes are pinned, do not infer their authority from state
overrides, public RPC arguments, or a private rehearsal address. Leave
production disabled rather than silently presenting a native-funded estimate
as proof that a zero-SYS Frame can be admitted.

The owned server rehearsal is a unit-test-only call through
`EthCallHandler::estimate_gas_impl` using an exact-numbered snapshot. Its
tank is not part of server configuration, and pending/overridden views
are not eligible. The policy replay uses that snapshot and the same
priced adapter. Exercise it from the committed Server checkout with
`python3 scripts/check-v33-frame-fee-overlay.py`. It creates a disposable
workspace, moves all four V8 aliases to the exact zkOS #31 candidate,
checks the resolution against the staged lock, and runs the multivm and
estimate fixture tests with nightly-2026-08-09. The rehearsal features are
generated only in that workspace, so the ordinary all-features job does not
try to build them with the stock OS. The checker leaves default dependencies,
guest/VK pins and public replay unchanged and issues no admission ticket.

### Fee asset observation and same-parent holds

The coordinated VM candidate emits a host-only fee sidecar paired by original
attempt index and canonical transaction hash with each included Frame receipt.
It carries the payer, actually debited asset, reserve, base, tip, and refund.
It is not a new receipt field, hash input, or storage write. Read the source
from this observation, never from the net credit delta after APP.

The local `v33-frame-admission-rehearsal` module checks sender-paid holds on
the exact parent hash, state root, replay/fee context, and nonce. It requires
the VM observation for the same transaction, a whole tank or native fallback
reserve, and real SYS for native value. Replacements switch holds only after
the candidate rechecks against that parent. The normal fee-bump rules and
insertion lock still belong to the caller. A changed head requires executing
and funding-checking a new candidate; the test helper does not activate a
chain or change the actual Reth transaction pool. Sponsor and future-nonce
admission are not provided by the self-paid rehearsal.

The coordinated local Server feature also pairs paid fee observations and
canonical receipts in a single ordered pass, before failed attempts are
removed. It checks canonical transaction hash and payer before sealing and
before persistence. Only accepted transaction indices enter transaction
metadata; an invalid pair does not leave a partly attached block.

RPC receipts include the exact charge `frameFeePaid` and, when the VM
observed it, `frameFeeAsset`: `{"kind":"nativeSys"}` or
`{"kind":"prepaidZkSys","tank":"0x…"}`. These are optional JSON metadata,
not new EIP-8141 receipt fields. Old RocksDB rows still decode, and rows
without an observed asset omit the asset rather than assuming SYS. The
existing trailing metadata format is extended for new records; this is
not a claim that older binaries can read the new records after downgrade.

The structural Frame reader preserves the wire chain ID for 31337 and 5757
through API and storage decoding. Network replay and private RPC still
check that a Frame's chain matches the selected execution context. The
decoder change does not select a 5757 profile or enable public admission.
