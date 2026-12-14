#!/bin/sh
set -eu

# Docker may restart this container independently of Compose and its dependencies.
test "$ETHEREUM_JSONRPC_HTTP_URL" = "$ETHEREUM_JSONRPC_TRACE_URL"
digest=$(printf '%s\0' "$CHAIN_ID" "$GENESIS_HASH" "$GENESIS_ROOT" "${CHECKPOINT_HEIGHT:-}" \
    "${CHECKPOINT_HASH:-}" "$ETHEREUM_JSONRPC_HTTP_URL" | sha256sum)
attempt=0
while :; do
    if status=$(curl --disable --noproxy '*' --silent --show-error --connect-timeout 3 --max-time 90 \
        --request POST --header "X-History-SHA256: ${digest%% *}" \
        --output /dev/null --write-out '%{http_code}' http://check:8080/verify); then
        break
    else
        # Service DNS and the listener may come up later during a daemon reboot.
        case $? in
            6|7) attempt=$((attempt + 1)) ;;
            *) exit 1 ;;
        esac
        [ "$attempt" -lt 6 ] || exit 1
        sleep 2
    fi
done
if [ "$status" != 204 ]; then
    echo "zkSYS history verification failed (HTTP $status)" >&2
    exit 1
fi

bin/blockscout eval 'Elixir.Explorer.ReleaseTasks.create_and_migrate()'
# The importer compares the supplied key to the environment verbatim, even if empty.
unset API_SENSITIVE_ENDPOINTS_KEY
if [ -f /run/secrets/token_import ]; then
    API_SENSITIVE_ENDPOINTS_KEY=$(cat /run/secrets/token_import)
    case $API_SENSITIVE_ENDPOINTS_KEY in *[!0-9a-fA-F]*) exit 1 ;; esac
    [ "${#API_SENSITIVE_ENDPOINTS_KEY}" -eq 64 ] || exit 1
    export API_SENSITIVE_ENDPOINTS_KEY
fi
exec bin/blockscout start
