"""Check reviewed v33 token icons. Only --apply imports through the private backend."""
import argparse
import http.client
import json
import os
from pathlib import Path
import re
import signal
import sys

import check


REVISION = "7bd4385d0d3a322f5fdaf6ed411325b358193ac5"
DOMAINS = {"5757": "syscoin.org", "57057": "tanenbaum.io"}
MAX_BYTES = 256 * 1024


def require(condition, reason):
    if not condition:
        raise SystemExit(reason)


def request(path, payload=None):
    # A fresh direct connection avoids redirects, proxy settings and implicit POST retries.
    conn = http.client.HTTPConnection("backend", 4000, timeout=10)
    try:
        body = None if payload is None else json.dumps(payload).encode()
        conn.request("GET" if body is None else "POST", "/api/" + path, body,
                     {"Content-Type": "application/json"})
        with conn.getresponse() as response:
            require(response.status == 200, f"Blockscout HTTP {response.status}")
            data = response.read(MAX_BYTES + 1)
            require(len(data) <= MAX_BYTES, "Oversized response")
            result = json.loads(data)
            require(isinstance(result, dict), "Expected a Blockscout object")
            return result
    finally:
        conn.close()


def reviewed_tokens(manifest):
    chain = os.environ["CHAIN_ID"]
    require(chain in DOMAINS and manifest["chain_id"] == int(chain), "Wrong manifest network")
    require(manifest["blockscout_revision"] == REVISION, "Review the backend revision")
    check.verify_hash("GENESIS_ROOT", manifest["genesis_root"])
    check.verify_hash("CHECKPOINT_HASH", manifest["checkpoint_hash"])
    height = os.environ["CHECKPOINT_HEIGHT"]
    require(re.fullmatch("[1-9][0-9]*", height) and manifest["checkpoint_height"] == int(height),
            "Expected a reviewed finalized checkpoint")
    domain = DOMAINS[chain]
    icons = {
        "ZKSYS": (18, f"https://explorer-zk.{domain}/branding-assets/zksys-token-icon.svg"),
        "USDC": (6, f"https://bridge-zk.{domain}/usdc-logo.png"),
    }
    tokens = manifest["tokens"]
    require(isinstance(tokens, list) and 1 <= len(tokens) <= len(icons), "Expected reviewed tokens")
    seen_addresses, seen_symbols = set(), set()
    for token in tokens:
        address, symbol = token["address"], token["symbol"]
        require(re.fullmatch("0x[0-9a-fA-F]{40}", address) and int(address, 16), "Invalid token address")
        require(address.lower() not in seen_addresses and symbol not in seen_symbols, "Duplicate token")
        require(icons.get(symbol) == (token["decimals"], token["icon_url"]), "Unapproved token icon or decimals")
        if chain == "5757" and symbol == "ZKSYS":
            # The 5757 prepaid tank embeds this CREATE2 proxy address.
            require(address.lower() == "0x6ebb170f69d886916d9ee9e585ce39e626cbc35d", "Wrong 5757 tank token")
        seen_addresses.add(address.lower())
        seen_symbols.add(symbol)
    return tokens


def read_token(token):
    raw = request("v2/tokens/" + token["address"])
    require(raw.get("type") == "ERC-20" and raw["address_hash"].lower() == token["address"].lower()
            and raw.get("symbol") == token["symbol"] and str(raw.get("decimals")) == str(token["decimals"])
            and isinstance(raw.get("name"), str) and raw["name"].strip(), "Indexed token identity mismatch")
    return raw


def publish(manifest, key=None):
    tokens = reviewed_tokens(manifest)
    require(key is None or re.fullmatch("[0-9a-fA-F]{64}", key), "Invalid import key")
    require(check.verify_history() == 204, "Private RPC history check failed")
    version = request("v2/config/backend-version")
    require(version.get("backend_version") in ("12.1.0", "v12.1.0"), "Unexpected Blockscout version")
    chain = request("eth-rpc", {"jsonrpc": "2.0", "id": 1, "method": "eth_chainId", "params": []})
    require(chain.get("jsonrpc") == "2.0" and chain.get("id") == 1 and "error" not in chain
            and chain.get("result") == hex(manifest["chain_id"]), "Wrong Blockscout chain")
    height = manifest["checkpoint_height"]
    block = request(f"v2/blocks/{height}")
    require(block.get("height") == height, "Wrong indexed checkpoint height")
    check.verify_hash("CHECKPOINT_HASH", block.get("hash"))

    # Preflight the entire set before the first import. Each write sets Blockscout's admin flag.
    before = [read_token(token) for token in tokens]
    for token, old in zip(tokens, before):
        if old.get("icon_url") == token["icon_url"]:
            status = "already-current"
        elif key is None:
            status = "needs-import"
        else:
            result = request("v2/import/token-info", {
                "api_key": key, "token_address": token["address"], "icon_url": token["icon_url"],
                "token_symbol": None, "token_name": None,
            })
            require(result.get("message") == "Success", "Import failed, inspect before retry")
            # A successful response alone does not establish that Blockscout accepted the URL.
            after = read_token(token)
            require(after.get("icon_url") == token["icon_url"] and after["name"] == old["name"],
                    "Import verification failed, inspect before retry")
            status = "imported-and-verified"
        print(manifest["chain_id"], token["symbol"], token["address"], status, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--apply", action="store_true", help="read the import key on stdin and publish icons")
    args = parser.parse_args()
    signal.alarm(120)
    try:
        manifest = json.loads(Path("/tokens.json").read_bytes())
        publish(manifest, sys.stdin.read(67).rstrip("\n") if args.apply else None)
    except Exception:
        # Transport errors and response bodies may contain credentials.
        raise SystemExit("Metadata check or import failed. Inspect read-only before retry.") from None


if __name__ == "__main__":
    main()
