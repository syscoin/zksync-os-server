// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @notice Verifies a 32-byte message using SLH-DSA-SHAKE-128-24 with empty context.
contract SLHDSASHAKE12824Verifier {
    address internal constant VERIFY_PRECOMPILE = address(0x102);

    function verify(bytes32 pkSeed, bytes32 pkRoot, bytes32 message, bytes calldata sig) external view returns (bool) {
        require(sig.length == 3856, "Invalid sig length");
        require(pkSeed == bytes32(bytes16(pkSeed)) && pkRoot == bytes32(bytes16(pkRoot)), "Invalid public key");

        (bool success, bytes memory result) =
            VERIFY_PRECOMPILE.staticcall(abi.encodePacked(pkSeed, pkRoot, message, sig));
        return success && result.length == 32 && abi.decode(result, (uint256)) == 1;
    }
}
