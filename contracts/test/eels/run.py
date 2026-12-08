"""Execute signed Pali transactions in separate blocks of the pinned Bogota reference VM."""
import argparse
import json
import subprocess
import sys
from dataclasses import replace
from pathlib import Path

from ethereum_rlp import rlp
from ethereum_types.bytes import Bytes32
from ethereum_types.numeric import U64, U256, Uint
from ethereum.crypto.hash import keccak256
from ethereum.forks.bogota.block_access_lists import BlockAccessListBuilder
from ethereum.forks.bogota.blocks import FrameTransactionReceipt
from ethereum.forks.bogota.fork_types import ExecutionGas
from ethereum.forks.bogota.fork import process_transaction
from ethereum.forks.bogota.state_tracker import BlockState, TransactionState, extract_block_diff, get_account, get_code, get_storage
from ethereum.forks.bogota.transactions import decode_transaction, get_transaction_hash
from ethereum.forks.bogota.transactions.frame_transaction import compute_frame_signature_hash
from ethereum.forks.bogota.vm import BlockEnvironment, BlockOutput
from ethereum.forks.bogota.vm.protocol_verifiers.mapping import PROTOCOL_VERIFIERS, ProtocolVerifier
from ethereum.merkle_patricia_trie import root as trie_root, trie_get
from ethereum.state import Account, Address, EMPTY_CODE_HASH


def unhex(value):
    return bytes.fromhex(value.removeprefix("0x"))


def address(value):
    return Address(unhex(value).rjust(20, b"\x00"))


class PreState:
    def __init__(self, accounts, code, storage):
        self.accounts = accounts
        self.code = code
        self.storage = storage

    def get_account_optional(self, addr):
        return self.accounts.get(addr)

    def get_code(self, code_hash):
        return self.code.get(code_hash, b"")

    def get_storage(self, addr, key):
        return self.storage.get((addr, key), U256(0))


    def apply(self, diff):
        for addr, account in diff.account_changes.items():
            if account is None:
                self.accounts.pop(addr, None)
            else:
                self.accounts[addr] = account
        self.code.update(diff.code_changes)
        self.storage = {k: v for k, v in self.storage.items() if k[0] not in diff.storage_clears}
        for addr, writes in diff.storage_changes.items():
            self.storage.update({(addr, slot): value for slot, value in writes.items()})


def compile_evm(solc, source):
    request = {
        "language": "Yul" if source.suffix == ".yul" else "Solidity",
        "sources": {source.name: {"content": source.read_text()}},
        "settings": {
            "optimizer": {"enabled": True},
            "evmVersion": "cancun",
            "outputSelection": {"*": {"*": ["evm.bytecode.object", "evm.deployedBytecode.object"]}},
        },
    }
    output = json.loads(subprocess.check_output([solc, "--standard-json"], input=json.dumps(request).encode()))
    for diagnostic in output.get("errors", []):
        if diagnostic["severity"] == "error":
            raise RuntimeError(diagnostic["formattedMessage"])
    return output["contracts"][source.name][source.stem]["evm"]


def account_artifacts(solc):
    root = Path(__file__).resolve().parents[2]
    account = compile_evm(solc, root / "yul/pali/PaliFrameAccount.yul")
    proxy = compile_evm(solc, root / "yul/pali/PaliFrameAccountProxy.yul")
    factory = address("4e59b44847b379578588920ca78fbf26c0b4956c")
    impl_creation = unhex(account["bytecode"]["object"])
    impl_code = unhex(account["deployedBytecode"]["object"])
    impl_addr = Address(keccak256(b"\xff" + factory + bytes(32) + keccak256(impl_creation))[-20:])
    template = unhex(proxy["bytecode"]["object"]) + impl_addr.rjust(32, b"\x00") + keccak256(impl_code)
    return factory, impl_addr, impl_code, template


def main():
    if not __debug__:
        raise RuntimeError("Run qualification with Python assertions enabled.")
    if len(sys.argv) == 3 and sys.argv[1] == '--emit-template':
        print('0x' + account_artifacts(sys.argv[2])[3].hex())
        return
    parser = argparse.ArgumentParser()
    for name in ("fixture", "wasm", "rpc_ipc", "solc"):
        parser.add_argument(name)
    parser.add_argument("--export-node-fixture", type=Path)
    parser.add_argument("--chain-id", type=int, choices=(31337, 5757), default=31337)
    args = parser.parse_args()
    fixture_path, wasm_path, rpc_ipc, solc = args.fixture, args.wasm, args.rpc_ipc, args.solc
    fixture_output = args.export_node_fixture
    fixture = json.loads(Path(fixture_path).read_text())
    root = Path(__file__).resolve().parents[2]
    factory, impl_addr, impl_code, template = account_artifacts(solc)
    sender = address(fixture["sender"])
    recovery = compile_evm(solc, root / "src/pali/PaliFrameRecovery.sol")
    assert keccak256(template) == unhex(fixture["creationCodeHash"])
    assert factory == address(fixture["factory"])
    # SYSCOIN: The release domain must come from the caller independently of the signed fixture.
    if fixture["chainId"] != args.chain_id:
        raise ValueError("Fixture belongs to a different chain")
    suite = fixture.get("suite")
    assert suite in (None, "value-transfer", "priced", "priced-value-transfer")
    values = suite in ("value-transfer", "priced-value-transfer")
    price = 5001 if suite in ("priced", "priced-value-transfer") else 2
    assert len(fixture["transactions"]) == (4 if values else 2)
    recipient = address("aaaa000000000000000000000000000000000070")
    reverter = address("aaaa000000000000000000000000000000000099")
    forwarder = address("aaaa000000000000000000000000000000000066")

    module = address("aaaa000000000000000000000000000000000088")
    guardian = address("42")
    arguments = subprocess.check_output([
        "cast", "abi-encode", "f(address,address[],uint256,uint48,uint48)",
        fixture["sender"], "[0x" + guardian.hex() + "]", "1", "60", "3600",
    ], text=True).strip()
    creation = "0x" + recovery["bytecode"]["object"] + arguments[2:]
    runtime = unhex(subprocess.check_output(
        ["cast", "call", "--rpc-url", rpc_ipc, "--create", creation], text=True
    ).strip())
    assert len(runtime) > 0
    factory_code = unhex("7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe03601600081602082378035828234f58015156039578182fd5b8082525050506014600cf3")
    codes = {factory: factory_code, module: runtime, impl_addr: impl_code,
             reverter: unhex("60006000fd")}
    if values:
        # Forward CALLVALUE to the existing recipient and revert if the nested call fails.
        codes[forwarder] = unhex("5f5f5f5f3473") + recipient + unhex("5af115602157005b5f5ffd")
    accounts = {addr: Account(Uint(1), U256(0), keccak256(code)) for addr, code in codes.items()}
    accounts[sender] = Account(Uint(0), U256(10**18), EMPTY_CODE_HASH)
    guardian_slot = keccak256(guardian.rjust(32, b"\x00") + bytes(32))
    state = PreState(accounts, {keccak256(code): code for code in codes.values()}, {(module, guardian_slot): U256(1)})
    def as_hex(value):
        return "0x" + value.hex()

    alloc = {}
    for addr, account in accounts.items():
        storage = {as_hex(key): hex(value) for (owner, key), value in state.storage.items() if owner == addr}
        alloc[as_hex(addr)] = {"balance": hex(account.balance), "nonce": hex(account.nonce),
                               "code": as_hex(state.get_code(account.code_hash)), "storage": storage}
    expected = []
    env = BlockEnvironment(
        chain_id=U64(args.chain_id), state=BlockState(pre_state=state), block_gas_limit=Uint(60_000_000),
        block_hashes=[], coinbase=address("ab" * 20), number=Uint(1), base_fee_per_gas=Uint(1),
        time=U256(1000), prev_randao=Bytes32(bytes(32)), excess_blob_gas=U64(0),
        parent_beacon_block_root=Bytes32(bytes(32)), block_access_list_builder=BlockAccessListBuilder(),
        slot_number=U64(1),
    )

    def verify(claim):
        verdict = subprocess.check_output(
            ["node", str(Path(__file__).with_name("verify-shrincs.mjs")), wasm_path],
            input=claim.hex(), text=True, timeout=60,
        )
        if verdict not in ("valid", "invalid"):
            raise RuntimeError("Unrecognized verifier result")
        return verdict == "valid"

    PROTOCOL_VERIFIERS[address("0102")] = ProtocolVerifier(gas_cost=ExecutionGas(Uint(250_000)), verify=verify)
    balance = 10**18
    for i, entry in enumerate(fixture["transactions"]):
        raw = unhex(entry["raw"])
        transaction = decode_transaction(raw)
        assert transaction.chain_id == args.chain_id and transaction.sender == sender
        assert get_transaction_hash(raw) == unhex(entry["txID"])
        assert compute_frame_signature_hash(transaction) == unhex(entry["signatureHash"])
        env = replace(env, state=BlockState(pre_state=state), number=Uint(i + 1),
                      time=U256(1000 + i), slot_number=U64(i + 1), block_access_list_builder=BlockAccessListBuilder())
        output = BlockOutput()
        process_transaction(env, output, transaction, Uint(0))
        encoded = trie_get(output.receipts_trie, rlp.encode(Uint(0)))
        assert encoded[0] == 6
        receipt = rlp.decode_to(FrameTransactionReceipt, encoded[1:])
        frames = receipt.frame_receipts
        assert receipt.payer == sender
        reverted = i == (2 if values else 1)
        assert [int(fr.status) for fr in frames] == [1] * (4 if i == 0 else 3) + [int(not reverted)]
        view = TransactionState(parent=env.state)
        current = get_account(view, sender)
        def slot(index):
            return int(get_storage(view, sender, Bytes32(index.to_bytes(32, "big"))))
        assert slot(0) == int(entry["nextCommitment"], 16)
        assert slot(1) & (2**64 - 1) == i + 1
        assert slot(3) == (0 if values else int.from_bytes(module, "big"))
        assert slot(4) == (0 if values else 1) and current.nonce == i + 2
        expected_code = unhex("363d3d373d3d3d363d73") + impl_addr + unhex("5af43d82803e903d91602b57fd5bf3")
        assert get_code(view, current.code_hash) == expected_code
        used = int(output.cumulative_gas_used)
        paid = (12345, 321, 0, 19)[i] if values else 0
        assert balance - int(current.balance) == price * used + paid
        value_state = {}
        if values:
            def transfer(origin, target, amount):
                return (address("ff" * 19 + "fe"),
                        (keccak256(b"Transfer(address,address,uint256)"), origin.rjust(32, b"\0"), target.rjust(32, b"\0")),
                        amount.to_bytes(32, "big"))
            assert all(not fr.logs for fr in frames[:-1])
            events = [(log.address, tuple(log.topics), log.data) for log in frames[-1].logs]
            expected_events = ([transfer(sender, recipient, paid)] if i < 2 else [] if reverted else
                               [transfer(sender, forwarder, paid), transfer(forwarder, recipient, paid)])
            assert events == expected_events
            balances = {as_hex(a): hex(get_account(view, a).balance) for a in (recipient, reverter, forwarder)}
            assert get_account(view, recipient).balance == (12345, 12666, 12666, 12685)[i]
            assert get_account(view, reverter).balance == get_account(view, forwarder).balance == 0
            value_state = {"recipientBalances": balances, "transferLogs": [
                {"address": as_hex(a), "topics": [as_hex(t) for t in topics], "data": as_hex(data)}
                for a, topics, data in events]}
        if fixture_output is not None:
            expected.append({
                "raw": entry["raw"], "id": as_hex(get_transaction_hash(raw)),
                "headerGasUsed": hex(max(output.block_gas_used, output.block_state_gas_used)),
                "receiptsRoot": as_hex(trie_root(output.receipts_trie)), "transactionsRoot": as_hex(trie_root(output.transactions_trie)),
                "receipt": as_hex(encoded), "payer": as_hex(receipt.payer),
                "frameReceipts": [{"status": hex(fr.status), "execution": hex(fr.gas_used.execution),
                                  "state": hex(fr.gas_used.state)} for fr in frames],
                "nonce": hex(current.nonce), "balance": hex(current.balance),
                "storage": {hex(slot_id): hex(slot(slot_id)) for slot_id in (0, 1, 3, 4)},
                "accountCode": as_hex(expected_code), **value_state,
            })
        state.apply(extract_block_diff(env.state))
        balance = int(current.balance)
        print(json.dumps({"tx": entry["txID"], "paidGas": used, "nonce": int(current.nonce),
                          "rotation": i + 1, "receipt": "0x" + encoded.hex()}))

    if fixture_output is not None:
        fixture_output.write_text(json.dumps({
            "chainId": args.chain_id, "sender": as_hex(sender), "alloc": alloc,
            "transactions": expected,
        }, indent=2) + "\n")


if __name__ == "__main__":
    main()
