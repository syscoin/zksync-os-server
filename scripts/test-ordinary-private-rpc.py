#!/usr/bin/env python3
"""Exercise the prepared server with two public Pali conformance frames."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time
from urllib.request import Request, urlopen


def rpc(endpoint, method, params):
    payload = json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)).encode()
    request = Request(endpoint, payload, {"Content-Type": "application/json"})
    with urlopen(request, timeout=15) as response:
        answer = json.load(response)
    if "error" in answer:
        raise RuntimeError(f"{method}: {answer['error']}")
    return answer["result"]


def profile(endpoint):
    info = rpc(endpoint, "zks_getPrivatePaymentProfile", [])
    header = rpc(endpoint, "eth_getBlockByNumber", [info["blockNumber"], False])
    assert (header["hash"], header["baseFeePerGas"]) == (info["blockHash"], info["baseFeePerGas"])
    assert (info["nativePrice"],info["pubdataPrice"]) == ("0x1","0xa")
    height=info["blockNumber"]
    for gas, total, length, ok in ((2_000_000,2_000_000 * 200_000,1,True),(2_000_000,1,1,False),(2**64-1,2**128,1,False)):
        result=rpc(endpoint,"zks_checkPrivatePaymentBudget",[height,hex(gas),hex(total),"0x0",hex(length)])
        assert result == {"blockHash":info["blockHash"],"ok":ok}
    return info


def run(binary, frames):
    receipts = []
    with tempfile.TemporaryDirectory() as datadir:
        for initial in (True, False):
            with subprocess.Popen([binary, datadir, "127.0.0.1:0"], stdout=subprocess.PIPE, text=True) as process:
                try:
                    marker, address, root = process.stdout.readline().split()
                    assert marker == "PRIVATE_FIXTURE"
                    endpoint = "http://" + address
                    assert profile(endpoint)["genesisStateRoot"] == root
                    if initial:
                        assert rpc(endpoint, "eth_getBlockByNumber", ["0x0", False])["stateRoot"] == root
                        for index, frame in enumerate(frames):
                            raw = "0x" + frame.read_text().strip().removeprefix("0x")
                            txid = rpc(endpoint, "eth_sendRawTransaction", [raw])
                            for _ in range(100):
                                receipt = rpc(endpoint, "eth_getTransactionReceipt", [txid])
                                if receipt:
                                    break
                                time.sleep(0.1)
                            assert receipt and receipt["type"] == "0x6"
                            assert receipt["status"] == ("0x1" if index == 0 else "0x0")
                            assert receipt["blockHash"] == profile(endpoint)["blockHash"]
                            compact = rpc(endpoint, "zks_getPrivatePaymentReceipt", [txid])
                            assert compact == {field: receipt[field] for field in compact}
                            assert "logs" not in compact and len(compact) == 10
                            transaction=rpc(endpoint,"eth_getTransactionByHash",[txid])
                            assert transaction["hash"] == txid and transaction["to"] == receipt["to"]
                            receipts.append(receipt)
                    else:
                        assert profile(endpoint)["blockNumber"] == "0x2"
                        for expected in receipts:
                            assert rpc(endpoint, "eth_getTransactionReceipt", [expected["transactionHash"]]) == expected
                finally:
                    process.terminate()
    print(json.dumps([r["transactionHash"] for r in receipts]))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("fixtures", type=Path, help="prepared OS api/tests/fixtures directory")
    args = parser.parse_args()
    run(args.binary, [args.fixtures / f"shrincs-ordinary-call-{i}.hex" for i in (0, 1)])
