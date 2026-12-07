// SPDX-License-Identifier: MIT
// Shared immutable implementation installed once. Accounts initialize storage in their own CREATE2 proxy.
object "PaliFrameAccount" {
    code {
        let size := datasize("Account")
        datacopy(0, dataoffset("Account"), size)
        return(0, size)
    }
    object "Account" {
        code {
            // The VERIFY frame receives raw authorization data, which may begin with any selector.
            if eq(caller(), 0xaa) {
                if eq(frameParam(2, txParam(10)), 1) { verify() }
            }
            if iszero(calldatasize()) { stop() }
            if callvalue() { revert(0, 0) }
            switch shr(224, calldataload(0))
            case 0x91ee7961 { answer(sload(0)) } // ownerCommitment()
            case 0xc5dbd5a7 { answer(rotation()) } // ownerRotation()
            case 0x3a5381b5 { answer(sload(2)) } // validator()
            case 0x0ee9bf14 { answer(sload(3)) } // recoveryModule()
            case 0xd4e4518a { answer(sload(4)) } // recoveryEpoch()
            case 0x7c81d622 { // rotateCommitment(bytes32)
                onlySelfFrame()
                let next := calldataload(4)
                let epoch := rotation()
                if or(iszero(eq(calldatasize(), 36)), sload(2)) { revert(0, 0) }
                if or(iszero(next), eq(sload(0), next)) { revert(0, 0) }
                if or(eq(epoch, 0xffffffffffffffff), rotatedThisTx()) { revert(0, 0) }
                sstore(0, next)
                sstore(1, or(shl(128, 1), or(shl(64, add(txParam(1), 1)), add(epoch, 1))))
                stop()
            }
            case 0xda6d9c3a { // setValidator(address,bytes32)
                onlyManagementFrame()
                if iszero(eq(calldatasize(), 68)) { revert(0, 0) }
                let policy := addressArgument(4)
                let next := calldataload(36)
                switch policy
                case 0 {
                    if or(iszero(next), eq(next, sload(0))) { revert(0, 0) }
                    sstore(0, next)
                }
                default {
                    if or(or(iszero(extcodesize(policy)), eq(policy, address())), next) { revert(0, 0) }
                    sstore(0, 0)
                }
                sstore(2, policy)
                stop()
            }
            case 0xfec90ec0 { // setRecoveryModule(address)
                onlyManagementFrame()
                if iszero(eq(calldatasize(), 36)) { revert(0, 0) }
                let recovery := addressArgument(4)
                if and(iszero(iszero(recovery)), or(iszero(extcodesize(recovery)), eq(recovery, address()))) {
                    revert(0, 0)
                }
                sstore(3, recovery)
                // Reinstalling the same module also invalidates its outstanding proposals.
                sstore(4, add(sload(4), 1))
                stop()
            }
            case 0x9c907cf1 { // recover(bytes32,uint64,uint256)
                let module := sload(3)
                if or(iszero(module), iszero(eq(caller(), module))) { revert(0, 0) }
                if iszero(eq(calldatasize(), 100)) { revert(0, 0) }
                let next := calldataload(4)
                if or(or(iszero(next), eq(next, sload(0))), iszero(eq(calldataload(68), sload(4)))) { revert(0, 0) }
                let freshRotation := calldataload(36)
                if iszero(lt(freshRotation, 0xffffffffffffffff)) { revert(0, 0) }
                sstore(0, next)
                sstore(1, or(shl(128, 1), freshRotation))
                sstore(2, 0)
                sstore(3, 0)
                sstore(4, add(sload(4), 1))
                stop()
            }
            default { revert(0, 0) }

            function verify() {
                if iszero(eq(txParam(2), address())) { revert(0, 0) }
                let index := txParam(10)
                let scope := frameParam(3, index)
                if iszero(or(eq(scope, 2), eq(scope, 3))) { revert(0, 0) }
                let digest := txParam(8)
                let policy := sload(2)
                switch policy
                case 0 {
                    verifyOwner(digest)
                    let roll := add(index, 1)
                    if eq(scope, 2) {
                        if iszero(and(eq(frameParam(2, roll), 1), eq(frameParam(3, roll), 1))) { revert(0, 0) }
                        roll := add(roll, 1)
                    }
                    requireRollover(roll, calldataload(80))
                }
                default {
                    // ERC-1271 policy is explicitly installed by this account and sees the
                    // canonical hash of every signed frame, including changes of authority.
                    mstore(0, shl(224, 0x1626ba7e))
                    mstore(4, digest)
                    mstore(36, 64)
                    let n := calldatasize()
                    mstore(68, n)
                    calldatacopy(100, 0, n)
                    mstore(add(100, n), 0)
                    let size := add(100, and(add(n, 31), not(31)))
                    if iszero(staticcall(gas(), policy, 0, size, 0, 32)) { revert(0, 0) }
                    if or(lt(returndatasize(), 32), iszero(eq(mload(0), shl(224, 0x1626ba7e)))) { revert(0, 0) }
                }
                verbatim_3i_0o(hex"aa", 0, 0, scope)
            }
            function verifyOwner(digest) {
                // VERIFY cannot inspect PROOF calldata. Reopen the key here and check
                // the exact same key digest against the protocol verifier's proven claim.
                if iszero(eq(calldatasize(), 112)) { revert(0, 0) }
                let epoch := rotation()
                if eq(epoch, 0xffffffffffffffff) { revert(0, 0) }
                let tag := 0x30febc9a5fe28cb3b3fd2d8082212d141a5c3392d3de2d239ebcc1e619d5c3f1
                mstore(0, tag)
                mstore(32, tag)
                mstore(64, chainid())
                mstore(96, shl(192, epoch))
                calldatacopy(104, 0, 80)
                if iszero(eq(sha(0, 184), sload(0))) { revert(0, 0) }
                let key := sha(136, 48)
                if iszero(verbatim_3i_1o(hex"b4", 0x0102, key, digest)) { revert(0, 0) }
            }
            function requireRollover(index, next) {
                if or(iszero(next), eq(next, sload(0))) { revert(0, 0) }
                if iszero(eq(frameParam(0, index), address())) { revert(0, 0) }
                if or(iszero(eq(frameParam(2, index), 2)), frameParam(3, index)) { revert(0, 0) }
                if or(frameParam(8, index), iszero(eq(frameParam(4, index), 36))) { revert(0, 0) }
                // The isolated rollover performs only two nonzero-to-nonzero writes.
                // Its budget must be independent of the following application frame.
                if or(lt(frameParam(1, index), 64000), lt(frameParam(9, index), 100000)) { revert(0, 0) }
                if iszero(eq(shr(224, verbatim_2i_1o(hex"b1", 0, index)), 0x7c81d622)) { revert(0, 0) }
                if iszero(eq(verbatim_2i_1o(hex"b1", 4, index), next)) { revert(0, 0) }
            }
            function rotation() -> result { result := and(sload(1), 0xffffffffffffffff) }
            function rotatedThisTx() -> result {
                result := eq(and(shr(64, sload(1)), 0xffffffffffffffff), add(txParam(1), 1))
            }
            function onlySelfFrame() {
                if iszero(eq(caller(), address())) { revert(0, 0) }
                if iszero(eq(txParam(2), address())) { revert(0, 0) }
                let index := txParam(10)
                if iszero(and(eq(frameParam(0, index), address()), eq(frameParam(2, index), 2))) { revert(0, 0) }
            }
            function onlyManagementFrame() {
                onlySelfFrame()
                // EIP-8141 clears transient storage between frames. The nonce stamp survives the frame boundary.
                if and(iszero(sload(2)), iszero(rotatedThisTx())) { revert(0, 0) }
            }
            function frameParam(parameter, index) -> value {
                value := verbatim_2i_1o(hex"b3", index, parameter)
            }
            function txParam(parameter) -> value { value := verbatim_1i_1o(hex"b0", parameter) }
            function sha(start, size) -> result {
                if iszero(staticcall(gas(), 2, start, size, 224, 32)) { revert(0, 0) }
                if iszero(eq(returndatasize(), 32)) { revert(0, 0) }
                result := mload(224)
            }
            function addressArgument(at) -> result {
                result := calldataload(at)
                if shr(160, result) { revert(0, 0) }
            }
            function answer(value) { mstore(0, value) return(0, 32) }
        }
    }
}
