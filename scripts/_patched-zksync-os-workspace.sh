# This pin is also consumed by the batch witness exporter.
SYSCOIN_EXPECTED_ZKSYNC_OS_PATCHED_TREE="bc32b5ec4c331e075e60a79c8f18b9c15c32837c"

workspace_cargo_graph_digest() {
  python3 - "${RUN_PATH}" <<'PY'
import hashlib
from pathlib import Path
import sys

root = Path(sys.argv[1])
digest = hashlib.sha256()
for name in ("Cargo.toml", "Cargo.lock"):
    path = root / name
    if not path.is_file() or path.is_symlink():
        raise SystemExit(f"missing or symlinked workspace input: {path}")
    digest.update(name.encode() + b"\0" + path.read_bytes())
print(digest.hexdigest())
PY
}

run_cargo_with_stable_workspace_graph() {
  local cargo_status=0
  local graph_before graph_after
  graph_before="$(workspace_cargo_graph_digest)" || return $?
  cargo "$@" || cargo_status=$?
  graph_after="$(workspace_cargo_graph_digest)" || return $?
  # A changed graph must not
  # produce an accepted binary, even when the checked-in server tree is stable.
  [ "${graph_before}" = "${graph_after}" ] || {
    echo "error: workspace Cargo graph changed during Cargo execution" >&2
    return 1
  }
  return "${cargo_status}"
}
