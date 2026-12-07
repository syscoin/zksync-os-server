# Ordinary private batch commitment test

Run this opt-in test with the prepared chain-31337 ordinary OS checkout and a new output directory. The pinned nightly toolchain and its locked Cargo dependencies must be available offline.

```sh
scripts/test-ordinary-production-output.sh /path/to/prepared/ordinary-os /tmp/ordinary-production-output
```

The fixture uses `syscoin/zksync-os` commit `90a9dbe4ba5800d8a930d8eee138cc9d865255cf`. The script uses the supplied checkout when it contains this commit, or fetches it from the fork. For an offline run, fetch that commit first. The feature set is `proving,production,multiblock-batch,dev-frame-block`. It checks the guest binary and text section against their SHA-256 pins, then runs the normal batch input generator and RV32 simulator. The public deterministic vectors exercise a successful contract call and a reverted successor call in consecutive one-block batches. The test checks the full state commitment across the boundary, including the prior block hash, and compares each guest result with both the host batch commitment and the recorded value.

The output directory retains the guest, build manifest, little-endian witness words (`batch-{1,2}.u32le`), and the opened commitment fields (`batch-{1,2}.txt`). `CARGO_TARGET_DIR` can point to an existing build cache. The recorded first commitment is `c922df3d80eb1518b4270160a93afe34fc763affb4b17a08ae07dd553c9a72ff`; the second is `a8380cb774634dc48b8c8eab0797e64ea96baf4797b8b0d0f775fa0811d2c1c9`. This test measures guest execution. Settlement requires a separately qualified proof and matching verifier.
