#!/usr/bin/env bash
set -euo pipefail

# All build packages come from Ubuntu. An unrelated runner feed can fail apt update.
sources=()
if [[ -s /etc/apt/sources.list.d/ubuntu.sources ]]; then
    sources=(-o Dir::Etc::sourcelist=sources.list.d/ubuntu.sources -o Dir::Etc::sourceparts=-)
elif [[ -s /etc/apt/sources.list ]]; then
    sources=(-o Dir::Etc::sourcelist=sources.list -o Dir::Etc::sourceparts=-)
fi
sudo apt-get "${sources[@]}" update -qq
sudo apt-get "${sources[@]}" install --no-install-recommends -y libclang-dev protobuf-compiler "$@"
