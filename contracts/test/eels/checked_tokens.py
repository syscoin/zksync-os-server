"""Check the packed executeChecked entry on the pinned Bogota VM after authorization.

Run with the same EELS_PYTHON and SOLC as run.sh, passing the solc path as
the only argument. Tests isolate the account body from native proof checks
so even states normally excluded by VERIFY reach the actual policy guards.
"""
import sys
from pathlib import Path

from ethereum.crypto.hash import keccak256
from ethereum.forks.bogota.block_access_lists import BlockAccessListBuilder
from ethereum.forks.bogota.frame_processing import check_frame_transaction
from ethereum.forks.bogota.state_tracker import BlockState, get_storage
from ethereum.forks.bogota.transactions.frame_transaction import (
    Frame, FrameFlag, FrameMode, FrameTransaction, GasLimits, TransactionFees,
)
from ethereum.forks.bogota.vm import BlockEnvironment, BlockOutput
from ethereum.forks.bogota.vm.frame_interpreter import process_frames
from ethereum.state import Account
from ethereum_types.bytes import Bytes0, Bytes32
from ethereum_types.numeric import U64, U256, Uint

from run import PreState, account_artifacts, address, compile_evm, unhex

PROXY, DEST = address("11" * 20), address("44" * 20)
# Truncating TOKEN by a byte would still resolve to it under CALLDATALOAD's
# implicit zero padding. SECOND exercises a leading zero in a packed target.
TOKEN, SECOND = address("22" * 19 + "00"), address("00" + "33" * 19)
TAG = keccak256(b"PaliFrameAccount.executeChecked.packed.v1")[:4]
NONCE = 7
BEFORE = (1 << 128) | 3
ROTATED = BEFORE + 1 + ((NONCE + 1) << 64)


def word(n):
    return Bytes32(n.to_bytes(32, "big"))


def selector(signature):
    return keccak256(signature.encode())[:4]


def wrap(target, payload):
    assert len(target) == 20
    return TAG + target + payload


def frame(data, flags=0, mode=FrameMode.SENDER, value=0):
    return Frame(mode, FrameFlag(flags), Bytes0(), GasLimits(U64(200000), U64(300000)), U256(value), data)


def main(solc):
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    assert TAG.hex() == "4e9b1d08"
    _, implementation, runtime, _ = account_artifacts(solc)
    proxy = unhex("363d3d373d3d3d363d73") + implementation + unhex("5af43d82803e903d91602b57fd5bf3")
    probe = compile_evm(solc, Path(__file__).with_name("CheckedTokenProbe.sol"))
    token = unhex(probe["deployedBytecode"]["object"])
    codes = {PROXY: proxy, implementation: runtime, TOKEN: token, SECOND: token}
    accounts = {a: Account(Uint(1), U256(0), keccak256(code)) for a, code in codes.items()}
    accounts[PROXY] = Account(Uint(NONCE), U256(10**18), keccak256(proxy))
    rotate = frame(selector("rotateCommitment(bytes32)") + word(42))

    def run(frames, statuses, overrides=None, response=0, expected=()):
        slots = {0: 41, 1: BEFORE, **(overrides or {})}
        storage = {(PROXY, word(k)): U256(v) for k, v in slots.items()}
        storage[SECOND, word(1)] = U256(response)
        pre = PreState(accounts, {keccak256(c): c for c in codes.values()}, storage)
        block = BlockEnvironment(
            chain_id=U64(5757), state=BlockState(pre_state=pre), block_gas_limit=Uint(60_000_000),
            block_hashes=[], coinbase=address("ab" * 20), number=Uint(1), base_fee_per_gas=Uint(1),
            time=U256(1000), prev_randao=word(0), excess_blob_gas=U64(0), slot_number=U64(1),
            parent_beacon_block_root=word(0), block_access_list_builder=BlockAccessListBuilder(),
        )
        tx = FrameTransaction(U64(5757), (), U64(NONCE), PROXY, frames, TransactionFees(Uint(10**16), Uint(1)), ())
        env = check_frame_transaction(block, BlockOutput(), tx, Uint(0))
        env.frame_context.sender_approved = True
        env.frame_context.payer = PROXY
        result = process_frames(block, env)
        actual = tuple(int(r.status) for r in env.frame_context.frame_receipts)
        assert actual == statuses, (frames, slots, response, actual, statuses)
        if frames[0] == rotate:
            slots.update({0: 42, 1: ROTATED})
        for k in range(9):
            assert get_storage(env.state, PROXY, word(k)) == slots.get(k, 0)
        assert [(log.address, log.data) for log in result.logs] == list(expected)
        for a in (TOKEN, SECOND):
            last = dict(expected).get(a, word(0))
            assert get_storage(env.state, a, word(0)) == int.from_bytes(last, "big")

    for operation in ("approve", "transfer"):
        sig = selector(operation + "(address,uint256)")
        inner = sig + DEST.rjust(32, b"\0") + word(19)
        checked = wrap(TOKEN, inner)
        other = wrap(SECOND, inner)
        digest = keccak256(PROXY + inner)
        run((rotate, frame(checked)), (1, 1), expected=((TOKEN, digest),))
        nested = sig + TOKEN.rjust(32, b"\0") + word(0)
        run((rotate, frame(wrap(SECOND, nested))), (1, 1), response=7,
            expected=((SECOND, keccak256(PROXY + nested)),))
        group = (rotate, frame(checked, 4), frame(other, 4), frame(checked))
        run(group, (1, 1, 1, 1), expected=((TOKEN, digest), (SECOND, digest), (TOKEN, digest)))
        for response in range(1, 7):
            run(group, (1, 1, 0, 2), response=response)
        print(operation, "passed proxy caller, calldata, atomic rollback and nested call checks")

    # Exercise exact payload boundaries and zero bytes at both ends.
    # No part of the payload has length, padding or selector semantics here.
    for size in (0, 1, 3, 4, 7, 8, 9, 31, 32, 33, 63, 64, 65, 24575, 24576):
        payload = b"\x53" * size
        run((rotate, frame(wrap(TOKEN, payload))), (1, 1), expected=((TOKEN, keccak256(PROXY + payload)),))
    for payload in (b"\x00", b"\x00\x12\x34\x00", TAG, word(64) + word(0), bytes(24576)):
        run((rotate, frame(wrap(TOKEN, payload))), (1, 1), expected=((TOKEN, keccak256(PROXY + payload)),))
    data = wrap(TOKEN, b"\x12\x34")
    for length in range(1, 24):
        run((rotate, frame(data[:length])), (1, 0))
    for bad in (
        wrap(bytes(20), b""), wrap(PROXY, b""), wrap(DEST, b""),
        b"\xff" * 4 + data[4:], wrap(TOKEN, bytes(24577)),
        selector("executeChecked(address,bytes)") + TOKEN.rjust(32, b"\0") + word(64) + word(0),
    ):
        run((rotate, frame(bad)), (1, 0))
    # Authorization flags never belong on a checked application frame.
    for flags in (1, 2, 3):
        run((rotate, frame(data, flags)), (1, 0))
    run((rotate, frame(data, value=1)), (1, 0))
    run((rotate, frame(data, mode=FrameMode.DEFAULT)), (1, 0))
    run((frame(data),), (0,))
    run((frame(data),), (0,), {1: ROTATED - (1 << 64)})
    # Seed the nonce stamp independently of the current policy. Each guard
    # must still reject the request even with an apparently valid rollover.
    run((frame(data),), (1,), {1: ROTATED}, expected=((TOKEN, keccak256(PROXY + data[24:])),))
    for denied in ({2: 1}, {3: 1}, {5: 1}, {6: 1 << 241}, {1: ROTATED | (1200 << 160)}):
        run((frame(data),), (0,), {1: ROTATED, **denied})
    print("executeChecked passed packed data boundaries, caller and policy checks")


if __name__ == "__main__":
    main(sys.argv[1])
