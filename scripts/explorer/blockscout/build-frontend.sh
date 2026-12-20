#!/usr/bin/env bash
set -euo pipefail

repository=https://github.com/syscoin/zksys-blockscout.git
revision=7bd4385d0d3a322f5fdaf6ed411325b358193ac5
upstream=f06ca43cbb8fd68618e19e8cde710e61ffb0efbc
tree=0ec6e10fcb6d4f76359f007fcf7d64b4b3d8db45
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
