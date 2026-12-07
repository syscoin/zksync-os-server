#!/usr/bin/env bash
set -euo pipefail
if [[ $# != 1 ]]; then
  echo "Usage: $0 NEW_CHECKOUT" >&2
  exit 2
fi
revision=1f451b87a4ef04d80d891c4538bfbe70668e0e32
mkdir -- "$1"
git -C "$1" init --quiet
git -C "$1" fetch --quiet --no-tags --depth=1 https://github.com/syscoin/zksync-os-server.git "$revision"
git -C "$1" checkout --quiet --detach "$revision"
