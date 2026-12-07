// SPDX-License-Identifier: MIT
// CREATE2 commits to the implementation, its runtime hash, and the initial owner commitment.
object "PaliFrameAccountProxy" {
    code {
        let end := datasize("PaliFrameAccountProxy")
        if iszero(eq(codesize(), add(end, 96))) { revert(0, 0) }
        codecopy(0, end, 96)
        let implementation := mload(0)
        let expectedHash := mload(32)
        let commitment := mload(64)
        if or(shr(160, implementation), iszero(extcodesize(implementation))) { revert(0, 0) }
        if or(iszero(eq(extcodehash(implementation), expectedHash)), iszero(commitment)) { revert(0, 0) }

        sstore(0, commitment)
        // The high marker keeps every normal rollover a rewrite of an existing slot.
        sstore(1, shl(128, 1))

        // ERC-1167 runtime. The target is embedded in PUSH20 with no upgrade or admin slot.
        mstore(0, shl(176, 0x363d3d373d3d3d363d73))
        mstore(10, shl(96, implementation))
        mstore(30, shl(136, 0x5af43d82803e903d91602b57fd5bf3))
        return(0, 45)
    }
}
