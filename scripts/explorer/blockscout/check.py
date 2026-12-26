"""Verify the approved zkSYS history before indexing."""
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
import re
import sys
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


def history_digest():
    # A surviving checker may belong to a different Compose configuration.
    names = ("CHAIN_ID", "GENESIS_HASH", "GENESIS_ROOT", "CHECKPOINT_HEIGHT", "CHECKPOINT_HASH", "RPC")
    return hashlib.sha256(b"".join(os.environ.get(name, "").encode() + b"\0" for name in names)).hexdigest()


def verify_history():
    try:
        main()
    except SystemExit as error:
        print(error, file=sys.stderr)
        return 409
    except Exception as error:
        # RPC exception text can contain credentials from the URL.
        print(f"History check failed: {type(error).__name__}", file=sys.stderr)
        return 503
    return 204


class HistoryCheck(BaseHTTPRequestHandler):
    timeout = 5

    def do_POST(self):
        # Never accept an RPC URL or pins from the caller. Every start needs a fresh read.
        if self.path != "/verify" or self.headers.get("X-History-SHA256") != history_digest():
            status = 409
        else:
            status = verify_history()
        self.send_response(status)
        self.send_header("Cache-Control", "no-store")
        self.end_headers()


if __name__ == "__main__":
    if sys.argv[1:] == ["--serve"]:
        if verify_history() != 204:
            raise SystemExit(1)
        with HTTPServer(("0.0.0.0", 8080), HistoryCheck) as server:
            server.serve_forever()
    else:
        main()
