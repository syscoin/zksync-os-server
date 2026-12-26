# zkSYS v33 explorer

| Profile | L2 | Native gas | Direct settlement | Public host | Local proxy |
| --- | --- | --- | --- | --- | --- |
| `mainnet.env` | zkSYS 5757 | SYS | Syscoin NEVM 57 | explorer-zk.syscoin.org | 127.0.0.1:5201 |
| `testnet.env` (staged) | zkTanenbaum 57057 | TSYS | Tanenbaum NEVM 5700 | explorer-zk.tanenbaum.io | 127.0.0.1:5200 |

The 57057 profile is staged for explorer testing with a modeled RPC feed. This server accepts native Frames on 5757 and on the local 31337 fixture. Keep the 57057 explorer private until the matching testnet server and guest support Frames and pass the live checks below.

Use a fresh database per v33 genesis. Both profiles use Ethereum JSON-RPC and the generic Blockscout schema. The v33 server exposes `zks_getBatchByNumber` and `zks_getBatchByBlockNumber`. The legacy Era batch indexer expects different methods. Settlement links go directly to the parent explorers.

## Images

Build the backend and frontend locally for the target architecture. Compose uses these local tags with pulling disabled.

Run `./build-backend.sh` from this directory with Git read access to the [shared private Blockscout backend](https://github.com/syscoin/zksys-blockscout/commit/2f8544c4df61143bd12eaa49df78ef13cb161986). It fetches the pinned Frame-aware Blockscout v12.1.0 source, builds with `CHAIN_TYPE=default` and API v1 reads, and tags `local/zksys-blockscout:12.1.0-v33-2f8544c4df61` for these profiles. Keep the backend image private.

### NEVM staging

The same backend and frontend images also serve NEVM 57 and 5700. Follow the [NEVM staging guide](https://github.com/syscoin/zksys-blockscout/blob/2f8544c4df61143bd12eaa49df78ef13cb161986/syscoin/nevm/README.md) in that exact checkout. Set each network's `BACKEND_IMAGE` and `FRONTEND_IMAGE` inputs to `local/zksys-blockscout:12.1.0-v33-2f8544c4df61` and `local/zksys-frontend:2.13.1-11430fb4ed8b` with the documented network prefix.

Use the NEVM Compose files for a fresh Tanenbaum reindex first. This directory's Compose files and history checks require the rollup RPC. Keep each instance's RPC, storage, credentials and public host independent. NEVM pays native fees only. Only the two rollup profiles below enable multiple gas currencies.

### Frame fees

Run the backend migrations before starting the v33 indexer and API. Upgrades need the nullable `transactions.frame_fee` column. Reindex historical Frame receipts where the original RPC data remains available. The v2 transaction list and detail views report the receipt's exact charge, asset and payer. An unknown transaction charge stays null.

State changes count native payments from the retained system transfer logs in each canonical receipt. When upgrading a staging database, reindex the logs, fee fields and native balances for all receipt participants, including third-party payers. While a historical balance is loading, check the amount of the change and leave the absolute balances unknown. Check that a payment appears once even when a trace repeats it, and that an earlier successful payment remains visible when a later Frame fails. Reconcile native balances against the actual fee payer. Prepaid tank charges use separate units.

Read `transaction_fees_by_asset` on the block list and detail endpoints. Each entry separates native SYS, a specific prepaid tank or unknown units. Check `estimated_fee_count` before reconciling a block. The compatibility field `transaction_fees` sums base units across assets and can include a gas-price estimate for historical Frames.

For a native no-blob Frame the API subtracts base fee times gas used from the recorded charge to obtain the priority fee. A mixed or incomplete block leaves the native breakdown unavailable. Confirm the selected backend and frontend image revisions together before using the fee views.

### Frontend

Run `./build-frontend.sh` with the same private repository access. It applies the fee display changes from the pinned backend revision to [Blockscout frontend v2.13.1](https://github.com/blockscout/frontend/tree/f06ca43cbb8fd68618e19e8cde710e61ffb0efbc) and verifies the complete Git tree before building. Keep the modified frontend private for staging. Confirm rights under the [upstream license](https://github.com/blockscout/frontend/blob/f06ca43cbb8fd68618e19e8cde710e61ffb0efbc/LICENSE) before distributing it or enabling public access.

Advanced Filter shows each Frame fee in its receipt asset. A token transfer continuing the same transaction on the next page has no additional charge. The fee tooltip identifies the payer and the prepaid gas tank when available.

Both profiles set `NEXT_PUBLIC_NETWORK_MULTIPLE_GAS_CURRENCIES=true` so the table heading allows each row to show its payment asset. Verify native SYS or TSYS, prepaid zkSYS with its gas tank, a separate payer and an unknown asset on the staging instance. Confirm a missing charge displays as unavailable and a known zero remains visible. Leave wallet submissions disabled during these checks.

Keep the linked Blockscout attribution and notices visible. The branding assets load from the container filesystem before DNS or TLS cutover. The Solidity compiler list uses Linux amd64 binaries.

Compose sets the zkSYS and zkTanenbaum titles, logo, icons, Syscoin community links and direct parent explorers. When wallet interaction is enabled, Pali Wallet is the featured choice. Other wallets remain available; being listed does not establish Frame signing support.

Leave `ZKSYS_WALLET_CONNECT_PROJECT_ID` unset for read-only deployment. Enable it separately for each public explorer only after checking the origin allowlist and confirming that Pali is offered on the target chain. Qualify the normal contract-write flow with Pali extension and mobile WalletConnect: approve the same sender, target and action shown by the explorer, submit a type-6 Frame, and verify the receipt on the matched chain. Check the WalletConnect listing's chain coverage as part of that gate; the existing Pali listing does not yet advertise 5757 or 57057. No ordinary ECDSA fallback is supported.

## Solidity verification

Both profiles pin [smart-contract-verifier v1.12.0](https://github.com/blockscout/blockscout-rs/releases/tag/smart-contract-verifier/v1.12.0) and its compiler runner by digest. [Blockscout recommends v1.11.0 or later](https://www.blog.blockscout.com/its-time-to-upgrade-your-blockscout-explorer/). Keep port 8050 private. The backend calls the verifier on the Compose network.

1. Prepare a dedicated Docker host for compiler jobs using [Blockscout’s isolation instructions](https://github.com/blockscout/blockscout-rs/blob/e4e9dd330d9b5a3e5fa1c0d8bd91c140212f4f8b/smart-contract-verifier/smart-contract-verifier-server/README.md#isolated-compiler-execution). Use a separate SSH identity and preload the exact compiler runner image from `SMART_CONTRACT_VERIFIER__COMPILERS__EXECUTION__RUNNER_IMAGE` on that host for `linux/amd64`. Configure cleanup of expired jobs there.
2. Put only `id_ed25519` and `known_hosts` in a dedicated directory on the explorer host. Verify the host key independently. The verifier runs as UID 1001 and mounts this directory read-only. Restrict the key to its owner and keep it out of environment variables. Never mount the explorer host’s Docker socket.
3. Before opening verification, check `http://verifier:8050/health?service=compiler` from the Compose network and verify a known Solidity contract. A healthy `/health` only confirms that the API is up. A 503 on the compiler probe means verification is unavailable even if indexing is healthy.

When upgrading, match both image digests to the same release and run `python3 -m unittest test_frontend` here to check both profiles.

## Start one profile

Set the following variables in a private environment file outside the repository for each deployment.

| Variable | Value |
| --- | --- |
| `ZKSYS_INDEXER_RPC` | Private HTTP endpoint accessible from containers, including `zks_getGenesis`, `txpool_content` and `debug_traceTransaction` with `callTracer`. The frontend advertises only the public RPC. |
| `ZKSYS_GENESIS_HASH` | Approved L2 block zero hash. The v33 header uses a constant zero state root, so this hash alone cannot distinguish deployments. |
| `ZKSYS_GENESIS_ROOT` | Expected `genesis_root` from the approved genesis JSON. The check compares this commitment with `zks_getGenesis`. |
| `ZKSYS_CHECKPOINT_HEIGHT` | Positive decimal height of a finalized L2 block on the approved history. |
| `ZKSYS_CHECKPOINT_HASH` | Hash of the block at that height. Choose a fixed checkpoint after the most recent reset and retain it for the database lifetime. |
| `ZKSYS_COMPILER_SSH_ADDR` | Dedicated Docker endpoint in `ssh://user@host` form, without an explicit port. |
| `ZKSYS_COMPILER_SSH_DIR` | Absolute path on the explorer host to the dedicated SSH directory above. |
| `POSTGRES_PASSWORD` | A new hex password, for example from `openssl rand -hex 32`. Retain it for the database lifetime. |
| `SECRET_KEY_BASE` | A separate application secret from `openssl rand -hex 64`. |

Obtain all pins independently of the RPC being checked. Use lowercase `0x`-prefixed 32-byte hex hashes. A fresh chain whose finalized height is still zero may omit both checkpoint variables for private bootstrap. Set both before public exposure and on the first start after a nonzero block finalizes.

Run from this directory. Keep the default chain-specific project names. PostgreSQL and DETS volumes also include the genesis commitment and checkpoint hash. Switching from bootstrap to a checkpoint or changing either pin selects fresh volumes and requires reindexing. For a reset, stop the old stack with its original environment before starting the replacement. Use a new Compose project name for a second bootstrap with identical genesis.

```sh
export ZKSYS_ENV=/etc/zksys/explorer-5757.env
docker compose --env-file mainnet.env --env-file "$ZKSYS_ENV" config --quiet
docker compose --env-file mainnet.env --env-file "$ZKSYS_ENV" up -d
```

The checker verifies the private endpoint's chain ID, block zero hash, genesis commitment and finalized checkpoint before becoming ready. Keep it running. The backend asks for a fresh verification on every container start, including automatic restarts after a Docker daemon reboot. The checker only contacts its configured RPC. Its port stays on the dedicated Docker network shared with the backend. The backend image needs `sh`, `curl` and `sha256sum`.

If the checker or RPC is unavailable, the backend exits before migrations and Docker retries under `unless-stopped`. If the two containers have different pins or RPC URLs, recreate both with the same environment using the Compose command above. Check the approved history before changing any pin. After editing either startup script, run `up -d --force-recreate check backend` and then `restart proxy` with the same Compose profile. Nginx resolves the backend address at startup, and Docker may assign a new address when it recreates the backend.

For a signed Frame, `callTracer` groups the ordered EVM calls under a zero-value
self-call by the signer. The root carries the transaction gas and result. It
does not change the RPC transaction's null destination. Ignore reverted
subtrees, including earlier calls reversed by a later atomic failure. Native
proofs and skipped actions have no EVM call. Use the receipt for committed
logs and fee amounts.

Verify the public RPC against the same identifiers before exposing the proxy through TLS. Check a pending and confirmed Frame in the account API and the receipt in `/api/eth-rpc`. A Frame with multiple external targets must have no invented contract creation address. Confirm the parent links, token metadata and contract addresses against the new deployment before advertising them.

### Native Frame history

For v33 qualification, query the private backend's Etherscan API with
`module=account&action=txlist&address=<account>&frame_transfers=1&frame_candidates=1`.
Check a recipient who appears only in a successful type-6 Frame's EIP-7708 log.
The transaction must appear once with the original payer and outer value.
Compare the matching `nativeTransfers` entries with the receipt by log index,
endpoints and raw value in wei. A recipient of SYS or TSYS may also receive an
ERC-20 token in the same transaction. Check the two movements separately.

A response with no `nativeTransfers` field does not confirm support for the
filter. Test the indexed route through the intended proxy before enabling it
for users. Replace the qualification image with the matching official release
after it includes this API and passes the same checks.

After indexing, check a distinct payment amount on a fresh recipient. From
this directory, export `ZKSYS_CHAIN`, `ZKSYS_HOST` and `ZKSYS_PUBLIC_RPC` from
`mainnet.env` and the four `ZKSYS_GENESIS_*` and `ZKSYS_CHECKPOINT_*` values
above. Only public endpoints and identifiers are needed. Give it the recipient and **one exact payment amount in wei**.
It reads the first page by address before looking up the discovered transaction.

```sh
RECIPIENT="$TEST_RECIPIENT" AMOUNT_WEI="$TEST_PAYMENT_WEI" python3 -B check_activity.py
```

The default check requires a successful, finalized receipt and a zero-value
outer transaction. Use a different recipient to check a native transfer that
survived a later frame failure. The envelope must report failure, with the
transfer listed only under `nativeTransferCandidates`. The second option
applies only to 5757. An older explorer may ignore it.

```sh
ACTIVITY_CASE=retained RECIPIENT="$RETAINED_RECIPIENT" AMOUNT_WEI="$RETAINED_WEI" python3 -B check_activity.py
```

Both checks require a unique match and compare the indexed row to the
finalized transaction, the ordered logs of each successful frame and the
native transfer at its exact position. The RPC leaves the target blank.
Blockscout shows the external sender-mode target when there is exactly one.
Use a recipient that appears only in the logs. For the second check, verify
that Activity keeps the envelope failure and shows only the confirmed
movements. A candidate alone is insufficient evidence of payment.

Keep the reported hash out of Pali. Open a clean watch-only
profile on each wallet platform, verify the amount and direction in Activity,
then open the row and compare its hash with the report. Refresh to check for
duplicates. Keep live wallet rollout on hold until both paths pass.

Follow [Token metadata](TOKEN-METADATA.md) after indexing to check or import approved ERC-20 icons. No token addresses or administrator credentials are supplied by the normal stack.

Run the offline regression tests from this directory with `python3 -B -m unittest discover`. Docker Compose is required for profile checks.
