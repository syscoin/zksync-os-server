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
            // The approval key is a second native commitment on this same proxy.
            // Slot 6 packs its rotation, delay, single-key fee ceiling and freeze/consent flags.
            case 0x306d77a9 { answer(sload(5)) } // approvalCommitment()
            case 0x9de0c164 { answer(approvalRotation()) }
            case 0xcde67a71 { answer(delay()) }
            case 0x033be7da { answer(shr(112, and(sload(6), sub(shl(240, 1), 1)))) } // maxSingleFee()
            case 0x031530c8 { answer(sload(7)) } // queuedHash()
            case 0xdb8ce8a4 { answer(sload(8)) } // readyAt()
            case 0x054f7d9c { answer(frozen()) }
            case 0x401ede5b { answer(replacementAt()) } // guardianReplacementAt()
            case 0x2c849e31 { answer(sload(9)) } // recoveryConsent()
            case 0x2ec33363 { answer(needsKey()) } // requiresSpendingKey()
            case 0x7c81d622 { roll(1) } // rotateCommitment(bytes32)
            case 0x8566f537 { roll(2) } // rotateApproval(bytes32)
            case 0x1047b720 { roll(3) } // rotateBoth(bytes32,bytes32)
            case 0x09245a9c { // setGuardianPolicy(address,bool,bytes32,uint64,uint48,uint128)
                onlyManagementFrame()
                if or(iszero(eq(calldatasize(), 196)), sload(2)) { revert(0, 0) }
                // Installation must not authorize any subsequent calls under the previous rules.
                if iszero(eq(add(txParam(10), 1), txParam(9))) { revert(0, 0) }
                let module := addressArgument(4)
                let required := calldataload(36)
                let key := calldataload(68)
                let epoch := calldataload(100)
                let wait := calldataload(132)
                let cap := calldataload(164)
                if or(gt(required, 1), and(required, iszero(module))) { revert(0, 0) }
                if or(shr(48, wait), shr(128, cap)) { revert(0, 0) }
                if iszero(lt(epoch, 0xffffffffffffffff)) { revert(0, 0) }
                if iszero(eq(iszero(key), iszero(cap))) { revert(0, 0) }
                if iszero(key) { if or(epoch, wait) { revert(0, 0) } }
                if eq(key, sload(0)) { revert(0, 0) }
                installModule(module)
                activity(1, txParam(8), wait)
                sstore(5, key)
                sstore(6, or(or(epoch, shl(64, wait)), or(shl(112, cap), shl(241, required))))
                stop()
            }
            case 0xd3f721ea { // queueProtected(bytes32)
                onlyManagementFrame()
                let digest := calldataload(4)
                if or(or(iszero(delay()), iszero(digest)), iszero(eq(calldatasize(), 36))) { revert(0, 0) }
                if pending() { revert(0, 0) }
                sstore(7, digest)
                sstore(8, add(timestamp(), delay()))
                activity(2, digest, sload(8))
                stop()
            }
            case 0x8066b4f7 { // cancelProtected(bytes32)
                onlyManagementFrame()
                // VERIFY matched the queued digest before rotateBoth cleared it.
                if or(iszero(delay()), iszero(eq(calldatasize(), 36))) { revert(0, 0) }
                stop()
            }
            case 0x484cc1d5 { // approveRecovery(bytes32)
                onlyManagementFrame()
                if or(iszero(frozen()), iszero(eq(calldatasize(), 36))) { revert(0, 0) }
                sstore(9, calldataload(4))
                activity(7, calldataload(4), 0)
                stop()
            }
            case 0xebaa94e4 { // decideRecovery(address,uint256,bytes32,uint96,bool)
                onlyManagementFrame()
                if iszero(eq(calldatasize(), 164)) { revert(0, 0) }
                let proposal := calldataload(68)
                let yes := calldataload(132)
                checkDecision(calldataload(4), calldataload(36), proposal, calldataload(100), yes)
                if yes {
                    sstore(9, proposal)
                    activity(7, proposal, 0)
                    stop()
                }
                thaw(0)
                activity(9, proposal, calldataload(36))
                stop()
            }
            case 0xb912f49d { // replaceFrozenGuardian(address,uint256,uint96)
                onlyManagementFrame()
                if iszero(eq(calldatasize(), 100)) { revert(0, 0) }
                let module := calldataload(4)
                checkReplacement(module, calldataload(36), calldataload(68))
                thaw(module)
                activity(1, txParam(8), delay())
                stop()
            }
            case 0x857f5111 { // freeze(bytes32,uint96,uint96)
                onlyModule()
                if iszero(eq(calldatasize(), 100)) { revert(0, 0) }
                // Protect the first recovery window without calling back into a module.
                // Repeated freezes and later votes cannot extend this deadline.
                if iszero(frozen()) {
                    if sload(5) {
                        let period := calldataload(68)
                        if and(gt(period, 1), iszero(shr(49, period))) {
                            if lt(period, delay()) { period := delay() }
                            sstore(1, or(sload(1), shl(160, add(timestamp(), period))))
                        }
                    }
                }
                switch calldataload(36)
                case 0 { if iszero(frozen()) { activity(5, sload(7), 0) } }
                default { activity(6, calldataload(4), calldataload(36)) }
                clearQueue()
                sstore(6, or(sload(6), shl(240, 1)))
                stop()
            }
            case 0xda6d9c3a { // setValidator(address,bytes32)
                onlyManagementFrame()
                if or(or(sload(3), sload(5)), iszero(eq(calldatasize(), 68))) { revert(0, 0) }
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
                if or(or(sload(5), sload(2)), iszero(eq(calldatasize(), 36))) { revert(0, 0) }
                installModule(addressArgument(4))
                activity(1, txParam(8), 0)
                sstore(6, 0)
                stop()
            }
            case 0xf94db39b { // recover(bytes32,uint64,bytes32,uint64,uint256,bytes32)
                onlyModule()
                if or(iszero(frozen()), iszero(eq(calldatasize(), 196))) { revert(0, 0) }
                if iszero(eq(calldataload(132), sload(4))) { revert(0, 0) }
                if needsKey() {
                    if or(iszero(sload(9)), iszero(eq(calldataload(164), sload(9)))) { revert(0, 0) }
                }
                let owner := calldataload(4)
                let epoch := calldataload(36)
                let approval := calldataload(68)
                let second := calldataload(100)
                if or(iszero(lt(epoch, 0xffffffffffffffff)), iszero(lt(second, 0xffffffffffffffff))) { revert(0, 0) }
                requireFresh(owner)
                switch sload(5)
                case 0 {
                    if or(approval, second) { revert(0, 0) }
                    sstore(3, 0)
                    sstore(6, 0)
                }
                default {
                    // A recovery must keep both roles and the active protection policy.
                    requireFresh(approval)
                    if eq(approval, owner) { revert(0, 0) }
                    sstore(5, approval)
                    sstore(6, or(and(sload(6), not(or(shl(240, 1), 0xffffffffffffffff))), second))
                }
                sstore(0, owner)
                sstore(1, or(shl(128, 1), epoch))
                sstore(4, add(sload(4), 1))
                sstore(9, 0)
                activity(8, calldataload(164), 0)
                stop()
            }
            default { revert(0, 0) }

            function shrincsVerifier() -> target { target := 0x0102 }
            function verify() {
                if iszero(eq(txParam(2), address())) { revert(0, 0) }
                let index := txParam(10)
                let scope := frameParam(3, index)
                if iszero(or(eq(scope, 2), eq(scope, 3))) { revert(0, 0) }
                let digest := txParam(8)
                let policy := sload(2)
                switch policy
                case 0 { verifyNative(index, scope, digest) }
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
            function verifyNative(index, scope, digest) {
                if iszero(or(sload(5), frozen())) {
                    let rollIndex := add(index, 1)
                    if eq(scope, 2) {
                        if iszero(and(eq(frameParam(2, rollIndex), 1), eq(frameParam(3, rollIndex), 1))) { revert(0, 0) }
                        rollIndex := add(rollIndex, 1)
                    }
                    verifyKeys(1, rollIndex, digest)
                    leave
                }

                // A single-key exception authorizes exactly one management call.
                // No preceding application or additional payment can share its approval.
                let rollIndex := add(index, 1)
                let app := add(index, 2)
                if or(iszero(eq(scope, 3)), iszero(eq(txParam(9), add(app, 1)))) { revert(0, 0) }
                if or(iszero(eq(frameParam(2, app), 2)), frameParam(3, app)) { revert(0, 0) }
                if iszero(or(eq(index, 1), eq(index, 2))) { revert(0, 0) }
                for { let i := 0 } lt(i, index) { i := add(i, 1) } {
                    if or(iszero(eq(frameParam(2, i), 3)), iszero(eq(frameParam(0, i), shrincsVerifier()))) { revert(0, 0) }
                }
                if selfAction(app, 0xb912f49d, 100) {
                    if or(iszero(eq(index, 2)), txParam(3)) { revert(0, 0) }
                    checkReplacement(frameWord(4, app), frameWord(36, app), frameWord(68, app))
                    verifyKeys(3, rollIndex, digest)
                    leave
                }
                if frozen() {
                    if selfAction(app, 0xebaa94e4, 164) {
                        let yes := frameWord(132, app)
                        checkDecision(frameWord(4, app), frameWord(36, app), frameWord(68, app), frameWord(100, app), yes)
                        if txParam(3) { revert(0, 0) }
                        let roles := decisionRoles(yes, eq(shr(224, frameWord(0, rollIndex)), 0x8566f537))
                        if iszero(eq(index, add(1, eq(roles, 3)))) { revert(0, 0) }
                        if and(yes, iszero(iszero(sload(5)))) { requireSingleFee() }
                        verifyKeys(roles, rollIndex, digest)
                        leave
                    }
                    if or(iszero(needsKey()), iszero(eq(index, 1))) { revert(0, 0) }
                    if iszero(selfAction(app, 0x484cc1d5, 36)) { revert(0, 0) }
                    let proposal := frameWord(4, app)
                    if or(iszero(proposal), iszero(readyForConsent(proposal))) { revert(0, 0) }
                    if sload(9) { if readyForConsent(sload(9)) { revert(0, 0) } }
                    if sload(5) { requireSingleFee() }
                    let second := eq(shr(224, frameWord(0, rollIndex)), 0x8566f537)
                    verifyKeys(add(1, second), rollIndex, digest)
                    leave
                }
                if eq(index, 1) {
                    if or(iszero(delay()), pending()) { revert(0, 0) }
                    if iszero(selfAction(app, 0xd3f721ea, 36)) { revert(0, 0) }
                    if iszero(frameWord(4, app)) { revert(0, 0) }
                    requireSingleFee()
                    verifyKeys(1, rollIndex, digest)
                    leave
                }
                let cancel := selfAction(app, 0x8066b4f7, 36)
                if or(delay(), cancel) {
                    if iszero(pending()) { revert(0, 0) }
                    switch cancel
                    case 1 {
                        if iszero(eq(frameWord(4, app), sload(7))) { revert(0, 0) }
                    }
                    default {
                        // The canonical signing hash includes the chain, sender, nonce,
                        // both rotations, all calls and total fee cap. It excludes witnesses.
                        if or(lt(timestamp(), sload(8)), iszero(eq(sload(7), digest))) { revert(0, 0) }
                    }
                }
                verifyKeys(3, rollIndex, digest)
            }
            function decisionRoles(yes, second) -> roles {
                roles := 1
                if sload(5) {
                    roles := 3
                    if yes { roles := add(1, second) }
                }
            }
            function checkDecision(module, epoch, proposal, opensAt, yes) {
                if or(needsKey(), iszero(frozen())) { revert(0, 0) }
                if or(iszero(eq(module, sload(3))), iszero(eq(epoch, sload(4)))) { revert(0, 0) }
                if or(shr(96, opensAt), gt(yes, 1)) { revert(0, 0) }
                mstore(0, shl(224, 0x16c0c446)) // decisionAllowed(uint256,bytes32,uint96,bool)
                mstore(4, epoch)
                mstore(36, proposal)
                mstore(68, opensAt)
                mstore(100, yes)
                if iszero(staticcall(gas(), module, 0, 132, 0, 32)) { revert(0, 0) }
                if or(iszero(eq(returndatasize(), 32)), iszero(eq(mload(0), 1))) { revert(0, 0) }
            }
            function readyForConsent(proposal) -> ready {
                mstore(0, shl(224, 0x8d34349c))
                mstore(4, proposal)
                if iszero(staticcall(gas(), sload(3), 0, 36, 0, 32)) { revert(0, 0) }
                if iszero(eq(returndatasize(), 32)) { revert(0, 0) }
                ready := eq(mload(0), 1)
            }
            function requireSingleFee() {
                if or(txParam(3), gt(txParam(4), and(shr(112, sload(6)), sub(shl(128, 1), 1)))) { revert(0, 0) }
            }
            function selfAction(index, selector, size) -> yes {
                if and(eq(frameParam(0, index), address()), iszero(frameParam(8, index))) {
                    yes := and(eq(frameParam(4, index), size), eq(shr(224, frameWord(0, index)), selector))
                }
            }
            function frameWord(offset, index) -> result {
                result := verbatim_2i_1o(hex"b1", offset, index)
            }
            function verifyKeys(roles, index, digest) {
                let dual := eq(roles, 3)
                if iszero(eq(calldatasize(), add(112, mul(dual, 112)))) { revert(0, 0) }
                let selector := 0x7c81d622
                if eq(roles, 2) { selector := 0x8566f537 }
                if dual { selector := 0x1047b720 }
                if iszero(selfAction(index, selector, add(36, mul(dual, 32)))) { revert(0, 0) }
                if or(iszero(eq(frameParam(2, index), 2)), frameParam(3, index)) { revert(0, 0) }
                let count := add(1, dual)
                if or(lt(frameParam(1, index), mul(count, 64000)), lt(frameParam(9, index), mul(count, 100000))) {
                    revert(0, 0)
                }
                let first := 0
                if and(roles, 1) { first := verifyOpening(0, sload(0), rotation(), digest) }
                if and(roles, 2) {
                    let second := verifyOpening(mul(112, dual), sload(5), approvalRotation(), digest)
                    if eq(first, second) { revert(0, 0) }
                }
                for { let i := 0 } lt(i, count) { i := add(i, 1) } {
                    let next := calldataload(add(80, mul(i, 112)))
                    requireFresh(next)
                    if iszero(eq(frameWord(add(4, mul(i, 32)), index), next)) { revert(0, 0) }
                }
                if and(dual, eq(calldataload(80), calldataload(192))) { revert(0, 0) }
            }
            function verifyOpening(offset, commitment, epoch, digest) -> key {
                // VERIFY cannot inspect a PROOF witness. Bind the reopened key
                // to its enrolled role and the native claim for this exact envelope.
                if or(iszero(commitment), eq(epoch, 0xffffffffffffffff)) { revert(0, 0) }
                let tag := 0x30febc9a5fe28cb3b3fd2d8082212d141a5c3392d3de2d239ebcc1e619d5c3f1
                mstore(0, tag)
                mstore(32, tag)
                mstore(64, chainid())
                mstore(96, shl(192, epoch))
                calldatacopy(104, offset, 80)
                if iszero(eq(sha(0, 184), commitment)) { revert(0, 0) }
                key := sha(136, 48)
                if iszero(verbatim_3i_1o(hex"b4", shrincsVerifier(), key, digest)) { revert(0, 0) }
            }
            function replacementAt() -> result { result := shr(160, sload(1)) }
            function checkReplacement(module, epoch, deadline) {
                if or(iszero(frozen()), iszero(sload(5))) { revert(0, 0) }
                if or(iszero(deadline), lt(timestamp(), deadline)) { revert(0, 0) }
                if or(iszero(eq(deadline, replacementAt())), iszero(eq(epoch, sload(4)))) { revert(0, 0) }
                if or(shr(160, module), or(iszero(module), eq(module, sload(3)))) { revert(0, 0) }
                // The official module embeds account, threshold, delay and window
                // in its runtime. The wallet also checks the new guardian's CREATE2 binding.
                if iszero(eq(extcodehash(module), extcodehash(sload(3)))) { revert(0, 0) }
            }
            function thaw(module) {
                installModule(module)
                sstore(1, and(sload(1), sub(shl(160, 1), 1)))
                sstore(6, and(sload(6), not(shl(240, 1))))
            }
            function installModule(module) {
                if and(iszero(iszero(module)), or(iszero(extcodesize(module)), eq(module, address()))) {
                    revert(0, 0)
                }
                // Reinstalling the same module also invalidates outstanding proposals.
                sstore(3, module)
                sstore(4, add(sload(4), 1))
                clearQueue()
                sstore(9, 0)
            }
            function onlyModule() {
                if or(iszero(sload(3)), iszero(eq(caller(), sload(3)))) { revert(0, 0) }
            }
            function approvalRotation() -> result { result := and(sload(6), 0xffffffffffffffff) }
            function delay() -> result { result := and(shr(64, sload(6)), 0xffffffffffff) }
            function frozen() -> result { result := and(shr(240, sload(6)), 1) }
            function needsKey() -> result { result := and(shr(241, sload(6)), 1) }
            function pending() -> result {
                result := and(iszero(iszero(sload(7))), lt(timestamp(), add(sload(8), 604800)))
            }
            // One topic at the proxy lets monitors scan the chain once. Request is the
            // signing digest or recovery proposal. Detail is the delay or earliest time.
            function activity(kind, request, detail) {
                mstore(0, detail)
                log3(0, 32, 0x23ee1e819117f96581d1919c1e508bd1ad5df4e8cc728a68aef5b5b9133d72d2, kind, request)
            }
            function clearQueue() {
                if sload(7) {
                    sstore(7, 0)
                    sstore(8, 0)
                }
            }
            function requireFresh(next) {
                if or(iszero(next), or(eq(next, sload(0)), eq(next, sload(5)))) { revert(0, 0) }
            }
            function roll(roles) {
                onlySelfFrame()
                if or(sload(2), rotatedThisTx()) { revert(0, 0) }
                if iszero(eq(calldatasize(), add(36, mul(eq(roles, 3), 32)))) { revert(0, 0) }
                let epoch := rotation()
                if and(roles, 1) {
                    if eq(epoch, 0xffffffffffffffff) { revert(0, 0) }
                    requireFresh(calldataload(4))
                    sstore(0, calldataload(4))
                    epoch := add(epoch, 1)
                }
                if and(roles, 2) {
                    let second := calldataload(sub(calldatasize(), 32))
                    if or(iszero(sload(5)), eq(approvalRotation(), 0xffffffffffffffff)) { revert(0, 0) }
                    requireFresh(second)
                    sstore(5, second)
                    sstore(6, add(sload(6), 1))
                }
                // Keep the deployment marker and frozen deadline through a consent
                // rotation or a reverted management frame.
                let upper := and(sload(1), not(sub(shl(128, 1), 1)))
                sstore(1, or(upper, or(shl(64, add(txParam(1), 1)), epoch)))
                if eq(roles, 3) {
                    // Authorization survives application failure. An approval log is
                    // evidence of two valid signatures, not of a successful payment.
                    switch selfAction(add(txParam(10), 1), 0x8066b4f7, 36)
                    case 1 { activity(4, sload(7), 0) }
                    default {
                        if iszero(selfAction(add(txParam(10), 1), 0xebaa94e4, 164)) { activity(3, txParam(8), 0) }
                    }
                    clearQueue()
                }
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
