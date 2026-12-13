"""Rebuild the 5757 gas tank offline with Foundry and a cached Solidity 0.8.28.

    python3 scripts/check-v33-prepaid-tank.py ../zksync-os ../pali-wallet

The Server clone must contain the V32 commit below. No RPC or deployment is used.
The token is the existing transparent proxy, not its implementation address.
"""
import argparse
import json
from pathlib import Path
import re
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
SERVER = "58c4e54d39bc2edb0ad36faf1bd7b1e054e96f3e"
PALI = "26ea783ea9df8e56ecb8c7b6b566d852dcfa707a"
TOKEN = "0x6ebb170f69d886916d9ee9e585ce39e626cbc35d"


def source(repo, rev, path):
    return subprocess.check_output(["git", "show", f"{rev}:{path}"], cwd=repo, text=True)


def keccak(data):
    return subprocess.check_output(["cast", "keccak", "0x" + data.hex()], text=True).strip()


def build():
    # Compile only the standalone contract so Gateway and its imports stay out of V33.
    with tempfile.TemporaryDirectory() as tmp:
        src = Path(tmp) / "src/zksys/ZkSysGasTank.sol"
        src.parent.mkdir(parents=True)
        src.write_text(source(ROOT, SERVER, "contracts/src/zksys/ZkSysGasTank.sol"))
        subprocess.run([
            "forge", "inspect", "ZkSysGasTank", "bytecode", "--offline", "--use", "0.8.28",
            "--root", tmp, "--via-ir", "--optimize", "true", "--optimizer-runs", "200",
            "--no-metadata", "--evm-version", "prague", "--extra-output", "storageLayout",
        ], cwd=tmp, stdout=subprocess.DEVNULL, check=True)
        return json.loads((Path(tmp) / "out/ZkSysGasTank.sol/ZkSysGasTank.json").read_text())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("os", type=Path, help="zkOS clone containing the Server Cargo revision")
    parser.add_argument("pali", type=Path, help="Pali clone containing the qualified signer")
    args = parser.parse_args()
    deployment = source(ROOT, SERVER, "scripts/gateway-launch/zksys-l2-bootstrap.sh")
    pins = dict(re.findall(r"^(ARACHNID_CREATE2_DEPLOYER|PUBLISHED_GAS_TANK_\w+)=(0x\w+)$",
                           deployment, re.M))
    factory = pins["ARACHNID_CREATE2_DEPLOYER"].lower()
    salt = b"zksys-gas-tank".ljust(32, b"\0")
    if f"ZKSYS_L2_GAS_TANK_SALT 0x{salt.hex()}" not in deployment:
        raise SystemExit("Unexpected CREATE2 salt")

    factory_code = re.search(r"^ARACHNID_CREATE2_RUNTIME=0x(\w+)$", deployment, re.M)[1]
    if f"ARACHNID_CREATE2_RUNTIME_HASH={keccak(bytes.fromhex(factory_code))}" not in deployment:
        raise SystemExit("Unexpected factory runtime")
    account = source(args.pali, PALI, "source/wallet/eip8141NativeAccount.mjs")
    if re.search(r"NATIVE_ACCOUNT_FACTORY\s*=\s*'(0x\w+)'", account)[1].lower() != factory:
        raise SystemExit("Pali factory mismatch")

    artifact = build()
    slots = [(s["slot"], s["type"]) for s in artifact["storageLayout"]["storage"]]
    if slots != [("0", "t_mapping(t_address,t_uint256)"), ("1", "t_uint256")]:
        raise SystemExit("Unexpected credit or totalCredits layout")
    [ctor] = [entry for entry in artifact["abi"] if entry["type"] == "constructor"]
    if [arg["type"] for arg in ctor["inputs"]] != ["address"]:
        raise SystemExit("Expected a single immutable token address")
    constructor = bytes.fromhex(TOKEN[2:]).rjust(32, b"\0")
    init_hash = keccak(bytes.fromhex(artifact["bytecode"]["object"][2:]) + constructor)
    address = "0x" + keccak(b"\xff" + bytes.fromhex(factory[2:]) + salt + bytes.fromhex(init_hash[2:]))[-40:]
    if (init_hash, address) != (pins["PUBLISHED_GAS_TANK_INIT_CODE_HASH"], pins["PUBLISHED_GAS_TANK_ADDRESS"]):
        raise SystemExit("Unexpected constructor, init code or CREATE2 address")

    code = artifact["deployedBytecode"]
    runtime = bytearray.fromhex(code["object"][2:])
    [refs] = code["immutableReferences"].values()
    for ref in refs:
        start = ref["start"]
        if ref["length"] != 32 or runtime[start:start + 32] != bytes(32):
            raise SystemExit("Unexpected immutable token reference")
        runtime[start:start + 32] = constructor
    digest = keccak(runtime)
    if digest != pins["PUBLISHED_GAS_TANK_RUNTIME_HASH"]:
        raise SystemExit("Unexpected deployed runtime")
    if runtime != bytes.fromhex((ROOT / "lib/rpc/src/fixtures/zk_sys_tank.hex").read_text()):
        raise SystemExit("Server RPC fixture mismatch")

    deps = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["dependencies"]
    rev = deps["zk_os_api_0_5_6"]["rev"]
    profile = source(args.os, rev, "basic_bootloader/src/bootloader/transaction/rlp_encoded/frame_wire/profile.rs")
    for name, expected in [("ADDRESS", address), ("RUNTIME_HASH", digest)]:
        data = re.search(rf"pub const ZKSYS_GAS_TANK_{name}: .*?= \[([^]]+)\];", profile)[1]
        if bytes(int(b, 16) for b in data.split(",") if b.strip()) != bytes.fromhex(expected[2:]):
            raise SystemExit(f"zkOS {name} mismatch")
    wallet = source(args.pali, PALI, "source/wallet/nativeFrameFunding.mjs")
    if re.findall(r"0x[0-9a-f]{40,64}", wallet) != [address, digest]:
        raise SystemExit("Pali Frame funding profile mismatch")
    print(json.dumps(dict(source=SERVER, factory=factory, salt="0x" + salt.hex(), token=TOKEN, init_hash=init_hash,
                          address=address, runtime_hash=digest, os=rev, pali=PALI), indent=2))


if __name__ == "__main__":
    main()
