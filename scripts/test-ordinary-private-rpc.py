#!/usr/bin/env python3
"""Run the two public Pali conformance frames through a loopback v33 RPC node."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
from urllib.request import Request, urlopen


GUEST_SHA256 = "0x27e3f0b3905621074951c8048ec6a30b5a754338855d80606569ce4ece2a5bfd"
TRANSACTION_IDS = (
    "0xfe8bb0ab5dccb29aff5c627857bc924089c712d4d586171f92395c365be10029",
    "0x13d89e4f21f06c2378f0c3654dcef887f2b66b08ce2dbde4ae46fda3540ab7c0",
)


def rpc(endpoint, method, params):
    payload = json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)).encode()
    request = Request(endpoint, payload, {"Content-Type": "application/json"})
    with urlopen(request, timeout=15) as response:
        answer = json.load(response)
    if "error" in answer:
        raise RuntimeError(f"{method}: {answer['error']}")
    return answer["result"]


@contextmanager
def fixture(binary, datadir, **overrides):
    environment = dict(os.environ, **overrides)
    with subprocess.Popen([binary, datadir, "127.0.0.1:0"], stdout=subprocess.PIPE,
                          text=True, env=environment) as process:
        try:
            for line in process.stdout:
                if line.startswith("PRIVATE_FIXTURE "):
                    _, address, root = line.split()
                    yield "http://" + address, root
                    return
            raise RuntimeError(f"node exited before opening its RPC (exit {process.poll()})")
        finally:
            process.terminate()


def profile(endpoint):
    info = rpc(endpoint, "zks_getPrivatePaymentProfile", [])
    header = rpc(endpoint, "eth_getBlockByNumber", [info["blockNumber"], False])
    assert info["guestSha256"] == GUEST_SHA256 and info["chainId"] == "0x7a69"
    assert (header["hash"], header["baseFeePerGas"]) == (info["blockHash"], info["baseFeePerGas"])
    assert (info["nativePrice"], info["pubdataPrice"]) == ("0x1", "0xa")
    return info


def budget(endpoint, height, gas, fee):
    return rpc(endpoint, "zks_checkPrivatePaymentBudget", [height, hex(gas), hex(fee), "0x0", "0x1"])


def wait_for_receipt(endpoint, txid):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        receipt = rpc(endpoint, "eth_getTransactionReceipt", [txid])
        if receipt:
            return receipt
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {txid}")


def account(endpoint, sender, height):
    return rpc(endpoint, "zks_getPrivatePaymentAccount", [sender, hex(height)])


def run(binary, frames):
    receipts = []
    accounts = []
    with tempfile.TemporaryDirectory() as data:
        with fixture(binary, data) as (endpoint, root):
            info = profile(endpoint)
            assert info["genesisStateRoot"] == root
            assert rpc(endpoint, "eth_getBlockByNumber", ["0x0", False])["stateRoot"] == root
            cases = ((2_000_000, 2_000_000 * 200_000, True),
                     (2_000_000, 1, False), (2**24, 2**24 * 200_000, True),
                     (2**24 + 1, (2**24 + 1) * 200_000, False),
                     (2**64 - 1, 2**128, False))
            for gas, fee, allowed in cases:
                assert budget(endpoint, "0x0", gas, fee) == {"blockHash": info["blockHash"], "ok": allowed}
            for index, raw in enumerate(frames):
                txid = rpc(endpoint, "eth_sendRawTransaction", [raw])
                assert txid == TRANSACTION_IDS[index]
                receipt = wait_for_receipt(endpoint, txid)
                assert receipt["type"] == "0x6" and receipt["status"] == ("0x1", "0x0")[index]
                assert receipt["blockHash"] == profile(endpoint)["blockHash"]
                compact = rpc(endpoint, "zks_getPrivatePaymentReceipt", [txid])
                assert compact == {field: receipt[field] for field in compact}
                assert "logs" not in compact and len(compact) == 10
                tx = rpc(endpoint, "eth_getTransactionByHash", [txid])
                assert tx["hash"] == txid and tx["to"] == receipt["to"]
                sender = receipt["from"]
                if index == 0:
                    accounts.append(account(endpoint, sender, 0))
                    assert accounts[0]["nonce"] == "0x0" and accounts[0]["installedCommitment"] is None
                state = account(endpoint, sender, index + 1)
                assert state["nonce"] == state["rotation"] == hex(index + 1)
                assert state["installedCommitment"] and state["installedCommitment"] != accounts[-1]["installedCommitment"]
                assert int(state["balance"], 16) < int(accounts[-1]["balance"], 16)
                assert state["blockHash"] == receipt["blockHash"]
                accounts.append(state)
                receipts.append(receipt)
        with fixture(binary, data) as (endpoint, restored_root):
            assert restored_root == root and profile(endpoint)["blockNumber"] == "0x2"
            for receipt in receipts:
                assert rpc(endpoint, "eth_getTransactionReceipt", [receipt["transactionHash"]]) == receipt
            assert [account(endpoint, sender, h) for h in range(3)] == accounts
            try:
                rpc(endpoint, "eth_sendRawTransaction", [frames[0]])
            except RuntimeError as err:
                assert "signature" in str(err).lower(), err
            else:
                raise AssertionError("restored node accepted the spent birth frame")
    print(json.dumps({"guest": GUEST_SHA256, "txids": TRANSACTION_IDS, "receipts": [r["status"] for r in receipts],
                      "rotation": accounts[-1]["rotation"], "restart": "matched"}))


def last_slot(binary, raw):
    with tempfile.TemporaryDirectory() as data, fixture(
        binary, data, ORDINARY_PRIVATE_FIXTURE_MAX_BLOCKS="1", ORDINARY_PRIVATE_FIXTURE_SEAL_INTERVAL_MS="2000",
    ) as (endpoint, _):
        def send(_):
            try:
                return rpc(endpoint, "eth_sendRawTransaction", [raw])
            except RuntimeError as err:
                assert "fixture block capacity" in str(err), err
                return None
        with ThreadPoolExecutor(2) as workers:
            hashes = list(workers.map(send, range(2)))
        assert hashes.count(None) == 1
        txid = next(h for h in hashes if h)
        assert rpc(endpoint, "eth_getTransactionByHash", [txid])["hash"] == txid
        assert not budget(endpoint, "0x0", 2_000_000, 2_000_000 * 200_000)["ok"]
        assert wait_for_receipt(endpoint, txid)["status"] == "0x1"
        assert rpc(endpoint, "eth_blockNumber", []) == "0x1" and send(0) is None
        assert rpc(endpoint, "zks_getPrivatePaymentReceipt", [txid])["status"] == "0x1"
        assert not budget(endpoint, "0x1", 2_000_000, 2_000_000 * 200_000)["ok"]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("fixtures", type=Path, help="pinned OS api/tests/fixtures directory")
    args = parser.parse_args()
    frames = ["0x" + (args.fixtures / f"shrincs-ordinary-call-{n}.hex").read_text().strip().removeprefix("0x")
              for n in (0, 1)]
    run(args.binary, frames)
    last_slot(args.binary, frames[0])
