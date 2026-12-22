// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

interface MessageVm {
    function envBytes(string calldata key) external returns (bytes memory);
    function chainId(uint256) external;
    function etch(address, bytes calldata) external;
    function store(address, bytes32, bytes32) external;
}

interface MessageAccount {
    function isValidSignature(bytes32, bytes calldata) external view returns (bytes4);
}

contract PaliFrameMessageTest {
    MessageVm private constant vm = MessageVm(address(uint160(uint256(keccak256("hevm cheat code")))));
    MessageAccount private constant account = MessageAccount(0x5555555555555555555555555555555555555555);
    bytes4 private constant MAGIC = MessageAccount.isValidSignature.selector;
    bytes32 private digest;
    bytes private envelope;

    function setUp() public {
        bytes memory init = vm.envBytes("FRAME_IMPLEMENTATION_INIT");
        address implementation;
        assembly ("memory-safe") {
            implementation := create(0, add(init, 32), mload(init))
        }
        require(implementation.code.length > 0);
        bytes32 root;
        (root, digest, envelope) = abi.decode(vm.envBytes("FRAME_MESSAGE_VECTOR"), (bytes32, bytes32, bytes));
        vm.chainId(5757);
        vm.etch(
            address(account),
            abi.encodePacked(hex"363d3d373d3d3d363d73", implementation, hex"5af43d82803e903d91602b57fd5bf3")
        );
        vm.store(address(account), bytes32(0), root);
        vm.store(address(account), bytes32(uint256(1)), bytes32(uint256(7)));
    }

    function testReadOnlyStatelessMessage() public view {
        require(account.isValidSignature{gas: 3000000}(digest, envelope) == MAGIC, "message");
        require(account.isValidSignature(bytes32(0), envelope) != MAGIC, "wrong digest");
        require(account.isValidSignature(digest, "") != MAGIC, "empty");
        require(account.isValidSignature(digest, bytes.concat(envelope, hex"00")) != MAGIC, "length");
    }

    function testRotationAndPolicy() public {
        vm.store(address(account), bytes32(uint256(1)), bytes32(uint256(8)));
        require(account.isValidSignature(digest, envelope) != MAGIC, "stale owner");
        vm.store(address(account), bytes32(uint256(1)), bytes32(uint256(7)));
        vm.store(address(account), bytes32(uint256(2)), bytes32(uint256(1)));
        require(account.isValidSignature(digest, envelope) != MAGIC, "custom validator");
        vm.store(address(account), bytes32(uint256(2)), bytes32(0));
        vm.store(address(account), bytes32(uint256(1)), bytes32((uint256(0xffffffffffffffff) << 160) | 7));
        require(account.isValidSignature(digest, envelope) != MAGIC, "frozen");
        vm.store(address(account), bytes32(uint256(1)), bytes32(uint256(7)));
        vm.store(address(account), bytes32(uint256(3)), bytes32(uint256(1)));
        require(account.isValidSignature(digest, envelope) != MAGIC, "recovery enabled");
        vm.store(address(account), bytes32(uint256(3)), bytes32(0));
        vm.store(address(account), bytes32(uint256(5)), bytes32(uint256(1)));
        require(account.isValidSignature(digest, envelope) != MAGIC, "two keys required");
        vm.store(address(account), bytes32(uint256(5)), bytes32(0));
        vm.chainId(57);
        require(account.isValidSignature(digest, envelope) != MAGIC, "wrong chain");
    }
}
