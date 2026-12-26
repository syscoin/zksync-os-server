#!/usr/bin/env bash
set -euo pipefail

repository=https://github.com/syscoin/zksys-blockscout.git
revision=4e19fe6d314c4f726a36f1ea03cf98024feecc3f
upstream=f06ca43cbb8fd68618e19e8cde710e61ffb0efbc
tree=11430fb4ed8b58bcd95894a499f652c4e9ccb65b
version=2.13.1
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

# Only the reviewed frontend tree belongs in the Docker context.
git init -q "$work/backend"
git -C "$work/backend" fetch --quiet --no-tags --depth 1 "$repository" "$revision"
git -C "$work/backend" show "${revision}:zksys/frontend/frame-fees.patch" > "$work/fees.patch"
git init -q "$work/frontend"
git -C "$work/frontend" fetch --quiet --no-tags --depth 1 https://github.com/blockscout/frontend.git "$upstream"
git -C "$work/frontend" checkout --quiet --detach "$upstream"
git -C "$work/frontend" apply --index --whitespace=error "$work/fees.patch"
if [[ "$(git -C "$work/frontend" write-tree)" != "$tree" ]]; then
    echo 'Frontend tree differs from the reviewed zkSYS build' >&2
    exit 1
fi
docker build --build-arg GIT_TAG="v$version" --build-arg GIT_COMMIT_SHA="$upstream" \
    --label org.opencontainers.image.revision="$tree" \
    --label org.syscoin.blockscout.revision="$revision" \
    -t "local/zksys-frontend:$version-${tree:0:12}" "$work/frontend"
