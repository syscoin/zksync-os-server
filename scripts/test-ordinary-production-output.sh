#!/usr/bin/env bash
set -euo pipefail
if [[ $# != 2 ]]; then
  echo "Usage: $0 PREPARED_ORDINARY_OS NEW_OUTPUT_DIRECTORY" >&2
  exit 2
fi
os=$(cd "$1" && pwd)
scripts=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
tree=3bf63c977ebbc524b443698212b28301ccdfd07f
[[ $(git -C "$os" write-tree) == "$tree" ]] || { echo "Unexpected ordinary OS tree" >&2; exit 1; }
mkdir -- "$2"
out=$(cd "$2" && pwd)
git clone --quiet --shared --no-checkout -- "$os" "$out/os"
git -C "$out/os" read-tree --reset -u "$tree"
git -C "$out/os" apply --index "$scripts/patches/ordinary-production-fixture.patch"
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
