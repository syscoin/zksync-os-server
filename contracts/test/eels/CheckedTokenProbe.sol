// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

// Persist an observable effect before returning so a rejected ERC-20 response
// must undo both the token's write and its log.
contract CheckedTokenProbe {
    bytes32 private observed;
    uint256 private response;

    event Called(bytes32 digest);

    fallback(bytes calldata input) external returns (bytes memory) {
        observed = keccak256(abi.encodePacked(msg.sender, input));
        emit Called(observed);
        if (response == 0) return abi.encode(true);
        if (response == 1) return abi.encode(false);
        if (response == 2) return "";
        if (response == 3) return hex"01";
        if (response == 4) return abi.encode(uint256(2));
        if (response == 5) return abi.encode(true, true);
        if (response == 7) {
            // Attempt to use the active self frame and its rotation stamp to
            // move another asset while this contract is the immediate caller.
            address token = abi.decode(input[4:36], (address));
            bytes memory inner = abi.encodeWithSignature("transfer(address,uint256)", address(this), 99);
            bytes4 tag = bytes4(keccak256("PaliFrameAccount.executeChecked.packed.v1"));
            (bool ok,) = msg.sender.call(abi.encodePacked(tag, token, inner));
            require(!ok, "nested transfer accepted");
            return abi.encode(true);
        }
        revert();
    }
}
