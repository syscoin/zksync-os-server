#!/usr/bin/env python3
"""Emit a review-only manifest for the zkSYS V33 Frames account infrastructure."""
import argparse
import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent
FACTORY = bytes.fromhex("4e59b44847b379578588920ca78fbf26c0b4956c")
FACTORY_CODE = bytes.fromhex(
    "7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe0"
    "3601600081602082378035828234f58015156039578182fd5b8082525050506014600cf3"
)


def h(value):
    return "0x" + value.hex()


def keccak(cast, value):
    result = subprocess.check_output([cast, "keccak", h(value)], text=True).strip()
    if len(result) != 66 or not result.startswith("0x"):
        raise ValueError("cast returned an invalid Keccak-256 digest")
    return bytes.fromhex(result[2:])


def compile_evm(solc, relative_path):
    source = ROOT / relative_path
    request = {
        "language": "Yul" if source.suffix == ".yul" else "Solidity",
        # This basename and these settings match the pinned reference fixture.
        "sources": {source.name: {"content": source.read_text()}},
        "settings": {
            "optimizer": {"enabled": True},
            "evmVersion": "cancun",
            "outputSelection": {
                "*": {"*": ["evm.bytecode.object", "evm.deployedBytecode.object"]}
            },
        },
    }
    output = json.loads(
        subprocess.check_output(
            [solc, "--standard-json"], input=json.dumps(request).encode()
        )
    )
    for diagnostic in output.get("errors", []):
        if diagnostic["severity"] == "error":
            raise ValueError(diagnostic["formattedMessage"])
    evm = output["contracts"][source.name][source.stem]["evm"]
    code = bytes.fromhex(evm["bytecode"]["object"])
    runtime = bytes.fromhex(evm.get("deployedBytecode", {}).get("object", ""))
    if not code:
        raise ValueError(f"missing creation code for {source.name}")
    return code, runtime


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--solc", default="solc")
    parser.add_argument("--cast", default="cast")
    args = parser.parse_args()
    compiler = subprocess.check_output([args.solc, "--version"], text=True)
    if not any(line.startswith("Version: 0.8.28+commit.7893614a.") for line in compiler.splitlines()):
        parser.error("the reference Solidity compiler 0.8.28+commit.7893614a is required")

    def k(value):
        return keccak(args.cast, value)

    impl, runtime = compile_evm(args.solc, "yul/pali/PaliFrameAccount.yul")
    proxy, _ = compile_evm(args.solc, "yul/pali/PaliFrameAccountProxy.yul")
    recovery, _ = compile_evm(args.solc, "src/pali/PaliFrameRecovery.sol")
    if not runtime:
        raise ValueError("missing Frame implementation runtime")
    salt = bytes(32)
    impl_address = k(b"\xff" + FACTORY + salt + k(impl))[-20:]
    runtime_hash = k(runtime)
    template = proxy + impl_address.rjust(32, b"\x00") + runtime_hash

    # This is wallet infrastructure only. The separately reviewed protocol
    # genesis, verifier and settlement contracts are NOT generated here.
    print(json.dumps({
        "schema": "zksys-v33-frame-bootstrap-review-v1",
        "deploymentAuthorized": False,
        "chainId": 5757,
        "settlementChainId": 57,
        "prerequisites": {
            "create2Factory": {"address": h(FACTORY), "runtimeHash": h(k(FACTORY_CODE))},
            "nativeShrincsProofVerifier": "0x0000000000000000000000000000000000000102",
        },
        "sharedDeployments": {
            "frameAccountImplementation": {
                "address": h(impl_address),
                "salt": h(salt),
                "initCode": h(impl),
                "initCodeHash": h(k(impl)),
                "runtimeHash": h(runtime_hash),
            }
        },
        "perAccount": {
            "frameAccount": {
                "initCodePrefix": h(template),
                "initCodePrefixHash": h(k(template)),
                "append": "initialOwnerCommitment:bytes32",
            },
            "guardianRecovery": {
                "initCodePrefix": h(recovery),
                "constructor": "constructor(address,address[],uint256,uint48,uint48)",
            },
        },
    }, indent=2))


if __name__ == "__main__":
    main()
