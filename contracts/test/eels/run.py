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


GUARDIAN_ACTIVITY = keccak256(b"GuardianActivity(uint8,bytes32,uint256)")
REPLACEMENT = address("aaaa000000000000000000000000000000000089")
RECOVERY_DELAY, RECOVERY_WINDOW = 60, 3600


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


def check_guardian(fixture, state, env, sender, guardian, module, recipient):
    """Execute independently signed payments, votes and recovery against the same funded proxy."""
    from ethereum.forks.bogota.exceptions import FrameTransactionExecutionError
    assert fixture["tariff"] == "reference" and env.chain_id == 5757
    assert address(fixture["accountModule"]) == module and address(fixture["recipient"]) == recipient
    scenario = fixture["scenario"]
    required_dual = scenario in ("owner", "approver")
    protected = scenario in ("notice-approver", "retire-dual", "timeout-dual", "freeze-only", "replace")
    labels = {
        "notice-approver": "enable-at-birth vote queue-payment approve queue release",
        "birth": "enable-at-birth queue-payment cancel queue-recovery recovery-only vote recover ordinary-again",
        "replace": "enable-at-birth queue-payment freeze replace queue release",
        "retire-solo": "enable-at-birth vote retire ordinary-again",
        "retire-dual": "enable-at-birth vote retire queue release",
        "required-solo": "enable-at-birth vote during-notice required-key approve ordinary-again",
        "freeze-only": ("enable-at-birth freeze repeat-freeze queue-payment release-after-thaw spent-freeze "
                        "queue-rearm rearm refreeze retire queue release"),
        "timeout-solo": "enable-at-birth unprotected-freeze vote too-soon recover ordinary-again",
        "timeout-dual": "enable-at-birth queue-payment vote too-soon recover queue release",
    }
    sequence = (
        "ordinary enable dual reverted-call add-delay queue release second-request freeze vote "
        "required-key approve spent-freeze queue-removal remove ordinary-again"
        if required_dual else labels[scenario]
    )
    assert [t["label"] for t in fixture["transactions"]] == sequence.split()
    fields = [int(x, 0) for x in fixture["proposalValues"]]
    owner, rotation, approval, index, epoch, salt = fields
    def word(x):
        return x.to_bytes(32, "big")

    encoded = b"".join(map(word, fields))
    domain = word(5757) + module.rjust(32, b"\0") + sender.rjust(32, b"\0")
    proposal = keccak256(domain + encoded)
    assert proposal == unhex(fixture["proposal"]) and owner == int(fixture["restoredOwner"], 16)
    assert bool(approval) == (protected or required_dual)
    kinds = {
        "enable": [1], "enable-at-birth": [1], "dual": [3], "reverted-call": [3],
        "add-delay": [3, 1], "release": [3], "release-after-thaw": [3], "cancel": [4],
        "freeze": [5], "refreeze": [5], "replace": [3, 1], "rearm": [3, 1],
        "vote": [6], "approve": [7, 8], "recover": [8], "retire": [9],
        "remove": [3, 1], "recovery-only": [3, 1],
    }
    freezes = ("freeze", "refreeze", "repeat-freeze", "spent-freeze", "unprotected-freeze")
    executions = ("required-key", "too-soon", "recover")
    failed = ("reverted-call", "repeat-freeze", "spent-freeze", "unprotected-freeze", "required-key", "too-soon")
    paid = freeze_until = ready = last_time = 0
    remaining = {sender: 10**18, guardian: 10**18}
    def block(i, time):
        return replace(env, state=BlockState(pre_state=state), number=Uint(i),
                       time=U256(int(time)), slot_number=U64(i), block_access_list_builder=BlockAccessListBuilder())
    def rejected(i, raw, time):
        try:
            process_transaction(block(i, time), BlockOutput(), decode_transaction(unhex(raw)), Uint(0))
        except FrameTransactionExecutionError as exc:
            if "VERIFY frame failed" in str(exc):
                return
            raise
        raise AssertionError("expected account VERIFY to refuse the transaction")
    def execute(i, tx, when):
        current = block(i, when)
        out = BlockOutput()
        process_transaction(current, out, tx, Uint(0))
        encoded = trie_get(out.receipts_trie, rlp.encode(Uint(0)))
        assert encoded[0] == 6
        receipt = rlp.decode_to(FrameTransactionReceipt, encoded[1:])
        logs = [log for frame in receipt.frame_receipts for log in frame.logs if log.address == sender]
        return current, receipt, logs
    for i, entry in enumerate(fixture["transactions"], 1):
        raw = unhex(entry["raw"])
        tx = decode_transaction(raw)
        assert tx.chain_id == 5757 and tx.sender == (guardian if entry["voting"] else sender)
        assert get_transaction_hash(raw) == unhex(entry["id"])
        assert compute_frame_signature_hash(tx) == unhex(entry["digest"])
        label = entry["label"]
        when = int(entry["time"])
        assert when > last_time
        last_time = when
        before = [int(state.get_storage(sender, Bytes32(word(n)))) for n in range(10)]
        queued = word(before[7])
        queue_expiry = before[8] + 7 * 86400
        assert entry["voting"] == (label in freezes + executions + ("vote",))
        assert entry["revert"] == (label in failed)
        dual = label in ("dual", "reverted-call", "add-delay", "cancel", "release", "release-after-thaw",
                         "remove", "recovery-only", "replace", "rearm") or (label == "retire" and protected)
        assert entry["proofs"] == 1 + int(dual)
        if entry["voting"]:
            assert tx.frames[-1].to == module
            if label in freezes:
                assert tx.frames[-1].data == keccak256(b"freeze(uint256)")[:4] + word(before[4])
            elif label == "vote":
                assert tx.frames[-1].data == keccak256(b"vote(bytes32,uint64,bytes32,uint64,uint256,bytes32)")[:4] + encoded
                ready = when + (before[6] >> 64 & (2**48 - 1)) + RECOVERY_DELAY
            else:
                assert tx.frames[-1].data == keccak256(b"execute(bytes32)")[:4] + proposal
        if label in ("release", "release-after-thaw", "remove", "recovery-only", "rearm"):
            assert when == before[8] and queued == unhex(entry["digest"])
            rejected(i, entry["raw"], when - 1)
            rejected(i, entry["raw"], queue_expiry)
        if label == "vote" and required_dual:
            rejected(i, fixture["stale"]["raw"], fixture["releaseAt"])
        if label == "replace" or (label == "retire" and not ready):
            assert when < freeze_until and not ready
            rejected(i, entry["raw"], freeze_until)
        if label == "queue-payment" and scenario == "freeze-only":
            assert when == freeze_until
            rejected(i, entry["raw"], when - 1)
        if label == "cancel":
            rejected(i, entry["raw"], queue_expiry)
            # A fork can replace the queued payment but keep this nonce and both keys.
            key = (sender, Bytes32(word(7)))
            saved = state.storage[key]
            assert saved == int.from_bytes(queued, "big") != 0
            try:
                state.storage[key] = U256(1 if saved != 1 else 2)
                rejected(i, entry["raw"], when)
            finally:
                state.storage[key] = saved
        if label in ("approve", "retire"):
            named = proposal if ready else bytes(32)
            assert tx.frames[-1].data == (
                keccak256(b"decideRecovery(address,uint256,bytes32,uint96,bool)")[:4]
                + module.rjust(32, b"\0") + word(before[4]) + named + word(ready or freeze_until)
                + word(int(label == "approve"))
            )
            if label == "approve":
                assert before[6] >> 241 == 1 and ready <= when < ready + RECOVERY_WINDOW
                second = tx.frames[-2].data[:4] == keccak256(b"rotateApproval(bytes32)")[:4]
                assert second == (scenario in ("approver", "notice-approver"))
                if scenario == "notice-approver":
                    assert when == ready and before[7] and before[8] < ready
                    assert (before[1] & (2**64 - 1), before[6] & (2**64 - 1)) == (2, 0)
                    assert tx.frames[-2].data[4:] == unhex(fixture["consentSuccessor"])
                    assert int(fixture["consentSuccessor"], 16) not in (0, before[5], approval)
                rejected(i, entry["raw"], ready + RECOVERY_WINDOW)
            elif ready:
                assert when < ready
        if label in ("required-key", "too-soon", "recover"):
            assert when == ready - int(label == "too-soon")
            assert before[6] >> 241 == int(label == "required-key")
            if label == "required-key":
                # Replay the next owner-side approval before this guardian-only attempt.
                # Neither proxy nonce nor replacement terms depend on the failed guardian call.
                raw_approval = fixture["transactions"][i]["raw"]
                rejected(i, raw_approval, ready - 1)
                exact, valid, events = execute(i, decode_transaction(unhex(raw_approval)), ready)
                assert all(int(fr.status) == 1 for fr in valid.frame_receipts)
                assert [int.from_bytes(log.topics[1], "big") for log in events] == [7, 8]
                now = TransactionState(parent=exact.state)
                assert [int(get_storage(now, sender, Bytes32(word(n)))) for n in (0, 5)] == [owner, approval]
            elif label == "recover":
                # A valid guardian transaction can still have a failed recovery call.
                _, late, late_logs = execute(i, tx, ready + RECOVERY_WINDOW)
                assert not late_logs and [int(fr.status) for fr in late.frame_receipts] == [1, 1, 1, 0]
        current, receipt, logs = execute(i, tx, when)
        if label in ("freeze", "refreeze"):
            assert freeze_until == 0 and before[5]
            freeze_until = when + 7 * 86400
            if before[7]:
                # The queued digest remains stored after expiry. The freeze clock starts at inclusion.
                assert when < queue_expiry
                _, _, late = execute(i, tx, queue_expiry)
                assert len(late) == 1 and late[0].topics == logs[0].topics
                assert late[0].data == word(queue_expiry + 7 * 86400)
        elif label in ("approve", "recover"):
            freeze_until = min(freeze_until, when)
        elif label in ("retire", "rearm", "replace", "remove"):
            freeze_until = 0
        frames = receipt.frame_receipts
        status = [int(fr.status) for fr in frames]
        gas = [(int(fr.gas_used.execution), int(fr.gas_used.state)) for fr in frames]
        print(entry["label"], status, gas, flush=True)
        assert receipt.payer == tx.sender
        expected = [2] if label.startswith("queue") or label == "second-request" else kinds.get(label, [])
        assert [int.from_bytes(log.topics[1], "big") for log in logs] == expected
        for log, kind in zip(logs, expected):
            assert len(log.topics) == 3 and log.topics[0] == GUARDIAN_ACTIVITY and len(log.data) == 32
            request = unhex(entry["digest"])
            if kind == 2:
                request = unhex(entry["queued"])
                assert request != bytes(32) and int(entry["readyAt"]) == when + 2 * 86400
            elif kind in (4, 5):
                request = queued
            elif kind >= 6:
                request = proposal if ready else bytes(32)
            assert log.topics[2] == request
            detail = {1: int(entry["delay"]), 2: int(entry["readyAt"]), 5: freeze_until, 6: ready, 9: before[4]}
            assert int.from_bytes(log.data, "big") == detail.get(kind, 0)
        assert status == [1] * (entry["proofs"] + 2 + (int(entry["nonce"]) == 2)) + [int(not entry["revert"])]
        view = TransactionState(parent=current.state)
        def slot(index, addr=sender):
            return int(get_storage(view, addr, Bytes32(word(index))))
        assert get_account(view, tx.sender).nonce == int(entry["nonce"])
        assert slot(0, tx.sender) == int(entry["expectedOwner"], 16)
        assert slot(1, tx.sender) & (2**64 - 1) == int(entry["rotation"])
        assert slot(1) >> 160 == int(entry["freezeUntil"]) == freeze_until
        assert entry["frozen"] == (when < freeze_until)
        assert slot(3) == int(entry["module"], 16)
        assert slot(4) == int(entry["epoch"])
        assert slot(5) == int(entry["approval"], 16)
        assert slot(6) & (2**64 - 1) == int(entry["index"])
        assert slot(6) >> 64 & (2**48 - 1) == int(entry["delay"])
        assert slot(6) >> 112 & (2**128 - 1) == int(entry["singleFee"])
        assert slot(6) >> 240 == int(entry["required"]) << 1
        assert slot(7) == int(entry["queued"], 16)
        assert slot(8) == int(entry["readyAt"])
        assert slot(9) == 0
        if label in ("freeze", "refreeze"):
            assert slot(7) == slot(8) == 0
            assert slot(int.from_bytes(keccak256(word(before[4]) + word(7)), "big"), module) == 1
        if label == "queue-payment" and scenario == "notice-approver":
            assert when < ready and not before[7] and slot(7)
            assert slot(1) & (2**64 - 1) == 2 and slot(0) != before[0]
            assert slot(5) == before[5] and slot(6) == before[6]
        if label == "during-notice":
            assert when < ready and not freeze_until and int(entry["paid"]) == 17
        if label == "vote":
            assert epoch == slot(4)
            if scenario == "notice-approver":
                assert (before[1] & (2**64 - 1), before[6] & (2**64 - 1)) == (1, 0)
                assert (rotation, index) == (3, 2)
            if scenario == "timeout-dual":
                assert before[7] and before[8] > when and not freeze_until
            assert slot(2, module) == int.from_bytes(guardian, "big")
            assert [slot(n, module) for n in (3, 4, 5)] == [owner, approval, salt]
            assert slot(6, module) == (rotation | index << 64)
            status_key = keccak256(proposal + word(1))
            assert slot(int.from_bytes(status_key, "big"), module) == (1 | ready << 160)
        if entry["voting"] and (entry["revert"] or label == "vote"):
            # A notice may only change the module. It cannot freeze spending or discard a queued payment.
            assert [slot(n) for n in range(10)] == before
        if label in ("approve", "recover"):
            recovered = [log for frame in frames for log in frame.logs if log.address == module]
            assert len(recovered) == 1 and list(recovered[0].topics) == [
                keccak256(b"Recovered(bytes32,bytes32)"), proposal, word(owner),
            ]
        if label in ("recover", "approve", "retire"):
            assert slot(4) == before[4] + 1 and slot(7) == slot(8) == 0
            assert slot(3) == (int.from_bytes(module, "big") if before[5] and label != "retire" else 0)
            if label == "retire":
                assert slot(6) >> 240 == 0 and bool(slot(5)) == bool(before[5])
            else:
                assert (slot(0), slot(5)) == (owner, approval)
                assert slot(1) & (2**64 - 1) == rotation and slot(6) & (2**64 - 1) == index
                assert slot(6) >> 64 == (before[6] >> 64 if approval else 0)
        if label == "cancel":
            assert slot(5) and slot(7) == slot(8) == 0
        if label == "replace":
            assert slot(3) == int.from_bytes(REPLACEMENT, "big") and slot(4) == 2
            assert slot(5) and slot(7) == slot(8) == 0 and slot(6) == before[6] + 1
            assert slot(2, REPLACEMENT) == 0x43 and slot(2, module) == int.from_bytes(guardian, "big")
        paid += int(entry["paid"])
        assert get_account(view, recipient).balance == paid
        for payer in (sender, guardian):
            new_balance = int(get_account(view, payer).balance)
            if payer == tx.sender:
                assert 0 < remaining[payer] - new_balance - int(entry["paid"]) <= 5_000_000_000_000
            else:
                assert remaining[payer] == new_balance
            remaining[payer] = new_balance
        state.apply(extract_block_diff(current.state))
    assert paid == (60 if required_dual else {"freeze-only": 14, "required-solo": 28}.get(scenario, 11))
    if protected:
        assert slot(5) and slot(6) >> 64 & (2**48 - 1) == 2 * 86400
    else:
        assert slot(3) == slot(5) == slot(6) == 0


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
    guardian_flow = fixture.get("suite") == "guardian"
    assert factory == address(fixture["factory"])
    # SYSCOIN: The release domain must come from the caller independently of the signed fixture.
    if int(fixture["chainId"]) != args.chain_id:
        raise ValueError("Fixture belongs to a different chain")
    suite = fixture.get("suite")
    assert suite in (None, "value-transfer", "priced", "priced-value-transfer", "guardian")
    values = suite in ("value-transfer", "priced-value-transfer")
    price = 5001 if suite in ("priced", "priced-value-transfer") else 2
    if not guardian_flow:
        assert len(fixture["transactions"]) == (4 if values else 2)
    recipient = address("aaaa000000000000000000000000000000000070")
    reverter = address("aaaa000000000000000000000000000000000099")
    forwarder = address("aaaa000000000000000000000000000000000066")

    module = address("aaaa000000000000000000000000000000000088")
    guardian = address(fixture["voter"]) if guardian_flow else address("42")
    arguments = subprocess.check_output([
        "cast", "abi-encode", "f(address,address[],uint256,uint48,uint48)",
        fixture["sender"], "[0x" + guardian.hex() + "]", "1", str(RECOVERY_DELAY), str(RECOVERY_WINDOW),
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
    # Preinstall the same one-of-one policy with a distinct guardian in storage.
    member = Bytes32((2).to_bytes(32, "big"))
    membership = {(module, member): U256(int.from_bytes(guardian, "big"))}
    if guardian_flow and fixture["scenario"] == "replace":
        codes[REPLACEMENT] = runtime
        membership[REPLACEMENT, member] = U256(0x43)
    accounts = {addr: Account(Uint(1), U256(0), keccak256(code)) for addr, code in codes.items()}
    accounts[sender] = Account(Uint(0), U256(10**18), EMPTY_CODE_HASH)
    if guardian_flow:
        accounts[guardian] = Account(Uint(0), U256(10**18), EMPTY_CODE_HASH)
    state = PreState(accounts, {keccak256(code): code for code in codes.values()}, membership)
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
    if guardian_flow:
        return check_guardian(fixture, state, env, sender, guardian, module, recipient)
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
        assert all(not fr.logs for fr in frames[:-1])
        events = [(log.address, tuple(log.topics), log.data) for log in frames[-1].logs]
        state_fields = {}
        if values:
            def transfer(origin, target, amount):
                return (address("ff" * 19 + "fe"),
                        (keccak256(b"Transfer(address,address,uint256)"), origin.rjust(32, b"\0"), target.rjust(32, b"\0")),
                        amount.to_bytes(32, "big"))
            expected_events = ([transfer(sender, recipient, paid)] if i < 2 else [] if reverted else
                               [transfer(sender, forwarder, paid), transfer(forwarder, recipient, paid)])
            balances = {as_hex(a): hex(get_account(view, a).balance) for a in (recipient, reverter, forwarder)}
            assert get_account(view, recipient).balance == (12345, 12666, 12666, 12685)[i]
            assert get_account(view, reverter).balance == get_account(view, forwarder).balance == 0
            state_fields["recipientBalances"] = balances
        else:
            expected_events = [] if reverted else [
                (sender, (GUARDIAN_ACTIVITY, (1).to_bytes(32, "big"), unhex(entry["signatureHash"])), bytes(32))
            ]
        assert events == expected_events
        if values or events:
            state_fields["transferLogs" if values else "guardianLogs"] = [
                {"address": as_hex(a), "topics": [as_hex(t) for t in topics], "data": as_hex(data)}
                for a, topics, data in events]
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
                "accountCode": as_hex(expected_code), **state_fields,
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
