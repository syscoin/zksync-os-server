// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {IFrameRecoveryAccount, PaliFrameRecovery} from "../src/pali/PaliFrameRecovery.sol";

interface Vm {
    function envBytes(string calldata key) external returns (bytes memory);
    function prank(address sender) external;
    function warp(uint256 time) external;
    function deal(address target, uint256 amount) external;
    function load(address target, bytes32 slot) external view returns (bytes32);
    function expectRevert() external;
    function expectRevert(bytes4 error) external;
    function store(address target, bytes32 slot, bytes32 value) external;
}

interface IFrameAccount is IFrameRecoveryAccount {
    function ownerCommitment() external view returns (bytes32);
    function ownerRotation() external view returns (uint64);
    function validator() external view returns (address);
    function approvalRotation() external view returns (uint64);
    function requiresSpendingKey() external view returns (bool);
    function recoveryConsent() external view returns (bytes32);
    function guardianReplacementAt() external view returns (uint96);
    function replaceFrozenGuardian(address module, uint256 epoch, uint96 deadline) external;
}

contract PaliFrameRecoveryTest {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    bytes32 private constant INITIAL = keccak256("first key");
    bytes32 private constant NEXT = keccak256("recovered key");
    bytes32 private constant APPROVAL = keccak256("approval key");
    bytes32 private constant NEXT_APPROVAL = keccak256("replacement approval key");
    uint256 private constant POLICY = (uint256(2 days) << 64) | (uint256(1 ether) << 112) | (uint256(1) << 241);
    bytes32 private constant SALT = keccak256("recovery proposal");
    address private constant ALICE = address(0x1111);
    address private constant BOB = address(0x2222);
    uint64 private constant INDEX = 7;
    address private implementation;
    IFrameAccount private account;
    PaliFrameRecovery private recovery;

    function create(bytes memory init) private returns (address deployed) {
        assembly ("memory-safe") {
            deployed := create(0, add(init, 32), mload(init))
        }
    }

    function setUp() public {
        implementation = create(vm.envBytes("FRAME_IMPLEMENTATION_INIT"));
        require(implementation.code.length > 0);
        account = IFrameAccount(create(proxyInit(implementation, implementation.codehash, INITIAL)));
        require(address(account).code.length == 45);
        address[] memory guardians = new address[](2);
        guardians[0] = ALICE;
        guardians[1] = BOB;
        recovery = new PaliFrameRecovery(address(account), guardians, 2, 1 days, 2 days);
        // Cancun Foundry has no frame transaction. Seed only the state that the owner
        // would install in a SENDER frame. Every recovery call goes through the actual proxy.
        vm.store(address(account), bytes32(uint256(3)), bytes32(uint256(uint160(address(recovery)))));
        vm.store(address(account), bytes32(uint256(4)), bytes32(uint256(1)));
    }

    function proxyInit(address target, bytes32 hash, bytes32 root) private returns (bytes memory) {
        return bytes.concat(vm.envBytes("FRAME_PROXY_INIT"), abi.encode(target, hash, root));
    }

    function vote(address guardian) private {
        vm.prank(guardian);
        recovery.vote(NEXT, INDEX, bytes32(0), 0, 1, SALT);
    }

    function passThreshold() private returns (uint256 readyAt) {
        vote(ALICE);
        vote(BOB);
        (, readyAt) = recovery.status(recovery.proposalId(NEXT, INDEX, bytes32(0), 0, 1, SALT));
    }

    function testSoleGuardianIsDiscoverableWithoutChangingTheRuntime() public {
        address[] memory guardians = new address[](1);
        guardians[0] = ALICE;
        PaliFrameRecovery first = new PaliFrameRecovery(address(account), guardians, 1, 1 days, 2 days);
        guardians[0] = BOB;
        PaliFrameRecovery second = new PaliFrameRecovery(address(account), guardians, 1, 1 days, 2 days);
        require(address(first).codehash == address(second).codehash);
        require(first.singleGuardian() == ALICE && second.singleGuardian() == BOB);
        require(first.isGuardian(ALICE) && !first.isGuardian(BOB) && !first.isGuardian(address(0)));
        require(!second.isGuardian(ALICE) && second.isGuardian(BOB));
        // The reference VM seeds this constructor slot directly.
        require(vm.load(address(first), bytes32(uint256(2))) == bytes32(uint256(uint160(ALICE))));
        require(recovery.singleGuardian() == address(0));
        guardians = new address[](2);
        guardians[0] = ALICE;
        guardians[1] = BOB;
        PaliFrameRecovery either = new PaliFrameRecovery(address(account), guardians, 1, 1 days, 2 days);
        require(either.singleGuardian() == address(0) && either.isGuardian(ALICE) && either.isGuardian(BOB));
        vm.store(address(account), bytes32(uint256(3)), bytes32(uint256(uint160(address(first)))));
        vm.expectRevert(PaliFrameRecovery.NotGuardian.selector);
        vm.prank(BOB);
        first.freeze();
        vm.prank(ALICE);
        first.freeze();
        require(account.frozen());
    }

    function testDeploymentBindsRuntimeAndOwner() public {
        require(account.ownerCommitment() == INITIAL && account.ownerRotation() == 0);
        require(create(proxyInit(implementation, bytes32(uint256(99)), INITIAL)) == address(0));
        require(create(proxyInit(address(0x9876), bytes32(0), INITIAL)) == address(0));
        require(create(proxyInit(implementation, implementation.codehash, bytes32(0))) == address(0));
    }

    function testThresholdAndTimelockReplaceOnlySelectedOwner() public {
        vote(ALICE);
        require(!account.frozen());
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX, bytes32(0), 0, 1, SALT);
        vote(BOB);
        require(account.frozen());
        uint256 readyAt = block.timestamp + 1 days;
        vm.warp(readyAt - 1);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX, bytes32(0), 0, 1, SALT);
        vm.warp(readyAt);
        recovery.execute(NEXT, INDEX, bytes32(0), 0, 1, SALT);
        require(account.ownerCommitment() == NEXT && account.ownerRotation() == INDEX);
        require(account.validator() == address(0) && account.recoveryModule() == address(0));
        require(account.recoveryEpoch() == 2 && !account.frozen());
        require(account.approvalCommitment() == bytes32(0));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        recovery.execute(NEXT, INDEX, bytes32(0), 0, 1, SALT);
    }

    function testVotesBindEveryRecoveryInput() public {
        uint256 readyAt = passThreshold();
        vm.warp(readyAt);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(INITIAL, INDEX, bytes32(0), 0, 1, SALT);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX + 1, bytes32(0), 0, 1, SALT);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX, bytes32(0), 0, 1, bytes32(0));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        recovery.execute(NEXT, INDEX, bytes32(0), 0, 2, SALT);
    }

    function testExpiredAndReinstalledModuleCannotUseOldVotes() public {
        uint256 readyAt = passThreshold();
        vm.warp(readyAt + 2 days);
        require(!recovery.readyForConsent(recovery.proposalId(NEXT, INDEX, bytes32(0), 0, 1, SALT)));
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX, bytes32(0), 0, 1, SALT);
        vm.prank(ALICE);
        recovery.vote(NEXT, INDEX, bytes32(0), 0, 1, bytes32(0));
        vm.prank(BOB);
        recovery.vote(NEXT, INDEX, bytes32(0), 0, 1, bytes32(0));
        bytes32 replacement = recovery.proposalId(NEXT, INDEX, bytes32(0), 0, 1, bytes32(0));
        require(recovery.readyForConsent(replacement));
        vm.store(address(account), bytes32(uint256(3)), bytes32(0));
        require(!recovery.readyForConsent(replacement));
        vm.store(address(account), bytes32(uint256(3)), bytes32(uint256(uint160(address(recovery)))));
        vm.store(address(account), bytes32(uint256(4)), bytes32(uint256(2)));
        require(!recovery.readyForConsent(replacement));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        recovery.execute(NEXT, INDEX, bytes32(0), 0, 1, SALT);
    }

    function testRejectsUnauthorizedAndRepeatVotes() public {
        vm.expectRevert(PaliFrameRecovery.NotGuardian.selector);
        recovery.vote(NEXT, INDEX, bytes32(0), 0, 1, SALT);
        vote(ALICE);
        vm.expectRevert(PaliFrameRecovery.AlreadyVoted.selector);
        vote(ALICE);
        (bool success,) =
            address(account).call(abi.encodeCall(IFrameRecoveryAccount.recover, (NEXT, INDEX, bytes32(0), 0, 1, SALT)));
        require(!success && account.ownerCommitment() == INITIAL);
    }

    function testOnlyGuardiansCanFreezeAndFreezingIsIdempotent() public {
        vm.expectRevert(PaliFrameRecovery.NotGuardian.selector);
        recovery.freeze();
        vm.expectRevert();
        account.freeze(bytes32(0), 0, 3 days);
        vm.prank(ALICE);
        recovery.freeze();
        vm.prank(BOB);
        recovery.freeze();
        require(account.frozen() && account.ownerCommitment() == INITIAL && account.recoveryEpoch() == 1);
        bytes32 proposal = recovery.proposalId(NEXT, INDEX, bytes32(0), 0, 1, SALT);
        require(!recovery.readyForConsent(proposal));
        passThreshold();
        require(recovery.readyForConsent(proposal));
    }

    function testFirstFreezeSetsOneBoundedWindowOnlyWithProtection() public {
        vm.prank(ALICE);
        recovery.freeze();
        require(account.guardianReplacementAt() == 0);
        passThreshold();
        vm.warp(block.timestamp + 1 days);
        recovery.execute(NEXT, INDEX, bytes32(0), 0, 1, SALT);
        require(account.guardianReplacementAt() == 0);
    }

    function testReplacementClockSurvivesRepeatedFreezeAndLateVote() public {
        protect();
        uint96 deadline = uint96(block.timestamp + 3 days);
        vm.prank(ALICE);
        recovery.freeze();
        require(account.guardianReplacementAt() == deadline);
        vm.warp(block.timestamp + 1 days);
        vm.prank(BOB);
        recovery.freeze();
        vm.prank(ALICE);
        recovery.vote(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        vm.prank(BOB);
        recovery.vote(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        require(account.guardianReplacementAt() == deadline);
        vm.warp(deadline);
        vm.prank(ALICE);
        recovery.freeze();
        require(account.frozen() && account.guardianReplacementAt() == deadline);
        vm.expectRevert();
        account.replaceFrozenGuardian(address(recovery), 1, deadline);

        // Replacement is now eligible, but the later vote still has a live execution window.
        bytes32 id = recovery.proposalId(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        require(recovery.readyForConsent(id));
        vm.store(address(account), bytes32(uint256(9)), id);
        recovery.execute(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        require(account.recoveryEpoch() == 2 && !account.frozen() && account.guardianReplacementAt() == 0);
    }

    function testThresholdFreezeRespectsLongerSpendingDelay() public {
        protect();
        vm.store(address(account), bytes32(uint256(6)), bytes32((POLICY | 3) + (uint256(3 days) << 64)));
        vm.prank(ALICE);
        recovery.vote(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        require(account.guardianReplacementAt() == 0);
        vm.prank(BOB);
        recovery.vote(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        require(account.guardianReplacementAt() == block.timestamp + 5 days);
    }

    function testExecutionRequiresAccountStillFrozen() public {
        uint256 readyAt = passThreshold();
        vm.store(address(account), bytes32(uint256(6)), bytes32(0));
        vm.warp(readyAt);
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        recovery.execute(NEXT, INDEX, bytes32(0), 0, 1, SALT);
    }

    function protect() private {
        vm.store(address(account), bytes32(uint256(5)), APPROVAL);
        vm.store(address(account), bytes32(uint256(6)), bytes32(POLICY | 3));
    }

    function testProtectedRecoveryPreservesAccountFundsAndPolicy() public {
        protect();
        address proxy = address(account);
        vm.deal(address(this), 2 ether);
        (bool funded,) = proxy.call{value: 2 ether}("");
        require(funded && proxy.balance == 2 ether);
        bytes32 id = recovery.proposalId(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        require(
            id == keccak256(abi.encode(block.chainid, address(recovery), proxy, NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT))
        );
        vm.prank(ALICE);
        recovery.vote(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        require(!account.frozen() && !recovery.readyForConsent(id));
        vm.prank(BOB);
        recovery.vote(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        require(account.frozen() && recovery.readyForConsent(id));
        vm.warp(block.timestamp + 1 days);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX, APPROVAL, 4, 1, SALT);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX, NEXT_APPROVAL, 5, 1, SALT);
        vm.expectRevert();
        recovery.execute(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        // A SENDER frame grants consent on the live account. Foundry only seeds the stored result.
        vm.store(proxy, bytes32(uint256(9)), SALT);
        vm.expectRevert();
        recovery.execute(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        require(account.frozen() && account.ownerCommitment() == INITIAL && account.approvalCommitment() == APPROVAL);
        vm.store(proxy, bytes32(uint256(9)), id);
        recovery.execute(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
        require(address(recovery.account()) == proxy && proxy.balance == 2 ether);
        require(account.ownerCommitment() == NEXT && account.ownerRotation() == INDEX);
        require(account.approvalCommitment() == NEXT_APPROVAL && account.approvalRotation() == 4);
        require(vm.load(proxy, bytes32(uint256(6))) == bytes32(POLICY | 4));
        require(account.requiresSpendingKey() && !account.frozen() && account.recoveryConsent() == bytes32(0));
        require(account.recoveryModule() == address(recovery) && account.recoveryEpoch() == 2);
        require(account.guardianReplacementAt() == 0);
        require(!recovery.readyForConsent(id));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        recovery.execute(NEXT, INDEX, NEXT_APPROVAL, 4, 1, SALT);
    }

    function invalidPair(uint64 ownerIndex, bytes32 approval, uint64 approvalIndex) private {
        vm.expectRevert(PaliFrameRecovery.InvalidConfiguration.selector);
        vm.prank(ALICE);
        recovery.vote(NEXT, ownerIndex, approval, approvalIndex, 1, SALT);
    }

    function testReplacementMustKeepDistinctRolesAndValidRotations() public {
        invalidPair(INDEX, NEXT_APPROVAL, 0);
        invalidPair(INDEX, bytes32(0), 1);
        invalidPair(type(uint64).max, bytes32(0), 0);
        protect();
        invalidPair(INDEX, bytes32(0), 0);
        invalidPair(INDEX, NEXT, 0);
        invalidPair(INDEX, NEXT_APPROVAL, type(uint64).max);
        vm.prank(ALICE);
        recovery.vote(NEXT, 0, NEXT_APPROVAL, 0, 1, SALT);
        (uint256 votes,) = recovery.status(recovery.proposalId(NEXT, 0, NEXT_APPROVAL, 0, 1, SALT));
        require(votes == 1 && !account.frozen());
    }
}
