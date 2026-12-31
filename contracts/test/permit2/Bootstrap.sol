// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

interface Permit2Vm {
    function chainId(uint256 id) external;
    function envBytes(string calldata key) external returns (bytes memory);
    function toString(bytes calldata value) external pure returns (string memory);
    function writeFile(string calldata name, string calldata value) external;
}

interface Domain {
    function DOMAIN_SEPARATOR() external view returns (bytes32);
}

contract Permit2BootstrapTest {
    Permit2Vm constant VM = Permit2Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant FACTORY = 0x4e59b44847b379578588920cA78FbF26c0B4956C;
    address constant PERMIT2 = 0x000000000022D473030F116dDEE9F6B43aC78BA3;

    function rehearse(uint256 chain, string memory name) private {
        VM.chainId(chain);
        require(PERMIT2.code.length == 0);
        (bool ok, bytes memory result) = FACTORY.call(VM.envBytes("PERMIT2_CREATE2_INPUT"));
        require(ok && keccak256(result) == keccak256(abi.encodePacked(PERMIT2)));
        bytes32 domain = Domain(PERMIT2).DOMAIN_SEPARATOR();
        VM.writeFile(string.concat(name, ".factory"), VM.toString(FACTORY.code));
        VM.writeFile(string.concat(name, ".runtime"), VM.toString(PERMIT2.code));
        VM.writeFile(string.concat(name, ".domain"), VM.toString(abi.encode(domain)));
    }

    function testNEVM() external {
        rehearse(57, "57");
    }

    function testTanenbaum() external {
        rehearse(5700, "5700");
    }

    function testZkSYS() external {
        rehearse(5757, "5757");
    }
}
