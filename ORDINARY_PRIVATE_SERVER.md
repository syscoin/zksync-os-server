# Ordinary local payment server

This development profile executes type-6 SHA256 SHRINCS calls on a dedicated loopback chain with ID 31337. Use a new directory to prepare the private source tree.

```sh
scripts/prepare-ordinary-private-server.sh /tmp/ordinary-server
cd /tmp/ordinary-server
scripts/cargo-with-patched-zksync-os.sh ordinary-private -- build --locked -p zksync_os_server --example ordinary_private_fixture
```

Run the resulting `ordinary_private_fixture <new-datadir> 127.0.0.1:0 [funded-public-address]`. The example prints its endpoint and operator genesis state root. The optional public address receives the genesis balance. Pin this root and the ordinary RV32 program SHA256 `2888ad5ded852452e9764dc733300c97e66c6c5cd7d101c4e3fc8c225f5d945a` when pairing the wallet. The private tree, chain ID, genesis marker, bound listener and forwarder configuration are checked before admission. Use `zks_getPrivatePaymentProfile` for sealed prices and block identity, and `zks_getPrivatePaymentAccount` with an address and a block-number quantity (or null) for a sealed owner snapshot.

The example uses the server Ethereum RPC transaction handler, reth pool, ordinary native OS block executor, Ethereum receipt generation and RocksDB canonical replay journal. Its block producer feeds one pending transaction per block. It creates the genesis Merkle tree and reconstructs historical state and receipts in memory by re-executing canonical records on restart. No L1 settlement or production finality is provided. Keep this test chain on the operator's local machine.

The outer checkout retains the public V32 build and its canonical fixture guard. The private fixture uses server commit `1f451b87a4ef04d80d891c4538bfbe70668e0e32`, which pins OS commit `02496c417a239c86ccaac35d41b7290e78d29dbd` directly in Cargo. To check birth, reverted rotation, fees and historical receipts across restart, run `python3 scripts/test-ordinary-private-rpc.py /path/to/ordinary_private_fixture /path/to/prepared-os/api/tests/fixtures` from the outer checkout.

The test producer defaults to 100 milliseconds between sealing attempts. Set `ORDINARY_PRIVATE_FIXTURE_SEAL_INTERVAL_MS` from 100 to 10000 for pending-pool tests. `ORDINARY_PRIVATE_FIXTURE_MAX_BLOCKS` sets a bound of 1 to 256 sealed blocks (default 256). Pending transactions consume remaining capacity before the node acknowledges admission. At capacity, sealed history and receipts remain available.
