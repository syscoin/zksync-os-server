#!/usr/bin/env bash
set -euo pipefail
if [[ $# != 2 && $# != 3 ]]; then
  echo "Usage: EELS_PYTHON=/path/to/eels/.venv/bin/python SOLC=/path/to/solc $0 WALLET_FIXTURE_JSON SHRINCS_WASM [NODE_FIXTURE_OUTPUT]" >&2
  exit 2
fi
dir=$(cd "$(dirname "$0")" && pwd)
scratch=$(mktemp -d)
ipc="$scratch/anvil.ipc"
anvil --host 127.0.0.1 --port 0 --ipc "$ipc" --silent >"$scratch/anvil.log" 2>&1 &
pid=$!
cleanup() {
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  rm -rf -- "$scratch"
}
trap cleanup EXIT
for _ in {1..100}; do
  [[ -S "$ipc" ]] && break
  sleep 0.1
done
[[ -S "$ipc" ]] || { cat "$scratch/anvil.log" >&2; exit 1; }
args=("$1" "$2" "$ipc" "${SOLC:-solc}" --chain-id "${EELS_CHAIN_ID:-31337}")
if [[ $# == 3 ]]; then
  args+=(--export-node-fixture "$3")
fi
"${EELS_PYTHON:?Set EELS_PYTHON to the pinned Bogota virtual environment}" "$dir/run.py" "${args[@]}"
