#!/usr/bin/env bash
set -euo pipefail

repository=https://github.com/syscoin/zksys-blockscout.git
revision=b44d39d51fa316c1c0586d837db0c95aca3c062b
version=12.1.0
source_dir=$(mktemp -d)
trap 'rm -rf -- "$source_dir"' EXIT

# Keep Git authentication on the host. Only the pinned source enters the build.
git init -q "$source_dir"
git -C "$source_dir" fetch --quiet --no-tags --depth 1 "$repository" "$revision"
git -C "$source_dir" checkout --quiet --detach "$revision"
test "$(git -C "$source_dir" rev-parse HEAD)" = "$revision"
docker build -f "$source_dir/docker/Dockerfile" \
    --build-arg RELEASE_VERSION="$version" \
    --build-arg BLOCKSCOUT_VERSION="v$version" \
    --build-arg CHAIN_TYPE=default \
    --build-arg API_V1_READ_METHODS_DISABLED=false \
    --label org.opencontainers.image.revision="$revision" \
    -t "local/zksys-blockscout:$version-v33-${revision:0:12}" "$source_dir"
