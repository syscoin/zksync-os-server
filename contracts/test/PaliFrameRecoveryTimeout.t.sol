// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;
import {Vm, IFrameAccount} from "./PaliFrameRecovery.t.sol";
import {PaliFrameRecovery} from "../src/pali/PaliFrameRecovery.sol";

interface ITimedProxy is IFrameAccount {
    function protectionDelay() external view returns (uint48);
    function queuedHash() external view returns (bytes32);
    function maxSingleFee() external view returns (uint128);
    function decideRecovery(address module, uint256 epoch, bytes32 proposal, uint96 opensAt, bool approve) external;
}

abstract contract TimeoutFixture {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint96 internal constant T = 100;
    uint48 internal constant S = 20;
    uint48 internal constant R = 10;
    uint48 internal constant W = 5;
    address internal constant G = address(0x711);
    bytes32 internal constant NEXT = keccak256("new owner");
    bytes32 internal constant SECOND = keccak256("new approver");
    bytes32 internal constant SALT = keccak256("salt");
    bytes32 internal second;
    PaliFrameRecovery internal policy;
    ITimedProxy internal account;

    function deploy(bytes memory init) private returns (address result) {
        assembly ("memory-safe") { result := create(0, add(init, 32), mload(init)) }
        require(result.code.length > 0);
    }

    function put(uint256 slot, bytes32 value) internal {
        vm.store(address(account), bytes32(slot), value);
    }

    function install(uint256 count, uint48 recovery, uint48 expiry) internal {
        address[] memory guardians = new address[](count);
        guardians[0] = G;
        if (count == 2) guardians[1] = address(0x712);
        policy = new PaliFrameRecovery(address(account), guardians, count, recovery, expiry);
        put(3, bytes32(uint256(uint160(address(policy)))));
    }

    function start(bool dual, uint48 spend) internal {
        vm.warp(T);
        address impl = deploy(vm.envBytes("FRAME_IMPLEMENTATION_INIT"));
        account = ITimedProxy(
            deploy(bytes.concat(vm.envBytes("FRAME_PROXY_INIT"), abi.encode(impl, impl.codehash, keccak256("owner"))))
        );
        // Foundry lacks native Frames. Seed enrollment and a queued call on the proxy.
        install(1, R, W);
        put(4, bytes32(uint256(1)));
        if (dual) {
            put(5, keccak256("approval"));
            put(6, bytes32((uint256(spend) << 64) | (uint256(1 ether) << 112)));
            second = SECOND;
        }
        put(7, SALT);
        put(8, bytes32(uint256(T + 3)));
        vm.deal(address(account), 7 ether);
    }

    function freeze() internal {
        vm.prank(G);
        policy.freeze();
    }

    function vote() internal returns (bytes32) {
        vm.prank(G);
        policy.vote(NEXT, 7, second, second == 0 ? 0 : 5, 1, SALT);
        return policy.proposalId(NEXT, 7, second, second == 0 ? 0 : 5, 1, SALT);
    }

    function execute() internal {
        policy.execute(NEXT, 7, second, second == 0 ? 0 : 5, 1, SALT);
    }

    function checkDual() internal view {
        require(account.recoveryEpoch() == 2 && !account.frozen() && account.recoveryConsent() == 0);
        require(account.protectionDelay() == S && account.maxSingleFee() == 1 ether);
        require(account.queuedHash() == 0 && address(account).balance == 7 ether);
        require(account.guardianReplacementAt() == 0);
        require(account.recoveryModule() == address(policy));
        require(account.ownerCommitment() == NEXT && account.approvalCommitment() == SECOND);
        require(account.ownerRotation() == 7 && account.approvalRotation() == 5);
    }
}

contract PaliFrameRecoveryTestTimeout is TimeoutFixture {
    function testSoleGuardianAndExactClockReadout() public {
        start(true, S);
        require(policy.singleGuardian() == G && policy.threshold() == 1);
        vm.expectRevert(PaliFrameRecovery.NotGuardian.selector);
        policy.freeze();
        vm.expectRevert(PaliFrameRecovery.NotGuardian.selector);
        policy.vote(NEXT, 7, SECOND, 5, 1, SALT);
        bytes32 id = vote();
        (uint256 e, bytes32 name, uint96 retire, uint96 approve, uint96 ready, uint96 expiry) = policy.recoveryState();
        require(e == 1 && name == id && retire == T + S && approve == T + S && ready == T + S + R);
        require(expiry == T + S + R + W && account.frozen() && account.queuedHash() == 0);
        (, uint256 storedReady) = policy.status(id);
        require(storedReady == ready && account.guardianReplacementAt() == 0);
        vm.expectRevert();
        account.decideRecovery(address(policy), e, name, approve, true);
    }

    function testSingleLostOwnerFallback() public {
        start(false, 0);
        bytes32 id = vote();
        require(policy.decisionAllowed(1, id, T, true) && policy.decisionAllowed(1, id, T, false));
        vm.warp(T + R - 1);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        execute();
        vm.warp(T + R);
        require(!policy.decisionAllowed(1, id, T, true));
        execute();
        require(account.ownerCommitment() == NEXT && account.recoveryModule() == address(0));
        require(account.recoveryEpoch() == 2 && !account.frozen() && address(account).balance == 7 ether);
        require(!policy.decisionAllowed(1, id, T, false));
    }

    function testBothKeysLostAndNextEpoch() public {
        start(true, S);
        bytes32 id = vote();
        vm.warp(T + S - 1);
        require(!policy.readyForConsent(id));
        require(!policy.decisionAllowed(1, id, T + S, true) && !policy.decisionAllowed(1, id, T + S, false));
        freeze();
        vm.warp(T + S);
        require(policy.readyForConsent(id) && policy.decisionAllowed(1, id, T + S, true));
        require(!policy.decisionAllowed(1, id, T, true) && !policy.decisionAllowed(2, id, T + S, true));
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        vm.prank(G);
        policy.vote(NEXT, 7, SECOND, 5, 1, 0);
        vm.warp(T + S + R - 1);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        execute();
        vm.warp(T + S + R);
        require(!policy.readyForConsent(id));
        require(!policy.decisionAllowed(1, id, T + S, true) && policy.decisionAllowed(1, id, T + S, false));
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        policy.execute(NEXT, 7, SECOND, 5, 1, 0);
        execute();
        checkDual();
        require(!policy.decisionAllowed(1, id, T + S, false));
        vm.prank(G);
        policy.vote(keccak256("next"), 9, keccak256("other"), 8, 2, SALT);
        (uint256 epoch, bytes32 name, uint96 retire,, uint96 ready,) = policy.recoveryState();
        require(epoch == 2 && name != id && retire == T + S + R + S && ready == retire + R);
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        execute();
        vm.warp(ready);
        policy.execute(keccak256("next"), 9, keccak256("other"), 8, 2, SALT);
        require(account.recoveryEpoch() == 3 && account.recoveryModule() == address(policy));
    }

    function testEmergencyThenMuchLaterProposal() public {
        start(true, S);
        freeze();
        vm.warp(T + S);
        freeze();
        require(policy.decisionAllowed(1, 0, T + S, false) && !policy.decisionAllowed(1, 0, T + S, true));
        vm.warp(T + 100);
        bytes32 id = vote();
        (,, uint96 retire, uint96 approve, uint96 ready,) = policy.recoveryState();
        require(retire == T + S && approve == T + 100 + S && ready == approve + R);
        require(!policy.decisionAllowed(1, 0, retire, false) && policy.decisionAllowed(1, id, retire, false));
        require(!policy.decisionAllowed(1, id, approve, true));
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        execute();
        vm.warp(ready + W - 1);
        execute();
        checkDual();
    }

    function testExpiredFrozenAndReplacementMustUseNewSalt() public {
        start(true, S);
        bytes32 id = vote();
        vm.warp(T + S + R + W);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        execute();
        require(account.frozen() && policy.decisionAllowed(1, id, T + S, false));
        vm.expectRevert(PaliFrameRecovery.AlreadyVoted.selector);
        vote();
        vm.prank(G);
        policy.vote(NEXT, 7, SECOND, 5, 1, 0);
        (, bytes32 current, uint96 retire, uint96 approve,,) = policy.recoveryState();
        require(current != id && retire == T + S && approve == T + S + R + W + S);
        require(!policy.decisionAllowed(1, id, T + S, false) && policy.decisionAllowed(1, current, T + S, false));
    }
}

contract PaliFrameRecoveryTestReadback is TimeoutFixture {
    function current(uint256 epoch) private view returns (bytes32) {
        (bytes32 o, uint64 i, bytes32 a, uint64 j, bytes32 salt) = policy.currentRequest();
        if (o == 0) {
            require(i == 0 && a == 0 && j == 0 && salt == 0);
            return 0;
        }
        return policy.proposalId(o, i, a, j, epoch, salt);
    }

    function checkIdle(uint256 e) private view {
        (uint256 epoch, bytes32 id, uint96 retire, uint96 approve, uint96 ready, uint96 expiry) = policy.recoveryState();
        require(epoch == e && id == 0 && retire == 0 && approve == 0 && ready == 0 && expiry == 0);
        require(current(e) == 0);
    }

    // Reconstruction uses only the account and its module, with no captured
    // event, vote arguments, or earlier wallet state.
    function restoreAndExecute(ITimedProxy a) private {
        PaliFrameRecovery m = PaliFrameRecovery(a.recoveryModule());
        require(address(m.account()) == address(a) && a.frozen());
        (uint256 epoch, bytes32 id,,,,) = m.recoveryState();
        require(epoch == a.recoveryEpoch());
        (bytes32 owner, uint64 i, bytes32 approval, uint64 j, bytes32 salt) = m.currentRequest();
        require(m.proposalId(owner, i, approval, j, epoch, salt) == id && id != 0);
        m.execute(owner, i, approval, j, epoch, salt);
    }

    function testRestoreFromFreshChainReadsAndClearAfterNextEpoch() public {
        start(true, S);
        checkIdle(1);
        freeze();
        require(current(1) == 0);
        vm.warp(T + 3);
        bytes32 id = vote();
        require(current(1) == id);
        vm.warp(T + 3 + S + R);
        restoreAndExecute(account);
        checkDual();
        checkIdle(2);
        freeze();
        require(current(2) == 0);
        (uint256 epoch, bytes32 name, uint96 retire, uint96 approve, uint96 ready, uint96 expiry) =
            policy.recoveryState();
        require(epoch == 2 && name == 0 && retire == block.timestamp + S && approve == 0 && ready == 0 && expiry == 0);
        require(!policy.decisionAllowed(1, id, T + S, false));
    }

    function testRetiredSingleModuleReturnsNoStaleRequest() public {
        start(false, 0);
        vote();
        vm.warp(T + R);
        restoreAndExecute(account);
        require(account.recoveryModule() == address(0) && account.recoveryEpoch() == 2);
        checkIdle(0);
    }

    function testRequiredLatestReadDoesNotRevokeEarlierExactConsent() public {
        start(true, S);
        put(6, bytes32((uint256(S) << 64) | (uint256(1 ether) << 112) | (uint256(1) << 241)));
        bytes32 id = vote();
        require(account.requiresSpendingKey() && policy.readyForConsent(id));
        put(9, id);
        vm.prank(G);
        policy.vote(NEXT, 7, SECOND, 5, 1, 0);
        (uint256 e, bytes32 latest, uint96 retire, uint96 approve, uint96 fallbackAt, uint96 expiry) =
            policy.recoveryState();
        require(e == 1 && latest != id && latest == current(e));
        require(retire == 0 && approve == 0 && fallbackAt == 0 && expiry == T + R + W);
        require(!policy.decisionAllowed(1, latest, 0, false) && !policy.decisionAllowed(1, latest, 0, true));
        require(account.guardianReplacementAt() == T + S);
        vm.warp(T + R - 1);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        execute();
        vm.warp(T + R);
        vm.expectRevert();
        policy.execute(NEXT, 7, SECOND, 5, 1, 0);
        execute();
        checkDual();
        require(account.requiresSpendingKey());
    }

    function testTimeoutThresholdStartsAtFinalVoteAndNeverOverwritesLiveRequest() public {
        start(true, S);
        install(2, R, W);
        bytes32 id = vote();
        require(!account.frozen());
        checkIdle(1);
        vm.warp(T + 7);
        vm.prank(address(0x712));
        policy.vote(NEXT, 7, SECOND, 5, 1, SALT);
        require(account.frozen() && current(1) == id);
        (,, uint96 retire, uint96 approve, uint96 ready, uint96 expiry) = policy.recoveryState();
        require(retire == T + 7 + S && approve == retire && ready == approve + R && expiry == ready + W);
        vm.prank(G);
        policy.vote(NEXT, 7, SECOND, 5, 1, 0);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        vm.prank(address(0x712));
        policy.vote(NEXT, 7, SECOND, 5, 1, 0);
        require(current(1) == id);
        vm.warp(expiry);
        vm.prank(address(0x712));
        policy.vote(NEXT, 7, SECOND, 5, 1, 0);
        (, bytes32 next, uint96 same, uint96 later,,) = policy.recoveryState();
        require(current(1) == next && next != id && same == retire && later == expiry + S);
    }
}

contract PaliFrameRecoveryTestEdge is TimeoutFixture {
    function setMode(uint256 epoch, bool required) private {
        // Model reinstalling the same module after a completed retirement.
        put(4, bytes32(epoch));
        put(6, bytes32((uint256(S) << 64) | (uint256(1 ether) << 112) | (required ? uint256(1) << 241 : 0)));
        put(9, 0);
    }

    function testTimeoutToRequiredCannotUsePreviousVote() public {
        start(true, S);
        bytes32 old = vote();
        vm.warp(T + S);
        require(policy.readyForConsent(old));
        setMode(3, true);
        freeze();
        require(!policy.readyForConsent(old) && !policy.decisionAllowed(1, old, T + S, true));
        vm.prank(G);
        policy.vote(NEXT, 7, SECOND, 5, 3, SALT);
        bytes32 nowId = policy.proposalId(NEXT, 7, SECOND, 5, 3, SALT);
        require(policy.readyForConsent(nowId) && !policy.readyForConsent(old));
        put(9, old);
        vm.warp(T + S + R);
        vm.expectRevert();
        policy.execute(NEXT, 7, SECOND, 5, 3, SALT);
        put(9, nowId);
        policy.execute(NEXT, 7, SECOND, 5, 3, SALT);
        require(account.recoveryEpoch() == 4 && account.requiresSpendingKey());
    }

    function testRequiredToTimeoutCannotReopenStaleConsent() public {
        start(true, S);
        setMode(1, true);
        bytes32 old = vote();
        require(policy.readyForConsent(old));
        setMode(3, false);
        freeze();
        require(!policy.readyForConsent(old));
        vm.prank(G);
        policy.vote(NEXT, 7, SECOND, 5, 3, SALT);
        (uint256 epoch, bytes32 nowId,, uint96 approve,,) = policy.recoveryState();
        require(epoch == 3 && nowId != old && approve == T + S);
        vm.warp(approve);
        require(policy.readyForConsent(nowId) && !policy.readyForConsent(old));
        require(!policy.decisionAllowed(3, old, approve, true));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        execute();
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        policy.execute(NEXT, 7, SECOND, 5, 3, SALT);
        vm.warp(T + S + R);
        policy.execute(NEXT, 7, SECOND, 5, 3, SALT);
        require(account.recoveryEpoch() == 4 && !account.requiresSpendingKey());
    }

    function testSingleGuardianRepeatCannotChangeThresholdStatus() public {
        start(true, S);
        bytes32 id = vote();
        vm.expectRevert(PaliFrameRecovery.AlreadyVoted.selector);
        vote();
        (uint256 count, uint256 at) = policy.status(id);
        require(count == 1 && at == T + S + R);
        vm.warp(T + S + R + W);
        vm.expectRevert(PaliFrameRecovery.AlreadyVoted.selector);
        vote();
        require(policy.decisionAllowed(1, id, T + S, false));
    }

    function testPartialMultiGuardianCannotReuseMember() public {
        start(true, S);
        install(2, R, W);
        bytes32 id = vote();
        vm.expectRevert(PaliFrameRecovery.AlreadyVoted.selector);
        vote();
        (uint256 beforeCount, uint256 zero) = policy.status(id);
        require(!account.frozen() && beforeCount == 1 && zero == 0);
        vm.prank(address(0x712));
        policy.vote(NEXT, 7, SECOND, 5, 1, SALT);
        (uint256 finalCount, uint256 ready) = policy.status(id);
        require(account.frozen() && finalCount == 2 && ready == T + S + R);
    }

    function testFuzzDecisionBoundaries(uint48 spend, uint48 recovery, uint48 lifetime, uint48 prior, bool atExpiry)
        public
    {
        if (recovery == 0) recovery = 1;
        if (lifetime == 0) lifetime = 1;
        start(true, spend);
        install(1, recovery, lifetime);
        freeze();
        vm.warp(T + prior);
        bytes32 id = vote();
        (,, uint96 retire, uint96 approve, uint96 ready, uint96 end) = policy.recoveryState();
        require(
            retire == T + spend && approve == retire + prior && ready == approve + recovery && end == ready + lifetime
        );
        if (spend != 0) {
            vm.warp(approve - 1);
            require(!policy.readyForConsent(id));
        }
        vm.warp(approve);
        require(policy.readyForConsent(id) && policy.decisionAllowed(1, id, retire, false));
        freeze();
        vm.warp(ready - 1);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        execute();
        vm.warp(ready);
        require(!policy.readyForConsent(id));
        if (atExpiry) {
            vm.warp(end);
            vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
            execute();
            require(account.frozen() && policy.decisionAllowed(1, id, retire, false));
        } else {
            vm.warp(end - 1);
            execute();
            require(account.recoveryEpoch() == 2 && !account.frozen());
        }
    }
}
