#!/usr/bin/env bash
# Qualify a pre-release v33 host change in a disposable server workspace. Never
# rewrite the checked-in dependency lock, app image, guest or verifier pins.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
os=$(cd "${ZKSYNC_OS_CHECKOUT:?set ZKSYNC_OS_CHECKOUT to the v33 OS checkout under review}" && pwd)
pin=062f5ae9e9629b8177c3b6e0d07fef5336d92215
[[ "$#" -ge 3 && "$1" =~ ^[a-zA-Z0-9_.-]+$ && "$2" == -- ]] || {
  echo "usage: $0 <workspace-name> -- <cargo arguments>" >&2
  exit 1
}
git -C "$os" merge-base --is-ancestor "$pin" HEAD || {
  echo "Expected a v33 OS checkout based on $pin" >&2
  exit 1
}
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"
work=$(mktemp -d "${TMPDIR:-/tmp}/$1.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
shift 2
rsync -a --exclude=.git --exclude=target --exclude=node_modules "$root/" "$work/"
cd "$work"
# This build script emits absolute include paths inside the disposable tree.
# Re-run it when a previous invocation has already discarded its workspace.
touch lib/multivm/build.rs
python3 - "$os" "$pin" <<'PY'
import json
import sys
from pathlib import Path

root, pin = sys.argv[1:]
manifest = Path("Cargo.toml")
contents = manifest.read_text()
for package, directory in (("zksync_os_api", "api"), ("forward_system", "forward_system"),
                           ("zk_ee", "zk_ee"), ("basic_system", "basic_system")):
    source = f'package = "{package}", git = "https://github.com/syscoin/zksync-os", rev = "{pin}"'
    if contents.count(source) != 1:
        raise SystemExit(f"expected a single v33 source for {package}")
    local = f'package = "{package}", path = {json.dumps(root + "/" + directory)}'
    contents = contents.replace(source, local)
manifest.write_text(contents)
# Path dependencies have no source ID. Remove only the reviewed v33 source
# and let Cargo reject every other change to the dependency graph.
lock = Path("Cargo.lock")
origin = f"git+https://github.com/syscoin/zksync-os?rev={pin}"
contents = lock.read_text().replace(f'source = "{origin}#{pin}"\n', '')
lock.write_text(contents.replace(f" ({origin})", ""))
PY
cargo metadata --locked --format-version 1 > /dev/null
cargo "$@"
