#!/usr/bin/env bash
set -euo pipefail
if [[ $# != 2 ]]; then
  echo "Usage: $0 PREPARED_ORDINARY_OS NEW_OUTPUT_DIRECTORY" >&2
  exit 2
fi
os=$(cd "$1" && pwd)
base_tree=bc32b5ec4c331e075e60a79c8f18b9c15c32837c
fixture=e43785b315c4d296396fb49df01d52f5cc43e669
fixture_tree=9e8dfa1ab730887910f79b60f6dcae1a6930363d
case "$(git -C "$os" write-tree)" in
  "$base_tree"|"$fixture_tree") ;;
  *) echo "Unexpected ordinary OS tree" >&2; exit 1 ;;
esac
mkdir -- "$2"
out=$(cd "$2" && pwd)
repository=$os
if ! git -C "$os" cat-file -e "$fixture^{commit}" 2>/dev/null; then
  repository=https://github.com/syscoin/zksync-os.git
fi
git init --quiet "$out/os"
git -C "$out/os" fetch --quiet --no-tags --depth=1 -- "$repository" "$fixture"
git -C "$out/os" checkout --quiet --detach "$fixture"
cd "$out/os"
export PYTHONDONTWRITEBYTECODE=1
python3 scripts/development/build-private-payment-guest.py --ordinary-block "$out/guest"
python3 - "$out/guest" <<'PY'
from hashlib import sha256
from pathlib import Path
import sys
expected = {"app.bin": "3d6f6e8281358e97e32fffba9df6d99a62599792a39b9ba43fbc4ed19e4b2539",
            "app.text": "9634f6b3309c87224f8018862c35fb5b8213ec1205ade209cdf9c89d707a046c"}
for name, digest in expected.items():
    if sha256((Path(sys.argv[1]) / name).read_bytes()).hexdigest() != digest:
        raise SystemExit("Unexpected production-output guest " + name)
PY
export ZKOS_PRODUCTION_FRAME_GUEST="$out/guest" ZKOS_BATCH_FIXTURE_OUTPUT="$out"
export RUST_MIN_STACK=134217728 ZKSYNC_USE_CUDA_STUBS=1
cargo +nightly-2026-02-10 test --offline --locked -p zksync_os_api \
  --features dev-frame-block,forward_system/production --test dev_frame_block -- --nocapture
