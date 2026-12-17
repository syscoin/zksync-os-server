# RPC

* All standard `eth_` methods are supported (except those specific to EIP-2930, EIP-4844 and EIP-7702). Block tags have
  a special meaning:
    * `earliest` - the earliest block available in the local repository
    * `pending` - the latest produced block
    * `latest` - same as `pending` (consider taking consensus into account here)
    * `safe` - the latest block that has been committed to L1
    * `finalized` - the last L2 block in the most recent batch whose execution the node has observed as finalized on L1
* `zks_` namespace is kept to the minimum right now to avoid legacy from Era. Only following methods are supported:
    * `zks_getBridgehubContract`
* `ots_` namespace is used for Otterscan integration (meant for local development only)

## Settlement RPC for zkSYS 5757

Set `l1_provider.rpc_url` to a trusted Sysgeth endpoint on NEVM 57. Verify the
running service and its connection to Syscoin Core, including any proxy or
container routing. The default URL is `http://localhost:8545`. The node checks
the chain ID and genesis hash and requires the parent's `finalized` tag.
Headers, logs and contract reads come from that provider. These checks cannot
independently authenticate receipt inclusion if the provider gives a consistent
but incorrect view of the chain.

An external node can receive replay data before its own settlement node has
finalized the corresponding priority operations. At startup the priority watcher
waits for the finalized count to reach its replay cursor. If the wait persists,
check local Sysgeth sync and Core finality, then compare the replay cursor with
the canonical priority history before restarting with a different data source.

## Storage overrides in simulations

`eth_call`, `eth_estimateGas`, `debug_traceCall`, and `eth_simulateV1` accept
`stateDiff` for sparse storage overrides. The listed slots use the supplied
values, and omitted slots retain their values in the current simulation state.

Full storage replacement via `state` is unsupported. An empty `state: {}` and
a populated `state` both return JSON-RPC error `-32602` (`Invalid params`).
Storage overrides apply only to the request's temporary simulation state.
