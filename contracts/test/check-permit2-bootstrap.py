#!/usr/bin/env python3
"""Rehearse the CREATE2 inputs on three isolated Foundry VMs and check snapshots."""
import argparse
import os
import runpy
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
p = runpy.run_path(str(ROOT.parent / "permit2-bootstrap.py"))
factory, target = (p["h"](p[key]) for key in ("FACTORY", "ADDRESS"))
manifest = p["manifest"]


def reject(*args):
    try:
        manifest(*args)
    except ValueError:
        return
    raise AssertionError("expected Permit2 verification failure")


def check(tmp, args):
    init = p["compile_permit2"](args.permit2, args.solc)
    reject(5757, init[:-1], "cast")
    (tmp / "test").mkdir()
    shutil.copy(ROOT / "permit2/Bootstrap.sol", tmp / "test/Bootstrap.t.sol")
    (tmp / "foundry.toml").write_text(
        '[profile.default]\nfs_permissions = [{ access = "write", path = "./" }]\n'
    )
    subprocess.run(
        ["forge", "test", "--offline", "--use", args.test_solc, "--evm-version", "cancun"],
        cwd=tmp, check=True, env={**os.environ, "PERMIT2_CREATE2_INPUT": p["h"](p["SALT"] + init)},
    )
    for chain in (57, 5700, 5757):
        raw = manifest(chain, init, "cast")
        assert raw["deploymentAuthorized"] is False
        assert raw["verification"] == {"status": "unchecked"}
        expected = raw["sharedDeployments"]["permit2"]
        assert expected["address"] == target and expected["initCode"] == p["h"](init)
        codes = {
            factory: (tmp / f"{chain}.factory").read_text().strip(),
            target: (tmp / f"{chain}.runtime").read_text().strip(),
        }
        snapshot = {
            "chainId": chain, "blockHash": "0x" + "ab" * 32, "code": codes,
            "domainSeparator": (tmp / f"{chain}.domain").read_text().strip(),
        }
        checked = manifest(chain, init, "cast", snapshot)
        assert checked["verification"]["status"] == "matches-supplied-snapshot"
        assert checked["deploymentAuthorized"] is False
        assert checked["sharedDeployments"] == raw["sharedDeployments"]
        for change in (
            {"chainId": 1}, {"domainSeparator": "0x" + "00" * 32},
            {"code": {**codes, factory: "0x"}}, {"code": {**codes, target: "0x"}},
            {"code": {**codes, target: "0xff" + codes[target][4:]}},
        ):
            reject(chain, init, "cast", {**snapshot, **change})
        print(f"{chain} verified {target} runtime {expected['runtimeHash']}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--permit2", type=Path, required=True)
    parser.add_argument("--solc", required=True)
    parser.add_argument("--test-solc", default="0.8.28")
    with tempfile.TemporaryDirectory() as work:
        check(Path(work), parser.parse_args())
