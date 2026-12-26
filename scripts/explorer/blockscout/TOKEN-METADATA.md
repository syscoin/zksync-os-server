# Reviewed v33 token icons

The explorer serves native branding at startup. ERC-20 icons live in Blockscout's index. Check them after indexing or rebuilding a database. The helper never submits a chain transaction. Importing an icon marks the token as administratively verified in Blockscout, which can prevent automatic updates. Source verification remains separate.

## Review the deployment

Verify the deployed contracts, decimals and icon URLs independently. Do not copy the v32 token list to a new deployment. On 5757 the [prepaid tank](../../check-v33-prepaid-tank.py) binds its ZKSYS proxy to `0x6EBb170f69D886916D9ee9E585CE39E626CbC35d`. The derivation alone does not demonstrate deployment. There is no approved USDC address in these profiles. Keep 57057 staged until its release is qualified.

Prepare a reviewed JSON file outside the checkout for the selected history. The example deliberately fails until its placeholders are replaced. Include only tokens whose deployments have been verified.

```json
{
  "chain_id": 5757,
  "blockscout_revision": "b87d9f52ad0f07ccdf0fd59582d7a0ebf9bf6731",
  "genesis_root": "<approved genesis commitment>",
  "checkpoint_height": 0,
  "checkpoint_hash": "<approved nonzero finalized checkpoint hash>",
  "tokens": [
    {
      "symbol": "ZKSYS",
      "decimals": 18,
      "address": "<verified proxy>",
      "icon_url": "https://explorer-zk.syscoin.org/branding-assets/zksys-token-icon.svg"
    }
  ]
}
```

The only other supported icon is USDC with six decimals at `https://bridge-zk.syscoin.org/usdc-logo.png`. For 57057 use the corresponding `tanenbaum.io` hosts and its own approved contracts and history. Verify that each URL actually serves the expected artwork.

## Read-only check

Run from this directory against the existing stack. Set `ZKSYS_ENV` as in the [startup instructions](README.md). Match the filename and profile to the chosen chain. Check the running container's image label against the reviewed revision before continuing. The API version alone cannot identify a fork.

```sh
export ZKSYS_TOKENS=/etc/zksys/explorer-5757-tokens.json
explorer() { docker compose --env-file mainnet.env --env-file "$ZKSYS_ENV" -f compose.yaml "$@"; }
token_icons() {
  explorer run --rm --no-deps -T -v "$ZKSYS_TOKENS:/tokens.json:ro" check \
    python -B /publish-token-metadata.py "$@"
}
docker image inspect "$(docker inspect -f '{{.Image}}' "$(explorer ps -q backend)")" \
  --format '{{index .Config.Labels "org.opencontainers.image.revision"}}'
token_icons
```

This one-shot check verifies the private RPC history, Blockscout 12.1.0, chain ID, indexed checkpoint and every token identity before reporting `already-current` or `needs-import`. It refuses checkpoint-free bootstrap. Never send a credential to a public explorer URL.

## Optional import during maintenance

The normal backend has no import key. Use a dedicated private file containing exactly 64 random hex characters with an optional newline. Keep it outside the repository and readable by the operator and the backend container's UID or GID 10001 only. Local Compose file secrets use host file permissions. Never enable shell tracing or put the key in command arguments or environment files.

The optional override recreates the backend, triggering the same history guard as any restart. Use a maintenance window. Restrict access to the stack. The proxy blocks the import route. Wait for the API to recover and recheck the image label and read-only results before applying.

```sh
export ZKSYS_IMPORT_KEY_FILE=/etc/zksys/private/explorer-5757-import
explorer -f compose.metadata.yaml up -d --no-deps --force-recreate backend
token_icons
```

Only after reviewing the output, run the import once.

```sh
token_icons --apply < "$ZKSYS_IMPORT_KEY_FILE"
```

Always restore the normal configuration, including after a timeout or error. Restart the proxy so it resolves the recreated backend. Wait for the backend to start before checking the result.

```sh
explorer up -d --no-deps --force-recreate backend
explorer restart proxy
unset ZKSYS_IMPORT_KEY_FILE
token_icons
```

The helper sends the key only in the JSON body to the private backend's `/api/v2/import/token-info`. Null name and symbol fields preserve indexed values. It skips current icons, reads back every update and never retries a write. A failed or interrupted run may have applied a subset. Inspect the read-only result before considering another import. Verify the icons in the browser.
