"""Rebuild the 5757 token and gas tank offline with Foundry and a cached Solidity 0.8.28.

    python3 scripts/check-v33-prepaid-tank.py ../zksync-os ../pali-wallet ../era-contracts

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
TOKEN_ADMIN = "0x622a54Ea3a123127cA5fe8B98DE90E957471093A"


def source(repo, rev, path):
    return subprocess.check_output(["git", "show", f"{rev}:{path}"], cwd=repo, text=True)


def cast(*args):
    return subprocess.check_output(["cast", *args], text=True).strip()


def keccak(data):
    return cast("keccak", "0x" + data.hex())


def build(era):
    contracts = ("ZkSysProxyAdmin", "SyscoinZKSYSToken", "ZkSysCreate2ProxyBytecode", "ZkSysGasTank")
    libs = era.resolve() / "lib"
    with tempfile.TemporaryDirectory() as tmp:
        src = Path(tmp) / "src/zksys"
        src.mkdir(parents=True)
        for name in contracts:
            (src / f"{name}.sol").write_text(source(ROOT, SERVER, f"contracts/src/zksys/{name}.sol"))
        subprocess.run([
            "forge", "build", "--offline", "--use", "0.8.28", "--via-ir", "--optimize", "true",
            "--optimizer-runs", "200", "--no-metadata", "--evm-version", "prague",
            "--extra-output", "storageLayout", "--quiet",
            "-R", f"@openzeppelin/contracts-v4/={libs}/openzeppelin-contracts-v4/contracts/",
            "-R", f"@openzeppelin/contracts-upgradeable-v4/={libs}/openzeppelin-contracts-upgradeable-v4/contracts/",
        ], cwd=tmp, stdout=subprocess.DEVNULL, check=True)
        return {n: json.loads((Path(tmp) / f"out/{n}.sol/{n}.json").read_text()) for n in contracts}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("os", type=Path, help="zkOS clone containing the Server Cargo revision")
    parser.add_argument("pali", type=Path, help="Pali checkout to qualify")
    parser.add_argument("era", type=Path, help="Era checkout with its OpenZeppelin v4 submodules")
    args = parser.parse_args()
    deployment = source(ROOT, SERVER, "scripts/gateway-launch/zksys-l2-bootstrap.sh")
    pins = dict(re.findall(r"^(ARACHNID_CREATE2_DEPLOYER|PUBLISHED_GAS_TANK_\w+)=(0x\w+)$",
                           deployment, re.M))
    factory = pins["ARACHNID_CREATE2_DEPLOYER"].lower()
    salts = dict(re.findall(r"normalize_bytes32_env ZKSYS_L2_(\w+)_SALT (0x[0-9a-f]{64})", deployment))

    factory_code = re.search(r"^ARACHNID_CREATE2_RUNTIME=0x(\w+)$", deployment, re.M)[1]
    if f"ARACHNID_CREATE2_RUNTIME_HASH={keccak(bytes.fromhex(factory_code))}" not in deployment:
        raise SystemExit("Unexpected factory runtime")
    pali = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=args.pali, text=True).strip()
    account = source(args.pali, pali, "source/wallet/eip8141NativeAccount.mjs")
    if re.search(r"NATIVE_ACCOUNT_FACTORY\s*=\s*'(0x\w+)'", account)[1].lower() != factory:
        raise SystemExit("Pali factory mismatch")

    artifacts = build(args.era)

    def derive(key, contract, arguments="0x"):
        init_hash = keccak(bytes.fromhex(artifacts[contract]["bytecode"]["object"][2:] + arguments[2:]))
        preimage = bytes.fromhex("ff" + factory[2:] + salts[key][2:] + init_hash[2:])
        return "0x" + keccak(preimage)[-40:], init_hash

    # Both the ProxyAdmin owner and the initializer affect CREATE2, even with unchanged runtime code.
    admin, _ = derive("PROXY_ADMIN", "ZkSysProxyAdmin", cast("abi-encode", "f(address)", TOKEN_ADMIN))
    logic, _ = derive("TOKEN_IMPL", "SyscoinZKSYSToken")
    init = cast("calldata", "initialize(string,string,uint8,address)", "ZKSYS", "ZKSYS", "18", TOKEN_ADMIN)
    proxy_args = cast("abi-encode", "f(address,address,bytes)", logic, admin, init)
    token, _ = derive("TOKEN_PROXY", "ZkSysCreate2ProxyBytecode", proxy_args)
    artifact = artifacts["ZkSysGasTank"]
    slots = [(s["slot"], s["type"]) for s in artifact["storageLayout"]["storage"]]
    if slots != [("0", "t_mapping(t_address,t_uint256)"), ("1", "t_uint256")]:
        raise SystemExit("Unexpected credit or totalCredits layout")
    [ctor] = [entry for entry in artifact["abi"] if entry["type"] == "constructor"]
    if [arg["type"] for arg in ctor["inputs"]] != ["address"]:
        raise SystemExit("Expected a single immutable token address")
    constructor = bytes.fromhex(token[2:]).rjust(32, b"\0")
    address, init_hash = derive("GAS_TANK", "ZkSysGasTank", "0x" + constructor.hex())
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
    wallet = source(args.pali, pali, "source/wallet/nativeFrameFunding.mjs")
    if re.findall(r"0x[0-9a-f]{40,64}", wallet) != [address, digest]:
        raise SystemExit("Pali Frame funding profile mismatch")
    print(json.dumps(dict(source=SERVER, factory=factory, salt=salts["GAS_TANK"], token=token, init_hash=init_hash,
                          token_admin=TOKEN_ADMIN, proxy_admin=admin, token_implementation=logic,
                          address=address, runtime_hash=digest, os=rev, pali=pali), indent=2))


if __name__ == "__main__":
    main()
