## Production Solidity Contracts

This Foundry project contains deployable contracts for the zkSYS launch surface.
Security review should treat these contracts as production code, not integration
test fixtures.

The `*V1` prover service contracts are opt-in release work. The separate
post-deployment child setup can deploy the service registry and receiver and
configure period-zero accounting. It does not provision the proof lanes,
route node proving, enroll operators, or activate the roster and relays. See
[the service design and outstanding release gates](../docs/src/design/prover_service_v1.md)
before deployment; mocked contract tests do not establish production proving or
Gateway readiness.

### Layout

- `src/zksys/`: canonical L2 zkSYS token, issuer, NEVM membership fact
  registry, reward weight registry, L1 registry bridge adapter, and proxy
  deployment helpers.
- `src/pali/`: Pali ERC-4337 smart account, validators, factory, and verifier.
  Pali does not use an ERC-4337 paymaster; zkSYS fee payment is implemented by
  the patched ZKsync OS bootloader and `src/zksys/ZkSysGasTank.sol`.

### Build

```shell
forge build
```

Pali's deterministic deployment artifacts use Solc 0.8.28, optimizer 200,
viaIR, Cancun and no bytecode/CBOR metadata. From this directory, build that
profile with `forge build --use 0.8.28 --evm-version cancun --no-metadata`.
Regenerate the companion wallet artifacts with its
`scripts/generate-pali-deployment.cjs --contracts-root <this-directory> --write`,
then rerun without `--write` to verify parity. Metadata or EVM-profile changes
can change CREATE2 addresses even when the Solidity source is unchanged.

### Guardian recovery policy generations

`PaliGuardianRecoveryModule.policyEpoch(account)` persists across uninstall.
Each installation, replacement or uninstall advances it. Guardian approvals
and recovery operation IDs bind that epoch, so changing a policy invalidates
both unscheduled approvals and pending operations from its previous generation.
Wallets must read the current epoch when preparing/signing recovery and retain
it with pending recovery state. The fixed module does not accept the previous
approval format; deploy it together with the matching wallet for the v32 reset.

The new canonical guardian address is
`0x8f919fc9a92da490d305054bfd862379d2760f84`; account, factory, other modules,
global infrastructure version and CREATE2 salt labels remain unchanged.
Approvals have no separate signed deadline within an unchanged policy epoch.
The delay and expiration window still begin when recovery is scheduled.

### SLH-DSA-SHA2-128-24 Verifier Status

<!-- SYSCOIN: Consensus/release qualification for the limited-signature verifier. -->

`src/pali/SLHDSASHA212824Verifier.sol` is a copied Solidity/Yul verifier for the
`SLH-DSA-SHA2-128-24` limited-signature parameter set proposed by the NIST
SP 800-230 Initial Public Draft. It uses the tuple `n=16, h=22, d=1, h'=22,
a=24, k=6, lg_w=2, m=21`, the FIPS 205 external interface with empty context,
and a strict `2^24` signature limit per key. This draft parameter set is not a
FIPS-approved parameter set and its fixtures are not NIST ACVP vectors.

The upstream SPHINCS- repository models this verifier in Verity / Lean 4. Its
theorem proves that hand-transcribed model refines its byte-level verifier spec
under the stated trust surface; it is not a proof of the deployed Solidity/Yul,
Rust or GPU implementations, and it is not a
machine-checked cryptographic EUF-CMA proof. Remaining assumptions include the
SHA-256 precompile/model bridge, an opaque SHA-256 primitive package, and
source-to-model transcription fidelity.

The shared conformance corpus contains two valid fixtures:

- `test/vectors/slh_dsa_sha2_128_24_sp800_230_ipd_counter0.json` is the canonical
  reproducible counter-0 fixture. It records the complete deterministic signing
  inputs, command, generator commits, and source/signature hashes.
- `test/vectors/slh_dsa_sha2_128_24_kat.json` is retained only as an
  unreproducible historical regression fixture. Its original generator, secret
  seeds, and `opt_rand` were not recorded, so release conformance must not rely
  on it alone.

Both fixtures run through the Solidity verifier and the portable Rust OS
system-function implementation. The latter consumes the exact precompile layout
`pkSeed[32] || pkRoot[32] || message[32] || signature[3856]`.
The deterministic mutation sweep is finite regression coverage, not a general
equivalence proof. Keep the per-key signature-count policy outside this
stateless verifier.

An explicit, network-free external conformance gate is documented in
`../tools/slh-dsa-conformance/README.md`. It compiles a hash-pinned
`pq-code-package/slhdsa-c` checkout with the two-line experimental-parameter
adaptation, accepts both fixtures, and rejects modified message, `R`, FORS,
hypertree WOTS/authentication, short, and long cases. It is intentionally not a
mandatory default workspace test because the independent source checkout must
be supplied by the operator.

### SLH-DSA-SHAKE-128-24 verifier

`src/pali/SLHDSASHAKE12824Verifier.sol` calls the zkSYS SHAKE hook at
`0x102`. The adapter uses the same public key, message and signature layout
as the SHA2 adapter. It accepts only a successful 32-byte response equal to
one. A network without the SHAKE hook therefore rejects signatures.

Deploy a separate `PaliSLHDSAValidatorModule` with the SHAKE adapter address
and its expected runtime code hash. Its constructor binds both immutably.
Existing SHA2 installations retain their own adapter and native hook at
`0x101`.

To reproduce the candidate OS tree, run
`scripts/prepare-slh-shake-os.sh /path/to/new/checkout` from the server
repository root. The script checks the canonical V32 tree before applying the
SHAKE patch and verifies the resulting Git tree. Activating this hook requires a
guest built from the candidate, its matching verification key, and settlement
qualification before Pali selects the SHAKE validator for that chain.
