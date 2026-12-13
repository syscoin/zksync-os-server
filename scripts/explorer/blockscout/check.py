"""A reset can reuse the same chain ID. Match both identifiers before indexing."""
import json
import os
import re
from urllib.request import Request, urlopen


def rpc(method, *params):
    body = json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)).encode()
    request = Request(os.environ["RPC"], body, {"Content-Type": "application/json"})
    with urlopen(request, timeout=15) as response:
        return json.load(response)["result"]


expected = os.environ["GENESIS_HASH"].lower()
if not re.fullmatch("0x[0-9a-f]{64}", expected) or not int(expected, 16):
    raise SystemExit("Expected a nonzero v33 genesis block hash")
if int(rpc("eth_chainId"), 16) != int(os.environ["CHAIN_ID"]):
    raise SystemExit("Wrong zkSYS chain ID")
if rpc("eth_getBlockByNumber", "0x0", False)["hash"].lower() != expected:
    raise SystemExit("Wrong zkSYS genesis block")
