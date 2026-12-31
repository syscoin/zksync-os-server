#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
solc=${SOLC:-solc}
# Compile the same creation code consumed by the wallet and pass it directly to Foundry.
initcode() {
    local code
    code=$("$solc" --strict-assembly --optimize --evm-version cancun --bin - < "$1" | tail -n 1)
    [[ $code =~ ^([[:xdigit:]]{2})+$ ]] || return 1
    printf '0x%s' "$code"
}
FRAME_IMPLEMENTATION_INIT=$(initcode yul/pali/PaliFrameAccount.yul)
FRAME_PROXY_INIT=$(initcode yul/pali/PaliFrameAccountProxy.yul)
export FRAME_IMPLEMENTATION_INIT FRAME_PROXY_INIT
suite='^PaliFrame(Recovery|Receiver)Test'
if [[ -n "${FRAME_MESSAGE_VECTOR:-}" ]]; then
    suite='^PaliFrame(Recovery|Message|Receiver)Test'
fi
# The passive receiver regression inspects the executed opcodes through the proxy.
exec forge test -vvv --root . --contracts src --use "$solc" --evm-version cancun --match-contract "$suite" "$@"
