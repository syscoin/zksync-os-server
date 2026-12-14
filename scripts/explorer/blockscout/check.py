"""Verify the approved zkSYS history before indexing."""
import json
import os
import re
from urllib.request import Request, urlopen


def rpc(method, *params):
    body = json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)).encode()
    request = Request(os.environ["RPC"], body, {"Content-Type": "application/json"})
    with urlopen(request, timeout=15) as response:
        return json.load(response)["result"]


def verify_hash(name, observed):
    expected = os.environ.get(name, "")
    if not re.fullmatch("0x[0-9a-fA-F]{64}", expected) or not int(expected, 16):
        raise SystemExit(f"Expected a nonzero 32-byte {name}")
    if not isinstance(observed, str) or observed.lower() != expected.lower():
        raise SystemExit(f"Wrong zkSYS {name}")


def block(tag):
    result = rpc("eth_getBlockByNumber", tag, False)
    if not isinstance(result, dict):
        raise SystemExit(f"Missing zkSYS block {tag}")
    return result


def main():
    if int(rpc("eth_chainId"), 16) != int(os.environ["CHAIN_ID"]):
        raise SystemExit("Wrong zkSYS chain ID")
    verify_hash("GENESIS_HASH", block("0x0").get("hash"))
    # The v33 block-zero header has a constant zero state root across allocations.
    verify_hash("GENESIS_ROOT", rpc("zks_getGenesis").get("genesis_root"))

    height = os.environ.get("CHECKPOINT_HEIGHT", "")
    finalized = int(block("finalized")["number"], 16)
    if not height and not os.environ.get("CHECKPOINT_HASH") and finalized == 0:
        return
    if not re.fullmatch("[1-9][0-9]*", height) or int(height) > finalized:
        raise SystemExit("Expected a positive, finalized CHECKPOINT_HEIGHT")
    checkpoint = block(hex(int(height)))
    if int(checkpoint["number"], 16) != int(height):
        raise SystemExit("Wrong zkSYS checkpoint height")
    verify_hash("CHECKPOINT_HASH", checkpoint.get("hash"))


if __name__ == "__main__":
    main()
