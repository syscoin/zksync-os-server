// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {RecoveryFixture} from "./PaliFrameRecovery.t.sol";
import {PaliFrameRecovery} from "../src/pali/PaliFrameRecovery.sol";

contract PaliFrameRecoveryTestTimeout is RecoveryFixture {
    function complete(bool dual) private {
        start(dual, false, 1);
        if (dual) queue();
        vm.deal(address(this), 2 ether);
        (bool funded,) = address(account).call{value: 2 ether}("");
        require(funded);
        bytes32 id = vote(ALICE, SALT);
        uint96 ready = T + (dual ? S : 0) + R;
        require(policy.decisionAllowed(1, id, ready, false));
        vm.warp(ready - 1);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        policy.execute(id);
        vm.warp(ready);
        require(!policy.decisionAllowed(1, id, ready, true));
        checkState(1, id, ready);
        expectActivity(8, id, 0);
        policy.execute(id);
        require(account.ownerCommitment() == NEXT && account.ownerRotation() == 7);
        require(account.approvalCommitment() == nextApproval && account.approvalRotation() == nextIndex);
        require(account.recoveryEpoch() == 2 && account.validator() == address(0));
        require(account.queuedHash() == 0 && account.readyAt() == 0 && address(account).balance == 2 ether);
        require(account.recoveryModule() == (dual ? address(policy) : address(0)));
        require(!account.frozen() && account.freezeUntil() == 0);
        if (dual) require(account.protectionDelay() == S && account.maxSingleFee() == 1 ether);
        checkState(dual ? 2 : 0, 0, 0);
        require(!policy.decisionAllowed(1, id, ready, false));
        vm.expectRevert(
            dual ? PaliFrameRecovery.OutsideRecoveryWindow.selector : PaliFrameRecovery.InactivePolicy.selector
        );
        policy.execute(id);
    }

    function testOptionalRegularRecoversAtReadyAndRemovesModule() public {
        complete(false);
    }

    function testOptionalProtectedRecoversAtReadyAndKeepsPolicy() public {
        complete(true);
    }

    function testEveryRecoveryInputBindsExecution() public {
        start(true, false, 1);
        vote(ALICE, SALT);
        vm.warp(T + S + R);
        rejectId(policy.proposalId(INITIAL, 7, SECOND, 5, 1, SALT));
        rejectId(policy.proposalId(NEXT, 8, SECOND, 5, 1, SALT));
        rejectId(policy.proposalId(NEXT, 7, APPROVAL, 5, 1, SALT));
        rejectId(policy.proposalId(NEXT, 7, SECOND, 6, 1, SALT));
        rejectId(policy.proposalId(NEXT, 7, SECOND, 5, 2, SALT));
        rejectId(policy.proposalId(NEXT, 7, SECOND, 5, 1, 0));
    }

    function rejectId(bytes32 id) private {
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        policy.execute(id);
    }

    function requiredConsent(bool dual) private {
        start(dual, true, 1);
        if (dual) queue();
        bytes32 id = vote(ALICE, SALT);
        uint96 ready = T + (dual ? S : 0) + R;
        checkState(1, id, ready);
        require(!account.frozen() && policy.decisionAllowed(1, id, ready, false));
        vm.warp(ready - 1);
        require(!policy.decisionAllowed(1, id, ready, true));
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        vm.prank(address(account));
        policy.execute(id);

        vm.warp(ready);
        require(policy.decisionAllowed(1, id, ready, true));
        require(!policy.decisionAllowed(2, id, ready, true) && !policy.decisionAllowed(1, SALT, ready, true));
        require(!policy.decisionAllowed(1, id, ready - 1, true) && !policy.decisionAllowed(1, id, ready + 1, false));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        policy.execute(id);
        vm.expectRevert();
        account.decideRecovery(address(policy), 1, id, ready, true);

        // The module reaches the exact callback, but the account requires a live SENDER
        // decision in the same call. EELS covers the successful authenticated transaction.
        vm.expectCall(address(account), abi.encodeCall(account.recover, (NEXT, 7, nextApproval, nextIndex, 1, id)));
        vm.expectRevert();
        vm.prank(address(account));
        policy.execute(id);
        require(account.ownerCommitment() == INITIAL && account.recoveryEpoch() == 1);
        if (dual) require(account.approvalCommitment() == APPROVAL && account.queuedHash() == PAYMENT);

        vm.warp(ready + W - 1);
        require(policy.decisionAllowed(1, id, ready, true));
        vm.warp(ready + W);
        require(!policy.decisionAllowed(1, id, ready, true) && policy.decisionAllowed(1, id, ready, false));
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        vm.prank(address(account));
        policy.execute(id);
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        policy.execute(id);
    }

    function testRequiredRegularConsentOnlyDuringExecutionWindow() public {
        requiredConsent(false);
    }

    function testRequiredProtectedConsentOnlyDuringExecutionWindow() public {
        requiredConsent(true);
    }

    function testFuzzDecisionBoundaries(uint48 spend, uint48 recovery, uint48 lifetime, uint48 prior, bool atExpiry)
        public
    {
        if (recovery == 0) recovery = 1;
        if (lifetime == 0) lifetime = 1;
        install(true, false, 1, spend, recovery, lifetime);
        freeze(ALICE, 1);
        vm.warp(T + prior);
        bytes32 id = vote(ALICE, SALT);
        uint96 ready = T + prior + spend + recovery;
        checkState(1, id, ready);
        require(policy.decisionAllowed(1, id, ready, false));
        vm.warp(ready - 1);
        rejectId(id);
        vm.warp(ready);
        require(!policy.decisionAllowed(1, id, ready, true));
        if (atExpiry) {
            vm.warp(ready + lifetime);
            rejectId(id);
            require(policy.decisionAllowed(1, id, ready, false));
        } else {
            uint96 last = ready + lifetime - 1;
            vm.warp(last);
            policy.execute(id);
            require(account.recoveryEpoch() == 2 && !account.frozen());
            require(account.freezeUntil() == (last < T + 7 days ? last : T + 7 days));
        }
    }
}

contract PaliFrameRecoveryTestEmergency is RecoveryFixture {
    function testRegularCannotFreezeWithOrWithoutRequiredKey() public {
        start(false, false, 1);
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        freeze(ALICE, 1);
        put(6, bytes32(uint256(1) << 241));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        freeze(ALICE, 1);
        require(!account.frozen() && account.freezeUntil() == 0);
    }

    function testIndependentFreezeQuorumClearsOnlyAtThreshold() public {
        start(true, false, 2);
        queue();
        freeze(ALICE, 1);
        vm.expectRevert(PaliFrameRecovery.AlreadyVoted.selector);
        freeze(ALICE, 1);
        require(account.freezeUntil() == 0 && account.queuedHash() == PAYMENT);
        vm.warp(T + 9);
        uint96 until = T + 9 + 7 days;
        expectActivity(5, PAYMENT, until);
        freeze(BOB, 1);
        require(account.frozen() && account.freezeUntil() == until);
        require(account.queuedHash() == 0 && account.readyAt() == 0);
        checkState(1, 0, 0);
        require(!policy.decisionAllowed(1, 0, until, true) && policy.decisionAllowed(1, 0, until, false));
        require(!policy.decisionAllowed(1, 0, until - 1, false));
        vm.warp(until - 1);
        require(account.frozen() && policy.decisionAllowed(1, 0, until, false));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        freeze(ALICE, 1);
        vm.warp(until);
        require(!account.frozen() && account.freezeUntil() == until);
        require(!policy.decisionAllowed(1, 0, until, false));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        freeze(ALICE, 1);
    }

    function testFreezePreservesProposalAndIndependentDeadline() public {
        start(true, true, 1);
        bytes32 id = vote(ALICE, SALT);
        uint96 ready = T + S + R;
        vm.warp(ready - 1);
        freeze(ALICE, 1);
        checkState(1, id, ready);
        require(!policy.decisionAllowed(1, 0, account.freezeUntil(), false));
        require(policy.decisionAllowed(1, id, ready, false));
        vm.warp(ready);
        require(policy.decisionAllowed(1, id, ready, true));
        vm.warp(ready + W);
        require(account.frozen() && !policy.decisionAllowed(1, id, ready, true));
        require(policy.decisionAllowed(1, id, ready, false));
        require(!policy.decisionAllowed(1, 0, account.freezeUntil(), false));
    }

    function testFreezeEndsDuringRequiredReplacementWindow() public {
        install(true, true, 1, 1 days, 1 days, 2 days);
        freeze(ALICE, 1);
        vote(ALICE, SALT);
        vm.warp(T + 4 days);
        bytes32 id = vote(ALICE, 0);
        uint96 ready = T + 6 days;
        vm.warp(T + 7 days - 1);
        require(account.frozen() && policy.decisionAllowed(1, id, ready, true));
        vm.warp(T + 7 days);
        require(!account.frozen() && account.freezeUntil() == T + 7 days);
        checkState(1, id, ready);
        require(account.requiresSpendingKey() && policy.decisionAllowed(1, id, ready, true));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        freeze(ALICE, 1);
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        policy.execute(id);
    }

    function testThawDoesNotOpenGuardianOnlyExecutionEarly() public {
        install(true, false, 1, 5 days, 3 days, 2 days);
        freeze(ALICE, 1);
        bytes32 id = vote(ALICE, SALT);
        vm.warp(T + 7 days);
        require(!account.frozen() && account.freezeUntil() == T + 7 days);
        checkState(1, id, T + 8 days);
        vm.warp(T + 8 days - 1);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        policy.execute(id);
        vm.warp(T + 8 days);
        policy.execute(id);
        require(account.ownerCommitment() == NEXT && account.approvalCommitment() == SECOND);
    }

    function testSuccessfulRecoveryEndsFreezeWithoutRearmingIt() public {
        start(true, false, 1);
        freeze(ALICE, 1);
        vm.warp(T + 100);
        bytes32 id = vote(ALICE, SALT);
        checkState(1, id, T + 100 + S + R);
        require(account.freezeUntil() == T + 7 days);
        vm.warp(T + 100 + S + R);
        policy.execute(id);
        require(account.freezeUntil() == T + 100 + S + R && !account.frozen());
        checkState(2, 0, 0);
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        freeze(ALICE, 2);
    }

    function testExpiredFreezeRequiresExplicitReinstall() public {
        start(true, true, 1);
        freeze(ALICE, 1);
        uint96 until = account.freezeUntil();
        vm.expectRevert();
        account.replaceFrozenGuardian(address(policy), 1, until);
        vm.warp(until);
        require(!account.frozen() && account.freezeUntil() != 0);
        vm.expectRevert();
        account.setGuardianPolicy(address(policy), true, APPROVAL, 3, S, 1 ether);
        bytes32 old = vote(ALICE, SALT);
        require(account.freezeUntil() == until && !account.frozen());
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        freeze(ALICE, 1);

        // Seed the result of an explicit dual-signed policy reinstall. Frame
        // authentication and queue ordering are exercised in the native suite.
        put(1, bytes32(uint256(vm.load(address(account), bytes32(uint256(1)))) & type(uint160).max));
        put(4, bytes32(uint256(2)));
        checkState(2, 0, 0);
        require(!policy.decisionAllowed(1, old, until + S + R, false));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        freeze(ALICE, 1);
        freeze(ALICE, 2);
        require(account.frozen() && account.freezeUntil() == until + 7 days);
    }
}

contract PaliFrameRecoveryTestReadback is RecoveryFixture {
    function switchMode(bool fromRequired) private {
        start(true, fromRequired, 1);
        bytes32 prior = vote(ALICE, SALT);
        vm.warp(T + S + R);
        // Installing the same module again in the other mode advances the account epoch.
        put(4, bytes32(uint256(2)));
        put(6, vm.load(address(account), bytes32(uint256(6))) ^ bytes32(uint256(1) << 241));
        checkState(2, 0, 0);
        require(!policy.decisionAllowed(1, prior, T + S + R, fromRequired));
        require(!policy.decisionAllowed(2, prior, T + S + R, false));
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        vm.prank(address(account));
        policy.execute(prior);

        vm.prank(ALICE);
        policy.vote(NEXT, 7, SECOND, 5, 2, SALT);
        bytes32 current = policy.proposalId(NEXT, 7, SECOND, 5, 2, SALT);
        uint96 ready = T + 2 * (S + R);
        checkState(2, current, ready);
        vm.warp(ready);
        require(policy.decisionAllowed(2, current, ready, true) == !fromRequired);
        if (fromRequired) {
            policy.execute(current);
            require(account.recoveryEpoch() == 3 && !account.requiresSpendingKey());
        } else {
            vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
            policy.execute(current);
        }
    }

    function testRequiredToOptionalStartsFresh() public {
        switchMode(true);
    }

    function testOptionalToRequiredStartsFresh() public {
        switchMode(false);
    }

    function testTwoRecoveriesDoNotCarryPartialFreezeVotes() public {
        start(true, false, 2);
        freeze(ALICE, 1);
        vote(ALICE, SALT);
        bytes32 first = vote(BOB, SALT);
        vm.warp(T + S + R);
        policy.execute(first);
        freeze(BOB, 2);
        require(account.freezeUntil() == 0);
        bytes32 owner = keccak256("third owner");
        bytes32 approver = keccak256("third approver");
        vm.prank(ALICE);
        policy.vote(owner, 9, approver, 8, 2, SALT);
        vm.prank(BOB);
        policy.vote(owner, 9, approver, 8, 2, SALT);
        (uint256 epoch, bytes32 current, uint96 ready,) = policy.recoveryState();
        require(epoch == 2 && ready == T + 2 * (S + R));
        checkState(epoch, current, ready);
        vm.warp(ready);
        policy.execute(current);
        require(account.ownerCommitment() == owner && account.approvalCommitment() == approver);
        require(account.ownerRotation() == 9 && account.approvalRotation() == 8);
        checkState(3, 0, 0);
    }

    function testProtectedZeroSpendDelayStillWaitsForRecovery() public {
        install(true, true, 1, 0, R, W);
        bytes32 id = vote(ALICE, SALT);
        checkState(1, id, T + R);
        require(!policy.decisionAllowed(1, id, T + R, true));
        vm.warp(T + R);
        require(policy.decisionAllowed(1, id, T + R, true));
    }

    function testZeroProposalOnlyAppliesToLiveFreeze() public {
        start(true, true, 1);
        require(!policy.decisionAllowed(1, 0, 0, false));
        freeze(ALICE, 1);
        uint96 until = account.freezeUntil();
        require(policy.decisionAllowed(1, 0, until, false));
        require(!policy.decisionAllowed(1, 0, until, true));
        vm.warp(until);
        require(!policy.decisionAllowed(1, 0, until, false));
        bytes32 id = vote(ALICE, SALT);
        checkState(1, id, until + S + R);
        require(account.freezeUntil() == until && !account.frozen());
    }
}
