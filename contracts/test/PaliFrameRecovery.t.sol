// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {IFrameRecoveryPolicy, PaliFrameRecovery} from "../src/pali/PaliFrameRecovery.sol";

interface Vm {
    function envBytes(string calldata key) external returns (bytes memory);
    function prank(address sender) external;
    function warp(uint256 time) external;
    function deal(address target, uint256 amount) external;
    function load(address target, bytes32 slot) external view returns (bytes32);
    function expectRevert() external;
    function expectRevert(bytes4 error) external;
    function expectEmit(bool, bool, bool, bool, address) external;
    function expectCall(address target, bytes calldata data) external;
    function store(address target, bytes32 slot, bytes32 value) external;
}

interface IFrameAccount is IFrameRecoveryPolicy {
    function ownerCommitment() external view returns (bytes32);
    function ownerRotation() external view returns (uint64);
    function validator() external view returns (address);
    function approvalRotation() external view returns (uint64);
    function queuedHash() external view returns (bytes32);
    function readyAt() external view returns (uint256);
    function maxSingleFee() external view returns (uint128);
    function decideRecovery(address module, uint256 epoch, bytes32 proposal, uint96 opensAt, bool approve) external;
    function replaceFrozenGuardian(address module, uint256 epoch, uint96 deadline) external;
    function setGuardianPolicy(address, bool, bytes32, uint64, uint48, uint128) external;
}

abstract contract RecoveryFixture {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint96 internal constant T = 100;
    uint48 internal constant S = 20;
    uint48 internal constant R = 10;
    uint48 internal constant W = 5;
    address internal constant ALICE = address(0x711);
    address internal constant BOB = address(0x712);
    bytes32 internal constant INITIAL = keccak256("owner");
    bytes32 internal constant APPROVAL = keccak256("approver");
    bytes32 internal constant NEXT = keccak256("new owner");
    bytes32 internal constant SECOND = keccak256("new approver");
    bytes32 internal constant SALT = keccak256("salt");
    bytes32 internal constant PAYMENT = keccak256("payment");

    event GuardianActivity(uint8 indexed kind, bytes32 indexed request, uint256 detail);

    address internal implementation;
    IFrameAccount internal account;
    PaliFrameRecovery internal policy;
    bytes32 internal nextApproval;
    uint64 internal nextIndex;

    function deploy(bytes memory init) internal returns (address result) {
        assembly ("memory-safe") {
            result := create(0, add(init, 32), mload(init))
        }
    }

    function proxyInit(address target, bytes32 hash, bytes32 root) internal returns (bytes memory) {
        return bytes.concat(vm.envBytes("FRAME_PROXY_INIT"), abi.encode(target, hash, root));
    }

    function setUp() public {
        vm.warp(T);
        implementation = deploy(vm.envBytes("FRAME_IMPLEMENTATION_INIT"));
        require(implementation.code.length > 0);
        account = IFrameAccount(deploy(proxyInit(implementation, implementation.codehash, INITIAL)));
        require(address(account).code.length == 45);
    }

    function put(uint256 slot, bytes32 value) internal {
        vm.store(address(account), bytes32(slot), value);
    }

    function guardians(uint256 count) internal pure returns (address[] memory list) {
        list = new address[](count);
        list[0] = ALICE;
        if (count == 2) list[1] = BOB;
    }

    function start(bool dual, bool required, uint256 count) internal {
        install(dual, required, count, dual ? S : 0, R, W);
    }

    function install(bool dual, bool required, uint256 count, uint48 spend, uint48 delay, uint48 window) internal {
        policy = new PaliFrameRecovery(address(account), guardians(count), count, delay, window);
        // Cancun lacks EIP-8141 SENDER frames. Seed enrollment only, then use the deployed proxy and module.
        put(3, bytes32(uint256(uint160(address(policy)))));
        put(4, bytes32(uint256(1)));
        uint256 settings = required ? uint256(1) << 241 : 0;
        if (dual) {
            nextApproval = SECOND;
            nextIndex = 5;
            put(5, APPROVAL);
            settings |= (uint256(spend) << 64) | (uint256(1 ether) << 112) | 3;
        }
        put(6, bytes32(settings));
        require(account.requiresSpendingKey() == required && account.protectionDelay() == spend);
    }

    function queue() internal {
        put(7, PAYMENT);
        put(8, bytes32(uint256(T + S)));
    }

    function vote(address guardian, bytes32 salt) internal returns (bytes32) {
        vm.prank(guardian);
        policy.vote(NEXT, 7, nextApproval, nextIndex, 1, salt);
        return policy.proposalId(NEXT, 7, nextApproval, nextIndex, 1, salt);
    }

    function freeze(address guardian, uint256 epoch) internal {
        vm.prank(guardian);
        policy.freeze(epoch);
    }

    function expectActivity(uint8 kind, bytes32 id, uint256 detail) internal {
        vm.expectEmit(true, true, false, true, address(account));
        emit GuardianActivity(kind, id, detail);
    }

    // A restored wallet must reconstruct the exact proposal from two reads, with no event history.
    function checkState(uint256 epoch, bytes32 id, uint96 readyAt) internal view {
        {
            (uint256 e, bytes32 current, uint96 ready, uint96 expiry) = policy.recoveryState();
            require(e == epoch && current == id && ready == readyAt);
            require(expiry == (id == 0 ? 0 : ready + policy.window()));
        }
        (bytes32 owner, uint64 i, bytes32 approver, uint64 j, bytes32 salt) = policy.currentRequest();
        if (id == 0) require(owner == 0 && i == 0 && approver == 0 && j == 0 && salt == 0);
        else require(policy.proposalId(owner, i, approver, j, epoch, salt) == id);
    }
}

contract PaliFrameRecoveryTest is RecoveryFixture {
    function testDeploymentBindsRuntimeAndOwner() public {
        require(account.ownerCommitment() == INITIAL && account.ownerRotation() == 0);
        require(deploy(proxyInit(implementation, bytes32(uint256(99)), INITIAL)) == address(0));
        require(deploy(proxyInit(address(0x9876), bytes32(0), INITIAL)) == address(0));
        require(deploy(proxyInit(implementation, implementation.codehash, bytes32(0))) == address(0));
    }

    function testSoleGuardianDiscoverableWithoutChangingRuntime() public {
        start(true, false, 1);
        address[] memory list = guardians(1);
        list[0] = BOB;
        PaliFrameRecovery other = new PaliFrameRecovery(address(account), list, 1, R, W);
        require(address(policy).codehash == address(other).codehash);
        require(policy.singleGuardian() == ALICE && other.singleGuardian() == BOB);
        require(policy.isGuardian(ALICE) && !policy.isGuardian(BOB) && !policy.isGuardian(address(0)));
        require(!other.isGuardian(ALICE) && other.isGuardian(BOB));
        // The reference VM seeds this constructor slot directly.
        require(vm.load(address(policy), bytes32(uint256(2))) == bytes32(uint256(uint160(ALICE))));
        PaliFrameRecovery either = new PaliFrameRecovery(address(account), guardians(2), 1, R, W);
        require(either.singleGuardian() == address(0) && either.isGuardian(ALICE) && either.isGuardian(BOB));
    }

    function testInvalidGuardianSets() public {
        address[] memory list = guardians(2);
        list[1] = ALICE;
        vm.expectRevert(PaliFrameRecovery.InvalidConfiguration.selector);
        new PaliFrameRecovery(address(account), list, 2, R, W);
        list[1] = address(account);
        vm.expectRevert(PaliFrameRecovery.InvalidConfiguration.selector);
        new PaliFrameRecovery(address(account), list, 2, R, W);
        vm.expectRevert(PaliFrameRecovery.InvalidConfiguration.selector);
        new PaliFrameRecovery(address(account), guardians(1), 2, R, W);
    }

    function testUnenrolledCallersRejected() public {
        start(true, false, 1);
        vm.expectRevert(PaliFrameRecovery.NotGuardian.selector);
        vote(BOB, SALT);
        vm.expectRevert(PaliFrameRecovery.NotGuardian.selector);
        freeze(BOB, 1);
        vm.expectRevert();
        account.freeze();
        vm.expectRevert();
        account.noticeRecovery(SALT, T);
        vm.expectRevert();
        account.recover(NEXT, 7, SECOND, 5, 1, SALT);
        require(!account.frozen() && account.ownerCommitment() == INITIAL);
    }

    function invalidPair(uint64 ownerIndex, bytes32 approval, uint64 approvalIndex) private {
        vm.expectRevert(PaliFrameRecovery.InvalidConfiguration.selector);
        vm.prank(ALICE);
        policy.vote(NEXT, ownerIndex, approval, approvalIndex, 1, SALT);
    }

    function testSingleOwnerCannotIntroduceApprovalOrExhaustRotation() public {
        start(false, false, 1);
        invalidPair(7, SECOND, 0);
        invalidPair(7, 0, 1);
        invalidPair(type(uint64).max, 0, 0);
    }

    function testProtectedRecoveryNeedsDistinctValidRoles() public {
        start(true, true, 2);
        invalidPair(7, 0, 0);
        invalidPair(7, NEXT, 0);
        invalidPair(7, SECOND, type(uint64).max);
        vm.prank(ALICE);
        policy.vote(NEXT, 0, SECOND, 0, 1, SALT);
        (uint256 votes,) = policy.status(policy.proposalId(NEXT, 0, SECOND, 0, 1, SALT));
        require(votes == 1 && !account.frozen());
    }
}

contract PaliFrameRecoveryTestQuorum is RecoveryFixture {
    function testThresholdStartsAtFinalVoteAndPreservesPayment() public {
        start(true, false, 2);
        queue();
        bytes32 id = vote(ALICE, SALT);
        require(
            id == keccak256(abi.encode(block.chainid, address(policy), address(account), NEXT, 7, SECOND, 5, 1, SALT))
        );
        vm.expectRevert(PaliFrameRecovery.AlreadyVoted.selector);
        vote(ALICE, SALT);
        (uint256 count, uint256 at) = policy.status(id);
        require(count == 1 && at == 0);
        checkState(1, 0, 0);
        vm.warp(T + 7);
        expectActivity(6, id, T + 7 + S + R);
        vote(BOB, SALT);
        (count, at) = policy.status(id);
        require(count == 2 && at == T + 7 + S + R);
        checkState(1, id, uint96(at));
        require(!account.frozen() && account.freezeUntil() == 0);
        require(account.queuedHash() == PAYMENT && account.readyAt() == T + S);
    }

    function competingQuorum(bool required) private {
        start(true, required, 2);
        vote(ALICE, SALT);
        bytes32 original = vote(BOB, SALT);
        bytes32 replacement = vote(ALICE, 0);
        uint96 expiry = T + S + R + W;
        vm.warp(expiry - 1);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        vote(BOB, 0);
        checkState(1, original, T + S + R);
        vm.warp(expiry);
        require(policy.decisionAllowed(1, original, T + S + R, false));
        vote(BOB, 0);
        checkState(1, replacement, expiry + S + R);
        require(!policy.decisionAllowed(1, original, T + S + R, false));
        vm.warp(expiry + S + R);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        vm.prank(address(account));
        policy.execute(original);
    }

    function testOptionalQuorumCannotOverwriteLiveProposal() public {
        competingQuorum(false);
    }

    function testRequiredQuorumCannotOverwriteLiveProposal() public {
        competingQuorum(true);
    }

    function testSingleGuardianRepeatCannotReopenExpiredProposal() public {
        start(false, false, 1);
        bytes32 id = vote(ALICE, SALT);
        vm.expectRevert(PaliFrameRecovery.AlreadyVoted.selector);
        vote(ALICE, SALT);
        vm.warp(T + R + W);
        vm.expectRevert(PaliFrameRecovery.AlreadyVoted.selector);
        vote(ALICE, SALT);
        checkState(1, id, T + R);
        vote(ALICE, 0);
        require(!policy.decisionAllowed(1, id, T + R, false));
    }

    function testChangingEpochHidesOldProposalAndDropsPartialVotes() public {
        start(true, true, 2);
        vote(ALICE, SALT);
        bytes32 old = vote(BOB, SALT);
        freeze(ALICE, 1);
        put(4, bytes32(uint256(2)));
        checkState(2, 0, 0);
        vm.warp(T + S + R);
        require(!policy.decisionAllowed(1, old, T + S + R, true));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        vote(ALICE, 0);
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        freeze(ALICE, 1);
        freeze(BOB, 2);
        vm.prank(BOB);
        policy.vote(NEXT, 7, SECOND, 5, 2, SALT);
        checkState(2, 0, 0);
        require(!account.frozen());
        vm.prank(ALICE);
        policy.vote(NEXT, 7, SECOND, 5, 2, SALT);
        bytes32 next = policy.proposalId(NEXT, 7, SECOND, 5, 2, SALT);
        require(old != next);
        checkState(2, next, T + 2 * (S + R));
    }
}

contract PaliFrameRecoveryTestFreshness is RecoveryFixture {
    // Model the state left by ordinary transactions while the module waits.
    // Keep the actual proxy, quorum, delay and recover callback in this test.
    function advance(uint64 owner, uint64 approver) private {
        put(0, keccak256(abi.encode("live owner", owner)));
        put(1, bytes32((uint256(1) << 128) | owner));
        if (approver != 0) {
            put(5, keccak256(abi.encode("live approver", approver)));
            uint256 config = uint256(vm.load(address(account), bytes32(uint256(6))));
            put(6, bytes32((config & ~uint256(type(uint64).max)) | approver));
        }
    }

    function stale(uint64 owner, uint64 approver) private {
        start(approver != 0, false, 1);
        bytes32 request = vote(ALICE, SALT);
        uint96 ready = T + R + account.protectionDelay();
        advance(owner, approver);
        bytes32 ownerRoot = account.ownerCommitment();
        bytes32 approvalRoot = account.approvalCommitment();
        vm.warp(ready);
        vm.expectRevert();
        policy.execute(request);
        checkState(1, request, ready);
        require(account.ownerRotation() == owner && account.ownerCommitment() == ownerRoot);
        require(account.approvalRotation() == approver && account.approvalCommitment() == approvalRoot);
        require(policy.decisionAllowed(1, request, ready, false));
    }

    function testRejectEqualOwnerEvenWithAnotherCommitment() public {
        stale(7, 0);
    }

    function testRejectOldOwnerWithCurrentApprover() public {
        stale(8, 4);
    }

    function testRejectEqualApproverEvenWithAnotherCommitment() public {
        stale(6, 5);
    }

    function testRejectOldApproverWithCurrentOwner() public {
        stale(6, 6);
    }

    function testStaleRequestCanBeReplacedAfterExpiry() public {
        stale(8, 6);
        vm.warp(T + S + R + W);
        bytes32 owner = keccak256("fresh owner");
        bytes32 approver = keccak256("fresh approver");
        vm.prank(ALICE);
        policy.vote(owner, 10, approver, 8, 1, SALT);
        bytes32 next = policy.proposalId(owner, 10, approver, 8, 1, SALT);
        vm.warp(block.timestamp + S + R);
        policy.execute(next);
        require(account.ownerRotation() == 10 && account.ownerCommitment() == owner);
        require(account.approvalRotation() == 8 && account.approvalCommitment() == approver);
        require(account.recoveryEpoch() == 2 && account.recoveryModule() == address(policy));
    }

    function testInterveningRotationsBelowBothTargetsRemainRecoverable() public {
        start(true, false, 1);
        bytes32 request = vote(ALICE, SALT);
        advance(6, 4);
        vm.warp(T + S + R);
        policy.execute(request);
        require(account.ownerCommitment() == NEXT && account.ownerRotation() == 7);
        require(account.approvalCommitment() == SECOND && account.approvalRotation() == 5);
    }
}
