// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {CheckedTokenProbe} from "./eels/CheckedTokenProbe.sol";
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
    struct DebugStep {
        uint256[] stack;
        bytes memoryInput;
        uint8 opcode;
        uint64 depth;
        bool isOutOfGas;
        address contractAddr;
    }

    function startDebugTraceRecording() external;
    function stopAndReturnDebugTraceRecording() external returns (DebugStep[] memory);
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

    function checkPassive(bytes memory data, bytes32 expected) private {
        // Regular token delivery is a CALL. Exercise the writable path too,
        // since a STATICCALL alone cannot rule out nested read-only calls.
        recorder.startDebugTraceRecording();
        (bool ok, bytes memory result) = address(account).call(data);
        ReceiverVm.DebugStep[] memory steps = recorder.stopAndReturnDebugTraceRecording();
        require(ok && result.length == 32 && abi.decode(result, (bytes32)) == expected, "callback response");
        uint256 delegates;
        uint256 returnCount;
        for (uint256 i; i < steps.length; ++i) {
            ReceiverVm.DebugStep memory step = steps[i];
            if (step.contractAddr != address(account) && step.contractAddr != implementation) continue;
            uint8 op = step.opcode;
            if (op == 0xf4) {
                ++delegates;
            } else if (op == 0xf3) {
                ++returnCount;
            } else {
                require(op != 0x54 && op != 0x55 && op != 0x5c && op != 0x5d, "storage access");
                require(op < 0xa0, "log, Frame authorization or external action");
            }
        }
        // The immutable proxy delegates once. Both the callback and proxy return.
        require(delegates == 1 && returnCount == 2, "unexpected callback trace");
    }

    function testCallbacksOnlyAcknowledgeDelivery() public {
        bytes memory nested = abi.encodeWithSelector(account.setGuardianPolicy.selector);
        uint256[] memory ids = new uint256[](2);
        ids[1] = 42;
        uint256[] memory amounts = new uint256[](2);
        amounts[1] = 7;
        checkPassive(abi.encodeWithSelector(ERC165, SINGLE ^ BATCH), bytes32(uint256(1)));
        checkPassive(abi.encodeWithSelector(NFT, ALICE, BOB, 42, nested), NFT);
        checkPassive(abi.encodeWithSelector(SINGLE, ALICE, BOB, 42, 7, nested), SINGLE);
        checkPassive(abi.encodeWithSelector(BATCH, ALICE, BOB, ids, amounts, nested), BATCH);
    }

    function testFuzzReceiverData(bytes calldata data) public {
        checkAll(data);
    }

    function testPackedCheckedCallRequiresNativeSelfFrame() public {
        bytes4 tag = bytes4(keccak256("PaliFrameAccount.executeChecked.packed.v1"));
        require(tag == 0x4e9b1d08);
        checkInterface(tag, false);
        CheckedTokenProbe probe = new CheckedTokenProbe();
        bytes memory input = abi.encodeWithSignature("approve(address,uint256)", BOB, 19);
        bytes memory packed = abi.encodePacked(tag, address(probe), input);
        require(packed.length == 92);

        (bool ok,) = address(account).call(packed);
        require(!ok, "external caller");
        // A matching caller on Cancun still lacks an authorized SENDER frame.
        vm.prank(address(account));
        (ok,) = address(account).call{gas: 100000}(packed);
        require(!ok, "self without frame");
        checkAll(packed);
        require(vm.load(address(probe), bytes32(0)) == bytes32(0), "unexpected token action");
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

    function testSpecializedTokenHooksRemainUnsupported() public {
        bytes4 transfer = bytes4(keccak256("onTransferReceived(address,address,uint256,bytes)"));
        bytes4 approval = bytes4(keccak256("onApprovalReceived(address,uint256,bytes)"));
        checkInterface(transfer, false);
        checkInterface(approval, false);
        rejected(abi.encodeWithSelector(transfer, ALICE, BOB, 1, ""));
        rejected(abi.encodeWithSelector(approval, ALICE, 1, ""));
        // ERC-777 looks up the recipient via ERC-1820, independently of ERC-165.
        bytes4 received = bytes4(keccak256("tokensReceived(address,address,address,uint256,bytes,bytes)"));
        rejected(abi.encodeWithSelector(received, ALICE, BOB, address(account), 1, "", ""));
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
