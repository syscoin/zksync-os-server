"""Qualify the private zkOS RPC fixture against the executed EELS/Pali reference."""
import argparse
import hashlib
import json
import subprocess
import tempfile
import time
import urllib.request
from contextlib import contextmanager
from pathlib import Path

FIXTURE_SHA256 = "1e07e95eaf051f00389325420cb8dec7e77b276773da830b0de18c2296482da9"
PRICED_SHA256 = "262c52554e32136ab80b51f4c25f665ebfd7854203d65cf6c693a9c4d3b8c295"
VALUE_SHA256 = "ff82efb759e80d6a3aeb389aac2ccc026d06c3871b4b0ad986b9fe0763bd54b6"
PRICED_VALUE_SHA256 = "df9d93cdaa56eb11b8d75c30f70b45a6fcd37625d684b2cdd45d8ab5f7260a2b"
BOOTLOADER = "0x0000000000000000000000000000000000008001"
MARKER_SLOT = "0x0678b576bbd3b9af1682ceb1adf154bbfad21b773c6a087fc156df41ec0645fc"
CANONICAL_MARKER = "0x9ce093d8469aca33737fb3f9d194c4e982319de91dc4f86237560fa12fd25662"
RECOVERY = "0xaaaa000000000000000000000000000000000088"


def check(value, expected, name):
    if value != expected:
        raise ValueError(f"{name} differs: expected {expected!r}, got {value!r}")


class RpcError(Exception):
    pass


def rpc(url, method, *params):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": list(params)}).encode()
    req = urllib.request.Request(url, body, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=30) as response:
        result = json.load(response)
    if "error" in result:
        raise RpcError(f"{method}: {result['error']!r}")
    return result["result"]


@contextmanager
def node(binary, datadir, fixture, log, *, priced=False, direct=False, registration=None, rpc_contracts=None):
    with log.open("wb") as output:
        profile = "--frame-fixture-priced" if priced else "--frame-fixture"
        if direct:
            profile = "--frame-fixture-direct"
        options = [profile, fixture] if registration is None else ["--frame-fixture-registered", fixture, *registration]
        if rpc_contracts:
            options = ["--frame-fixture-registered-rpc", fixture, *registration, *rpc_contracts]
        child = subprocess.Popen([binary, datadir, "127.0.0.1:0", *options],
                                 stdout=output, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + 60
            while time.monotonic() < deadline:
                if child.poll() is not None:
                    raise RuntimeError(f"fixture exited {child.returncode}: {log.read_text()[-1600:]}")
                lines = log.read_text().splitlines()
                address = next((line.split()[1] for line in lines if line.startswith("PRIVATE_FIXTURE 127.0.0.1:")), None)
                profile = next((line.removeprefix("PALI_FRAME_PROFILE ") for line in lines if line.startswith("PALI_FRAME_PROFILE ")), None)
                if address and registration:
                    configured = next((line.split() for line in lines if line.startswith("PRIVATE_REGISTERED_GENESIS ")), None)
                    if configured:
                        identity = json.loads(registration[0].with_name("genesis-identity.json").read_bytes())
                        check(configured[1:], [identity["genesis_block_hash"], identity["tree_root"]], "registered genesis header and tree")
                        yield "http://" + address, {"schema":"registered-genesis", "chainId":"0x7a69", "genesisBlockHash": configured[1]}
                        return
                if address and profile and registration is None:
                    yield "http://" + address, json.loads(profile)
                    return
                time.sleep(0.1)
            raise TimeoutError("private fixture did not become ready")
        finally:
            child.terminate()
            try:
                child.wait(timeout=10)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


def pinned(block_hash):
    return {"blockHash": block_hash, "requireCanonical": True}


def word(number):
    return "0x" + int(number, 16).to_bytes(32, "big").hex()


def check_genesis(url, fixture, descriptor, *, registered=False):
    check(rpc(url, "eth_chainId"), "0x7a69", "chain ID")
    genesis = rpc(url, "eth_getBlockByNumber", "0x0", False)
    check(rpc(url, "eth_getBlockByHash", genesis["hash"], False)["number"], "0x0", "genesis by hash")
    check(rpc(url, "eth_getRawTransactionByHash", "0x" + "ff" * 32), None, "unknown raw transaction")
    check(descriptor, {"schema": "registered-genesis" if registered else "private-native-frame-v1", "chainId": "0x7a69",
                       "genesisBlockHash": genesis["hash"]}, "operator genesis block descriptor")
    block = pinned(genesis["hash"])
    check(rpc(url, "eth_getStorageAt", BOOTLOADER, MARKER_SLOT, block), CANONICAL_MARKER, "frame marker")
    for account, data in fixture["alloc"].items():
        check(rpc(url, "eth_getCode", account, block), data["code"], f"code at {account}")
    sender = fixture["sender"]
    check(rpc(url, "eth_getTransactionCount", sender, block), "0x0", "initial nonce")
    check(rpc(url, "eth_getBalance", sender, block), fixture["alloc"][sender]["balance"], "initial balance")
    check(rpc(url, "eth_call", {"to": RECOVERY, "data": "0x5dab2420"}, block),
          word(sender), "guardian account()")
    try:
        rpc(url, "eth_getTransactionCount", sender, pinned("0x" + "ff" * 32))
    except RpcError:
        pass
    else:
        raise ValueError("a nonexistent block hash returned a nonce")
    print(f"PASS private genesis, bytecode, marker, nonce and guardian eth_call at {genesis['hash']}", flush=True)


def zk_singleton_root(leaf):
    # zkOS commits transaction IDs and receipt hashes in a depth-32 BLAKE2s binary tree.
    empty = bytes(32)
    for _ in range(32):
        leaf = hashlib.blake2s(leaf + empty).digest()
        empty = hashlib.blake2s(empty + empty).digest()
    return "0x" + leaf.hex()


def check_included(url, sender, expected, paid_gas, gas_price):
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        receipt = rpc(url, "eth_getTransactionReceipt", expected["id"])
        if receipt is not None:
            break
        time.sleep(0.15)
    else:
        raise TimeoutError(f"receipt missing for {expected['id']}")
    check(receipt["transactionHash"], expected["id"], "receipt identification")
    check(receipt["type"], "0x6", "receipt type")
    check(receipt["effectiveGasPrice"], hex(gas_price), "paid price per gas")
    check(receipt["frameFeePaid"], hex(gas_price * int(paid_gas, 16)), "exact fee charged")
    check(receipt["gasUsed"], paid_gas, "paid gas after refunds")
    check(receipt["cumulativeGasUsed"], paid_gas, "single-transaction cumulative paid gas")
    check(receipt["payer"].lower(), expected["payer"], "payer")
    check([{"status": fr["status"], **fr["gasUsed"]} for fr in receipt["frameReceipts"]],
          expected["frameReceipts"], "frame status and gas")
    def events(logs):
        return [{k: (log[k].lower() if k == "address" else log[k]) for k in ("address", "topics", "data")} for log in logs]
    final_logs = expected.get("transferLogs", expected.get("guardianLogs", []))
    check([events(fr["logs"]) for fr in receipt["frameReceipts"]],
          [[] for _ in expected["frameReceipts"][:-1]] + [final_logs], "ordered per-frame logs")
    check(events(receipt["logs"]), final_logs, "flattened logs")
    check([int(log["logIndex"], 16) for log in receipt["logs"]], list(range(len(final_logs))), "block log indices")
    check(receipt["status"], "0x1" if all(fr["status"] == "0x1" for fr in expected["frameReceipts"]) else "0x0",
          "summary status")
    header = rpc(url, "eth_getBlockByHash", receipt["blockHash"], True)
    receipt_leaf = hashlib.blake2s(bytes.fromhex(expected["receipt"][2:])).digest()
    check(header["receiptsRoot"], zk_singleton_root(receipt_leaf), "zkOS commitment to the EELS receipt")
    check(header["transactionsRoot"], zk_singleton_root(bytes.fromhex(expected["id"][2:])),
          "zkOS commitment to the EELS transaction ID")
    check(header["gasUsed"], expected["headerGasUsed"], "two-dimensional header gas")
    check([tx["hash"] for tx in header["transactions"]], [expected["id"]], "block transaction hashes")
    check(rpc(url, "eth_getTransactionByHash", expected["id"])["hash"], expected["id"], "historical lookup")
    check(rpc(url, "eth_getRawTransactionByHash", expected["id"]), expected["raw"], "raw transaction")
    block = pinned(header["hash"])
    check(rpc(url, "eth_getCode", sender, block), expected["accountCode"], "installed proxy")
    check(rpc(url, "eth_getTransactionCount", sender, block), expected["nonce"], "canonical nonce")
    check(rpc(url, "eth_getBalance", sender, block), expected["balance"], "charged balance")
    for account, balance in expected.get("recipientBalances", {}).items():
        check(rpc(url, "eth_getBalance", account, block), balance, f"funded recipient {account}")
    for slot, value in expected["storage"].items():
        check(rpc(url, "eth_getStorageAt", sender, slot, block), word(value), f"slot {slot}")
    check(rpc(url, "eth_call", {"to": sender, "data": "0x91ee7961"}, block),
          word(expected["storage"]["0x0"]), "ownerCommitment()")
    print(f"PASS canonical {expected['id']} at {header['hash']}", flush=True)


def qualify_pair(binary, source, digest, gas_price, *, priced, preflight_only=False, pig_out=None, registration=None, worker=None, rpc_contracts=None):
    contents = source.read_bytes()
    check(hashlib.sha256(contents).hexdigest(), digest, "compiled reference fixture")
    fixture = json.loads(contents)
    # EELS records every recipient balance, including the nested and reverted transfers.
    balance = int(fixture["alloc"][fixture["sender"]]["balance"], 16)
    transactions = []
    recipients = {}
    for entry in fixture["transactions"]:
        next_recipients = {a: int(v, 16) for a, v in entry.get("recipientBalances", {}).items()}
        value_sent = sum(next_recipients.values()) - sum(recipients.values())
        recipients = next_recipients
        new_balance = int(entry["balance"], 16)
        paid_gas, remainder = divmod(balance - new_balance - value_sent, gas_price)
        check(remainder, 0, "reference fee")
        transactions.append((entry, hex(paid_gas)))
        balance = new_balance
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        with node(binary, root / "data", source, root / "node.log", priced=priced, direct=pig_out is not None, registration=registration, rpc_contracts=rpc_contracts) as (url, descriptor):
            check_genesis(url, fixture, descriptor, registered=bool(registration))
            if rpc_contracts:
                check(rpc(url, "zks_getBridgehubContract").lower(), rpc_contracts[0].lower(), "ordinary RPC Bridgehub")
                check(rpc(url, "zks_getBytecodeSupplierContract").lower(), rpc_contracts[1].lower(), "ordinary RPC bytecode supplier")
                try:
                    rpc(url, "zks_getPrivatePaymentProfile")
                except RpcError as error:
                    if "-32601" not in str(error):
                        raise
                else:
                    raise ValueError("canonical listener exposed the legacy private payment API")
            if preflight_only:
                return descriptor
            if rpc_contracts:
                # Existing public signed legacy vector from zksync_os_types.
                legacy = "0xf9015482078b8505d21dba0083022ef1947a250d5630b4cf539739df2c5dacb4c659f2488d880c46549a521b13d8b8e47ff36ab50000000000000000000000000000000000000000000066ab5a608bd00a23f2fe000000000000000000000000000000000000000000000000000000000000008000000000000000000000000048c04ed5691981c42154c6167398f95e8f38a7ff00000000000000000000000000000000000000000000000000000000632ceac70000000000000000000000000000000000000000000000000000000000000002000000000000000000000000c02aaa39b223fe8d0a0e5c4f27ead9083c756cc20000000000000000000000006c6ee5e31d828de241282b9606c8e98ea48526e225a0c9077369501641a92ef7399ff81c21639ed4fd8fc69cb793cfa1dbfab342e10aa0615facb2f1bcf3274a354cfe384a38d0cc008a11c2dd23a69111bc6930ba27a8"
                for method in ("eth_sendRawTransaction", "eth_sendRawTransactionSync"):
                    try:
                        rpc(url, method, legacy)
                    except RpcError as error:
                        if "only admits type-6" not in str(error):
                            raise
                    else:
                        raise ValueError(f"{method} queued an unsupported legacy transaction")
            for index, (entry, paid_gas) in enumerate(transactions):
                if rpc_contracts and index == 0:
                    receipt = rpc(url, "eth_sendRawTransactionSync", entry["raw"], "0x4e20")
                    check(receipt["transactionHash"], entry["id"], "synchronous transaction identification")
                    check(receipt, rpc(url, "eth_getTransactionReceipt", entry["id"]), "synchronous canonical receipt")
                else:
                    check(rpc(url, "eth_sendRawTransaction", entry["raw"]), entry["id"], "submitted transaction ID")
                check_included(url, fixture["sender"], entry, paid_gas, gas_price)
                before = rpc(url, "eth_blockNumber")
                try:
                    rpc(url, "eth_sendRawTransaction", entry["raw"])
                except RpcError:
                    pass
                else:
                    raise ValueError("previously included frame was accepted again")
                check(rpc(url, "eth_blockNumber"), before, "unchanged head after duplicate")
        with node(binary, root / "data", source, root / "restored.log", priced=priced, direct=pig_out is not None, registration=registration, rpc_contracts=rpc_contracts) as (url, descriptor):
            check_genesis(url, fixture, descriptor, registered=bool(registration))
            for entry, paid_gas in transactions:
                check_included(url, fixture["sender"], entry, paid_gas, gas_price)
            if pig_out is not None:
                direct_slot = "0x000000000000000000000000000000000000800b"
                genesis = descriptor["genesisBlockHash"]
                first = rpc(url, "eth_getBlockByNumber", "0x1", False)
                check(rpc(url, "eth_getStorageAt", direct_slot, "0x0", pinned(genesis)), word("0x0" if registration else "0x7a6a"), "genesis settlement domain")
                check(rpc(url, "eth_getStorageAt", direct_slot, "0x0", pinned(first["hash"])), word("0x7a6a"), "first block settlement domain")
                block_hashes = [rpc(url, "eth_getBlockByNumber", hex(i), False)["hash"] for i in range(1, len(transactions) + 1 + int(bool(registration)))]
        print("PASS restart and replay", flush=True)
        if pig_out is not None:
            options = ["--frame-fixture-direct", source] if registration is None else ["--frame-fixture-registered", source, *registration]
            subprocess.run([binary, root / "data", "127.0.0.1:0", *options, "--export-pig", pig_out, *(["--worker-deployment", *worker] if worker else [])], check=True)
            statement = json.loads((pig_out / "statement.json").read_bytes())
            check(statement["blocks"], block_hashes, "PIG canonical block hashes")
            check(statement["genesis_block"], genesis, "PIG canonical genesis")
            check(statement["transaction_ids"], [tx["id"] for tx, _ in transactions], "PIG transaction identity")
            chunk_ids = bytes(statement["batch"]["operator_da_input"])
            check(len(chunk_ids) % 32, 0, "PoDA id length")
            check(bool(chunk_ids), True, "nonempty PoDA")
            for i in range(0, len(chunk_ids), 32):
                identifier = chunk_ids[i:i+32].hex()
                chunk = (pig_out / "poda" / (identifier + ".bin")).read_bytes()
                check(hashlib.blake2s(chunk).hexdigest(), identifier, "authenticated PoDA bytes")
            check(statement["worker_json_sha256"], "0x" + hashlib.sha256((pig_out / "prover-input.json").read_bytes()).hexdigest(), "worker input digest")
            if worker:
                manifests = list((pig_out / "jobs").glob("*/manifest.json"))
                check(len(manifests), 1, "one normal registered worker job")
                manifest = json.loads(manifests[0].read_bytes())
                check(manifest["schema"], 1, "worker manifest schema")
                for name in ("public_input", "worker_json_sha256", "previous", "batch"):
                    check(manifest[name], statement[name], f"worker {name}")
                check(manifest["diamond"], statement["registration"]["diamond"], "registered worker diamond")
                check("0x" + hashlib.sha256(manifests[0].with_name("prover-input.json").read_bytes()).hexdigest(), manifest["worker_json_sha256"], "published worker witness")
        if priced:
            return descriptor
        with node(binary, root / "priced", source, root / "priced.log", priced=True) as (url, descriptor):
            check_genesis(url, fixture, descriptor, registered=bool(registration))
            first = fixture["transactions"][0]
            try:
                rpc(url, "eth_sendRawTransaction", first["raw"])
            except RpcError as error:
                if "OutOfNativeResourcesDuringValidation" not in str(error):
                    raise
            else:
                raise ValueError("the reference fee covered a priced native SHRINCS verification")
            check(rpc(url, "eth_blockNumber"), "0x0", "unchanged priced head")
            check(rpc(url, "eth_getTransactionReceipt", first["id"]), None, "priced rejection has no receipt")
            check(rpc(url, "eth_getTransactionCount", fixture["sender"], "latest"), "0x0", "priced rejection nonce")
            print("PASS priced native work requires sufficient signed fees", flush=True)
        return descriptor


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("--priced-fixture", type=Path)
    parser.add_argument("--value-fixture", type=Path)
    parser.add_argument("--priced-value-fixture", type=Path)
    parser.add_argument("--preflight-only", action="store_true")
    parser.add_argument("--registration", nargs=2, type=Path, metavar=("GENESIS", "POINTER"), help="qualify the funded batch against an actual private NEVM registration")
    parser.add_argument("--ordinary-rpc", nargs=2, metavar=("BRIDGEHUB", "BYTECODE_SUPPLIER"),
                        help="qualify the ordinary loopback listener using the registered funded frame genesis")
    parser.add_argument("--worker-deployment", nargs=2, type=Path, metavar=("PINS", "GUEST"), help="bind a registered job to the operator-verified private verifier release and app.bin")
    parser.add_argument("--pig-out", type=Path, help="qualify a separate settlement-bound priced genesis and export its offline native PIG")
    parser.add_argument("--descriptor-dir", type=Path, help="write the locally computed Pali profiles here")
    args = parser.parse_args()
    if args.ordinary_rpc and not args.registration:
        parser.error("--ordinary-rpc requires --registration")
    if args.worker_deployment and not (args.registration and args.pig_out):
        parser.error("--worker-deployment requires --registration and --pig-out")
    if args.registration and (not (args.pig_out or args.ordinary_rpc) or not args.priced_value_fixture):
        parser.error("--registration requires the funded priced fixture and either --pig-out or --ordinary-rpc")
    if args.pig_out and (args.preflight_only or args.pig_out.exists()):
        parser.error("--pig-out requires complete qualification and a new output directory")
    if not args.preflight_only and args.priced_fixture is None:
        parser.error("--priced-fixture is required for complete qualification")
    binary = args.binary.resolve()
    profiles = {"reference": qualify_pair(binary, args.fixture.resolve(), FIXTURE_SHA256, 2,
                                          priced=False, preflight_only=args.preflight_only)}
    if args.priced_fixture is not None:
        profiles["priced"] = qualify_pair(binary, args.priced_fixture.resolve(), PRICED_SHA256, 5001,
                                          priced=True, preflight_only=args.preflight_only)
    if args.value_fixture:
        profiles["value"] = qualify_pair(binary, args.value_fixture.resolve(), VALUE_SHA256, 2,
                                         priced=False, preflight_only=args.preflight_only)
    if args.priced_value_fixture:
        profiles["priced-value"] = qualify_pair(binary, args.priced_value_fixture.resolve(), PRICED_VALUE_SHA256, 5001,
                                                priced=True, preflight_only=args.preflight_only)
    if args.pig_out or args.ordinary_rpc:
        source, digest = ((args.priced_value_fixture, PRICED_VALUE_SHA256) if args.priced_value_fixture else (args.priced_fixture, PRICED_SHA256))
        profile = qualify_pair(binary, source.resolve(), digest, 5001, priced=True, pig_out=args.pig_out.resolve() if args.pig_out else None,
                               preflight_only=args.preflight_only, rpc_contracts=args.ordinary_rpc, registration=[p.resolve() for p in args.registration] if args.registration else None,
                               worker=[p.resolve() for p in args.worker_deployment] if args.worker_deployment else None)
        if args.registration is None:
            profiles["direct"] = profile
    if args.descriptor_dir:
        args.descriptor_dir.mkdir(parents=True, exist_ok=True)
        for name, profile in profiles.items():
            path = args.descriptor_dir / f"pali-{name}-profile.json"
            if path.exists():
                check(json.loads(path.read_text()), profile, "existing local descriptor")
            else:
                with path.open("x") as output:
                    output.write(json.dumps(profile, indent=2) + "\n")


if __name__ == "__main__":
    main()
