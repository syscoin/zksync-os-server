// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {Test} from "forge-std/Test.sol";
import {SLHDSASHAKE12824Verifier} from "../src/pali/SLHDSASHAKE12824Verifier.sol";

import {PaliSLHDSAValidatorModule, ISLHDSAVerifier} from "../src/pali/PaliSLHDSAValidatorModule.sol";
import {PackedUserOperation} from "@openzeppelin/contracts/interfaces/draft-IERC4337.sol";

contract SLHDSASHAKE12824VerifierTest is Test {
    SLHDSASHAKE12824Verifier internal verifier = new SLHDSASHAKE12824Verifier();
    bytes32 internal constant SEED = bytes32(bytes1(0x12));
    bytes32 internal constant ROOT = bytes32(bytes1(0x34));
    bytes32 internal constant MESSAGE = bytes32(uint256(0x56));

    function testOnlyShakeHookCanAuthorize() public {
        bytes memory sig = new bytes(3856);
        bytes memory payload = abi.encodePacked(SEED, ROOT, MESSAGE, sig);
        vm.mockCall(address(0x101), payload, abi.encode(1));
        assertFalse(verifier.verify(SEED, ROOT, MESSAGE, sig));
        vm.mockCall(address(0x102), payload, abi.encode(1));
        assertTrue(verifier.verify(SEED, ROOT, MESSAGE, sig));
        assertFalse(verifier.verify(ROOT, SEED, MESSAGE, sig));
    }

    function testMalformedOrFailedHookRejects() public {
        bytes memory sig = new bytes(3856);
        bytes memory payload = abi.encodePacked(SEED, ROOT, MESSAGE, sig);
        vm.mockCall(address(0x102), payload, hex"01");
        assertFalse(verifier.verify(SEED, ROOT, MESSAGE, sig));
        vm.mockCall(address(0x102), payload, abi.encode(2));
        assertFalse(verifier.verify(SEED, ROOT, MESSAGE, sig));
        vm.mockCall(address(0x102), payload, abi.encode(0));
        assertFalse(verifier.verify(SEED, ROOT, MESSAGE, sig));
        vm.mockCallRevert(address(0x102), payload, hex"");
        assertFalse(verifier.verify(SEED, ROOT, MESSAGE, sig));
    }

    function testModuleBindsShakeVerifierAndValidatesUserOperation() public {
        ISLHDSAVerifier adapter = ISLHDSAVerifier(address(verifier));
        vm.expectRevert(PaliSLHDSAValidatorModule.InvalidSLHDSAVerifier.selector);
        new PaliSLHDSAValidatorModule(adapter, bytes32(uint256(1)));
        PaliSLHDSAValidatorModule module = new PaliSLHDSAValidatorModule(adapter, address(verifier).codehash);
        module.onInstall(abi.encode(SEED, ROOT));
        PackedUserOperation memory op;
        op.sender = address(this);
        op.signature = new bytes(3856);
        bytes memory payload = abi.encodePacked(SEED, ROOT, MESSAGE, op.signature);
        vm.mockCall(address(0x101), payload, abi.encode(1));
        assertEq(module.validateUserOp(op, MESSAGE), 1);
        vm.mockCall(address(0x102), payload, abi.encode(1));
        assertEq(module.validateUserOp(op, MESSAGE), 0);
        assertEq(module.validateUserOp(op, bytes32(0)), 1);
    }

    function testRejectsMalformedInputs() public {
        bytes memory sig = new bytes(3856);
        vm.expectRevert("Invalid public key");
        verifier.verify(SEED | bytes32(uint256(1)), ROOT, MESSAGE, sig);
        vm.expectRevert("Invalid public key");
        verifier.verify(SEED, ROOT | bytes32(uint256(1)), MESSAGE, sig);
        vm.expectRevert("Invalid sig length");
        verifier.verify(SEED, ROOT, MESSAGE, new bytes(3855));
        vm.expectRevert("Invalid sig length");
        verifier.verify(SEED, ROOT, MESSAGE, new bytes(3857));
    }
}
