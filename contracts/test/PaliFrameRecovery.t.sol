// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {IFrameRecoveryAccount, PaliFrameRecovery} from "../src/pali/PaliFrameRecovery.sol";

interface Vm {
    function envBytes(string calldata key) external returns (bytes memory);
    function prank(address sender) external;
    function warp(uint256 time) external;
    function expectRevert(bytes4 error) external;
    function store(address target, bytes32 slot, bytes32 value) external;
}

interface IFrameAccount is IFrameRecoveryAccount {
    function ownerCommitment() external view returns (bytes32);
    function ownerRotation() external view returns (uint64);
    function validator() external view returns (address);
}

contract PaliFrameRecoveryTest {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    bytes32 private constant INITIAL = keccak256("first key");
    bytes32 private constant NEXT = keccak256("recovered key");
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
        recovery.vote(NEXT, INDEX, 1, SALT);
    }

    function passThreshold() private returns (uint256 readyAt) {
        vote(ALICE);
        vote(BOB);
        (, readyAt) = recovery.status(recovery.proposalId(NEXT, INDEX, 1, SALT));
    }

    function testDeploymentBindsRuntimeAndOwner() public {
        require(account.ownerCommitment() == INITIAL && account.ownerRotation() == 0);
        require(create(proxyInit(implementation, bytes32(uint256(99)), INITIAL)) == address(0));
        require(create(proxyInit(address(0x9876), bytes32(0), INITIAL)) == address(0));
        require(create(proxyInit(implementation, implementation.codehash, bytes32(0))) == address(0));
    }

    function testThresholdAndTimelockReplaceOnlySelectedOwner() public {
        vote(ALICE);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX, 1, SALT);
        vote(BOB);
        uint256 readyAt = block.timestamp + 1 days;
        vm.warp(readyAt - 1);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX, 1, SALT);
        vm.warp(readyAt);
        recovery.execute(NEXT, INDEX, 1, SALT);
        require(account.ownerCommitment() == NEXT && account.ownerRotation() == INDEX);
        require(account.validator() == address(0) && account.recoveryModule() == address(0));
        require(account.recoveryEpoch() == 2);
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        recovery.execute(NEXT, INDEX, 1, SALT);
    }

    function testVotesBindEveryRecoveryInput() public {
        uint256 readyAt = passThreshold();
        vm.warp(readyAt);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(INITIAL, INDEX, 1, SALT);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX + 1, 1, SALT);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX, 1, bytes32(0));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        recovery.execute(NEXT, INDEX, 2, SALT);
    }

    function testExpiredAndReinstalledModuleCannotUseOldVotes() public {
        uint256 readyAt = passThreshold();
        vm.warp(readyAt + 2 days);
        vm.expectRevert(PaliFrameRecovery.OutsideRecoveryWindow.selector);
        recovery.execute(NEXT, INDEX, 1, SALT);
        vm.store(address(account), bytes32(uint256(4)), bytes32(uint256(2)));
        vm.expectRevert(PaliFrameRecovery.InactivePolicy.selector);
        recovery.execute(NEXT, INDEX, 1, SALT);
    }

    function testRejectsUnauthorizedAndRepeatVotes() public {
        vm.expectRevert(PaliFrameRecovery.NotGuardian.selector);
        recovery.vote(NEXT, INDEX, 1, SALT);
        vote(ALICE);
        vm.expectRevert(PaliFrameRecovery.AlreadyVoted.selector);
        vote(ALICE);
        (bool success,) = address(account).call(abi.encodeCall(IFrameRecoveryAccount.recover, (NEXT, INDEX, 1)));
        require(!success && account.ownerCommitment() == INITIAL);
    }
}
