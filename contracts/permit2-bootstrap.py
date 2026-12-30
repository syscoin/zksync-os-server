#!/usr/bin/env python3
"""Compile and check a review-only Permit2 manifest without connecting to a chain."""
import argparse
import json
import re
import runpy
import subprocess
from pathlib import Path

frame = runpy.run_path(str(Path(__file__).with_name("frame-bootstrap.py")))
FACTORY, FACTORY_CODE, h = frame["FACTORY"], frame["FACTORY_CODE"], frame["h"]
PERMIT2 = "a9f1e5cd88aa4899b027861837498353857a1f50"
SOLMATE = "8d910d876f51c3b2585c9109409d601f600e68e1"
COMPILER = "0.8.17+commit.8df45f5f"
ADDRESS = bytes.fromhex("000000000022d473030f116ddee9f6b43ac78ba3")
SALT = bytes.fromhex("0000000000000000000000000000000000000000d3af2663da51c10215000000")
INIT_HASH = "0xe2be1e05eedf35dacd66c65c862f8150ff9ab4b6b24b9bbe62be71b6b16cf0f8"
# The constructor caches chain ID and domain in immutable runtime fields.
RUNTIME_HASHES = {
    57: "0x5e1966137955bdfafb8da5de67068ed343825c6edd27a5f30cd8390d06d51fe2",
    5700: "0x97d99bf621f480ac5d946a2a752ebda3b203fd6ef6e816a7f3bdbbf01cb61093",
    5757: "0x9c66d69050f6422eb35187268cc23a90221357c2522d75b5921b204ca81a4037",
}


def compile_permit2(root, solc):
    version = subprocess.check_output([solc, "--version"], text=True)
    if not any(line.startswith("Version: " + COMPILER + ".") for line in version.splitlines()):
        raise ValueError(f"expected solc {COMPILER}")

    def sources(directory, revision, prefix, files):
        # Read committed blobs only. Local edits cannot change the compiler input.
        return {
            prefix + file: {"content": subprocess.check_output(
                ["git", "-C", str(directory), "show", revision + ":" + file], text=True
            )}
            for file in files
        }

    inputs = sources(root, PERMIT2, "", [
        "src/EIP712.sol", "src/Permit2.sol", "src/PermitErrors.sol", "src/AllowanceTransfer.sol",
        "src/SignatureTransfer.sol", "src/interfaces/IEIP712.sol", "src/interfaces/IERC1271.sol",
        "src/interfaces/IAllowanceTransfer.sol", "src/interfaces/ISignatureTransfer.sol",
        "src/libraries/PermitHash.sol", "src/libraries/Allowance.sol", "src/libraries/SignatureVerification.sol",
    ])
    inputs.update(sources(root / "lib/solmate", SOLMATE, "lib/solmate/", [
        "src/tokens/ERC20.sol", "src/utils/SafeTransferLib.sol",
    ]))
    request = {
        "language": "Solidity",
        "sources": inputs,
        "settings": {
            "viaIR": True, "evmVersion": "london", "metadata": {"bytecodeHash": "none"},
            "optimizer": {"enabled": True, "runs": 1000000},
            # Source unit names affect generated code even with metadata hashes disabled.
            "remappings": ["solmate/=lib/solmate/"],
            "outputSelection": {"src/Permit2.sol": {"Permit2": ["evm.bytecode.object"]}},
        },
    }
    output = json.loads(subprocess.check_output([solc, "--standard-json"], input=json.dumps(request).encode()))
    for error in output.get("errors", []):
        if error["severity"] == "error":
            raise ValueError(error["formattedMessage"])
    return bytes.fromhex(output["contracts"]["src/Permit2.sol"]["Permit2"]["evm"]["bytecode"]["object"])


def check_observation(data, chain, domain, k):
    if type(data["chainId"]) is not int or data["chainId"] != chain:
        raise ValueError("wrong chain")
    if not re.fullmatch(r"0x[0-9a-fA-F]{64}", data["blockHash"]):
        raise ValueError("expected block hash")
    codes = data["code"]
    if codes[h(FACTORY)] != h(FACTORY_CODE):
        raise ValueError("missing or mismatched CREATE2 factory")
    code = codes[h(ADDRESS)]
    if not re.fullmatch(r"0x[0-9a-fA-F]{18304}", code) or h(k(bytes.fromhex(code[2:]))) != RUNTIME_HASHES[chain]:
        raise ValueError("missing or mismatched Permit2 runtime")
    if data["domainSeparator"] != domain:
        raise ValueError("mismatched Permit2 domain")
    return {"status": "matches-supplied-snapshot", "blockHash": data["blockHash"]}


def manifest(chain, init, cast, observation=None):
    def k(value):
        return frame["keccak"](cast, value)

    init_hash = k(init)
    if h(init_hash) != INIT_HASH or k(b"\xff" + FACTORY + SALT + init_hash)[-20:] != ADDRESS:
        raise ValueError("noncanonical Permit2 creation bytes or CREATE2 address")
    domain = h(k(
        k(b"EIP712Domain(string name,uint256 chainId,address verifyingContract)")
        + k(b"Permit2") + chain.to_bytes(32, "big") + ADDRESS.rjust(32, b"\x00")
    ))
    return {
        "schema": "pali-permit2-bootstrap-review-v1",
        "deploymentAuthorized": False,
        "chainId": chain,
        "sources": {"Uniswap/permit2": PERMIT2, "solmate": SOLMATE, "solc": COMPILER},
        "prerequisites": {"create2Factory": {"address": h(FACTORY), "runtimeHash": h(k(FACTORY_CODE))}},
        "sharedDeployments": {"permit2": {
            "address": h(ADDRESS), "salt": h(SALT), "initCode": h(init), "initCodeHash": INIT_HASH,
            "runtimeHash": RUNTIME_HASHES[chain], "domainSeparator": domain,
        }},
        "verification": check_observation(observation, chain, domain, k)
        if observation is not None else {"status": "unchecked"},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--permit2", type=Path, required=True, help="local upstream checkout with lib/solmate")
    parser.add_argument("--solc", default="solc")
    parser.add_argument("--cast", default="cast")
    parser.add_argument("--chain-id", type=int, required=True, choices=tuple(RUNTIME_HASHES))
    parser.add_argument("--check-deployed", type=Path, help="require matching offline code and domain snapshot")
    args = parser.parse_args()
    try:
        snapshot = None
        if args.check_deployed:
            snapshot = json.loads(args.check_deployed.read_text())
            if not isinstance(snapshot, dict):
                raise ValueError("expected deployment snapshot object")
        init = compile_permit2(args.permit2, args.solc)
        print(json.dumps(manifest(args.chain_id, init, args.cast, snapshot), indent=2, sort_keys=True))
    except (KeyError, OSError, TypeError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
