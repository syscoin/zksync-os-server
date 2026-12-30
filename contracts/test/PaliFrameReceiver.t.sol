// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {RecoveryFixture} from "./PaliFrameRecovery.t.sol";

interface ITokenReceiver {
    function supportsInterface(bytes4 id) external view returns (bool);
    function onERC721Received(address, address, uint256, bytes calldata) external returns (bytes4);
    function onERC1155Received(address, address, uint256, uint256, bytes calldata) external returns (bytes4);
    function onERC1155BatchReceived(address, address, uint256[] calldata, uint256[] calldata, bytes calldata)
        external
        returns (bytes4);
}

interface ReceiverVm {
    function cool(address target) external;
    function record() external;
    function accesses(address target) external returns (bytes32[] memory reads, bytes32[] memory writes);
}

contract PaliFrameReceiverTest is RecoveryFixture {
    ReceiverVm private constant recorder = ReceiverVm(address(vm));
    bytes4 private constant SINGLE = ITokenReceiver.onERC1155Received.selector;
    bytes4 private constant BATCH = ITokenReceiver.onERC1155BatchReceived.selector;
    bytes4 private constant NFT = ITokenReceiver.onERC721Received.selector;
    bytes4 private constant ERC165 = ITokenReceiver.supportsInterface.selector;
    bytes4 private constant ERC1271 = 0x1626ba7e;

    function checkInterface(bytes4 id, bool expected) private {
        // ERC-1155 limits the probe to 10,000 gas, including the proxy delegatecall.
        recorder.cool(implementation);
        require(ITokenReceiver(address(account)).supportsInterface{gas: 10000}(id) == expected, "interface");
    }

    function testReceiverInterfacesThroughColdProxy() public {
        checkInterface(ERC165, true);
        checkInterface(NFT, true);
        checkInterface(SINGLE ^ BATCH, true);
        checkInterface(ERC1271, true);
        checkInterface(0xffffffff, false);
        checkInterface(0, false);
        checkInterface(SINGLE, false);
        checkInterface(BATCH, false);
        checkInterface(0x80ac58cd, false); // ERC-721 token
        checkInterface(0xd9b67a26, false); // ERC-1155 token
    }

    function testFuzzReceiverInterface(bytes4 id) public {
        checkInterface(id, id == ERC165 || id == ERC1271 || id == NFT || id == (SINGLE ^ BATCH));
    }

    function checkReceiver(bytes memory data, bytes4 expected) private view {
        (bool ok, bytes memory result) = address(account).staticcall(data);
        require(ok && result.length == 32 && abi.decode(result, (bytes4)) == expected, "receiver");
    }

    function checkAll(bytes memory data) private {
        uint256[] memory ids = new uint256[](2);
        ids[1] = type(uint256).max;
        uint256[] memory amounts = new uint256[](2);
        amounts[0] = 1;
        recorder.record();
        checkReceiver(abi.encodeWithSelector(NFT, ALICE, address(0), 0, data), NFT);
        checkReceiver(abi.encodeWithSelector(SINGLE, ALICE, BOB, 1, 0, data), SINGLE);
        checkReceiver(abi.encodeWithSelector(BATCH, ALICE, BOB, ids, amounts, data), BATCH);
        checkInterface(ERC1271, true);
        (bytes32[] memory reads, bytes32[] memory writes) = recorder.accesses(address(account));
        require(reads.length == 0 && writes.length == 0, "receipt must not use account storage");
    }

    function testFuzzReceiverData(bytes calldata data) public {
        checkAll(data);
    }

    function testReceiptWhileProtectedAndFrozen() public {
        start(true, false, 1);
        queue();
        checkAll(abi.encodeWithSelector(account.setGuardianPolicy.selector));
        require(account.queuedHash() == PAYMENT);
        freeze(ALICE, 1);
        require(account.frozen());
        uint96 until = account.freezeUntil();
        checkAll(hex"1626ba7e");
        require(account.frozen() && account.freezeUntil() == until);
        require(account.ownerCommitment() == INITIAL && account.ownerRotation() == 0);
        require(account.approvalCommitment() == APPROVAL && account.approvalRotation() == 3);
    }

    function rejected(bytes memory data) private view {
        (bool ok,) = address(account).staticcall(data);
        require(!ok, "unexpected selector or malformed call");
    }

    function testRejectMalformedReceiptAndUnknownSelector() public view {
        rejected(hex"ffffffff");
        rejected(abi.encodePacked(ERC165));
        rejected(abi.encodePacked(NFT));
        rejected(abi.encodeWithSelector(SINGLE, ALICE, BOB, 1, 1, type(uint256).max, 0));
        rejected(abi.encodeWithSelector(NFT, ALICE, BOB, 1, 128, type(uint256).max));
        rejected(abi.encodeWithSelector(BATCH, ALICE, BOB, new uint256[](0), new uint256[](1), ""));
    }
}
