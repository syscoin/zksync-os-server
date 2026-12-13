# zkSYS v33 explorer

| Profile | L2 | Native gas | Direct settlement | Public host | Local proxy |
| --- | --- | --- | --- | --- | --- |
| `mainnet.env` | zkSYS 5757 | SYS | Syscoin NEVM 57 | explorer-zk.syscoin.org | 127.0.0.1:5201 |
| `testnet.env` | zkTanenbaum 57057 | TSYS | Tanenbaum NEVM 5700 | explorer-zk.tanenbaum.io | 127.0.0.1:5200 |

Use a fresh database per v33 genesis. Both profiles use Ethereum JSON-RPC and the generic Blockscout schema. The v33 server exposes `zks_getBatchByNumber` and `zks_getBatchByBlockNumber`. The legacy Era batch indexer expects different methods. Settlement links go directly to the parent explorers.

## Images

Build locally for the target architecture. Compose uses these local tags with pulling disabled.

- `local/zksys-blockscout:12.1.0-v33-default` requires the internal Frame-aware backend based on [Blockscout v12.1.0](https://github.com/blockscout/blockscout/tree/066e39b5a3ddeb33a7db102c40e329c0a2990c8e), built with `CHAIN_TYPE=default` and API v1 reads enabled. An unmodified image does not implement the type 6 history projection.
- Build [the unmodified frontend](https://github.com/blockscout/frontend/tree/f06ca43cbb8fd68618e19e8cde710e61ffb0efbc) from its checkout.

```sh
git clone --branch v2.13.1 --depth 1 https://github.com/blockscout/frontend.git
test "$(git -C frontend rev-parse HEAD)" = f06ca43cbb8fd68618e19e8cde710e61ffb0efbc &&
docker build --build-arg GIT_TAG=v2.13.1 --build-arg GIT_COMMIT_SHA="$(git -C frontend rev-parse HEAD)" \
  -t local/blockscout-frontend:2.13.1-f06ca43 frontend
```

Keep the linked Blockscout attribution and notices visible. The branding assets load from the container filesystem before DNS or TLS cutover. The Solidity compiler list uses Linux amd64 binaries.

## Start one profile

Set the following variables in a private environment file outside the repository for each deployment.

| Variable | Value |
| --- | --- |
| `ZKSYS_INDEXER_RPC` | Private HTTP endpoint accessible from containers, including `txpool_content` and `debug_traceTransaction` with `callTracer`. The frontend advertises only the public RPC. |
| `ZKSYS_GENESIS_HASH` | Expected L2 block zero hash from the approved v33 deployment. A chain ID can survive a reset. |
| `POSTGRES_PASSWORD` | A new hex password, for example from `openssl rand -hex 32`. Retain it for the database lifetime. |
| `SECRET_KEY_BASE` | A separate application secret from `openssl rand -hex 64`. |

Run from this directory. Use `testnet.env` and its own private file for 57057. Keep the default project names so volumes stay separate.

```sh
export ZKSYS_ENV=/etc/zksys/explorer-5757.env
docker compose --env-file mainnet.env --env-file "$ZKSYS_ENV" config --quiet
docker compose --env-file mainnet.env --env-file "$ZKSYS_ENV" up -d
```

The initial check compares the private endpoint's chain ID and genesis hash before the indexer starts. Verify the public RPC against the same identifiers before exposing the proxy through TLS. Check a pending and confirmed Frame in the account API and the receipt in `/api/eth-rpc`. A Frame with multiple external targets must have no invented contract creation address. Confirm the parent links, token metadata and contract addresses against the new deployment before advertising them.
