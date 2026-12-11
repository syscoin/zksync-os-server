"""Check the V33 Frame fee candidate without repinning the ordinary server."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import tomllib

OS_URL = "https://github.com/syscoin/zksync-os"
CANDIDATE_REV = "854bebf631a37da7fd30811ce3b2b84bc8043423"
CANDIDATE_SOURCE = f"git+{OS_URL}?rev={CANDIDATE_REV}#{CANDIDATE_REV}"
ALIASES = {
    "zk_os_api_0_5_6": "zksync_os_api",
    "zk_os_forward_system_0_5_6": "forward_system",
    "zk_ee_0_5_6": "zk_ee",
    "zk_os_basic_system_0_5_6": "basic_system",
}
MULTIVM_FEATURE = "v33-frame-admission-rehearsal"
RPC_FEATURE = "v33-tank-estimate-fixture"
RPC_VM_FEATURES = ["zk_os_forward_system_0_5_6/dev-frame-vm", "zk_os_api_0_5_6/dev-frame-vm"]


def prepare_overlay(root: Path) -> None:
    deps = tomllib.loads((root / "Cargo.toml").read_text())["workspace"]["dependencies"]
    for alias, package in ALIASES.items():
        entry = deps[alias]
        if (entry["package"], entry["git"], entry["rev"]) != (package, OS_URL, CANDIDATE_REV):
            raise ValueError(f"unexpected V33 source for {alias}; review the candidate pin")

    lock = tomllib.loads((root / "Cargo.lock").read_text())
    pinned = {p["name"] for p in lock["package"] if p.get("source") == CANDIDATE_SOURCE}
    if not set(ALIASES.values()) <= pinned:
        raise ValueError("the server lock does not contain all four V33 aliases")

    # Keep private admission fixtures out of ordinary --all-features builds.
    multivm = root / "lib/multivm/Cargo.toml"
    text = multivm.read_text()
    if "features" in tomllib.loads(text):
        raise ValueError("unexpected multivm feature table; update overlay")
    multivm.write_text(text + f"\n[features]\n{MULTIVM_FEATURE} = []\n")
    rpc = root / "lib/rpc/Cargo.toml"
    text = rpc.read_text()
    if RPC_FEATURE in tomllib.loads(text)["features"] or text.count("[features]\n") != 1:
        raise ValueError("unexpected RPC feature table; update overlay")
    rpc.write_text(text.replace("[features]\n", f"[features]\n{RPC_FEATURE} = {json.dumps(RPC_VM_FEATURES)}\n"))


def assert_resolved(metadata: dict) -> None:
    packages = {p["id"]: p for p in metadata["packages"]}
    aliases = {}
    # The four direct workspace aliases, not a similarly named legacy crate.
    workspace_members = set(metadata["workspace_members"])
    for node in metadata["resolve"]["nodes"]:
        if node["id"] not in workspace_members:
            continue
        for dep in node["deps"]:
            if dep["name"] not in ALIASES:
                continue
            package = packages[dep["pkg"]]
            if package["name"] != ALIASES[dep["name"]] or package["source"] != CANDIDATE_SOURCE:
                raise ValueError(f"{dep['name']} did not resolve to the exact candidate")
            aliases[dep["name"]] = package["name"]
    if aliases != ALIASES:
        raise ValueError("metadata did not resolve all four coordinated V33 aliases")


def main() -> None:
    options = argparse.ArgumentParser(description=__doc__)
    options.add_argument("--prepare-only", action="store_true", help="validate the overlay without compiling it")
    args = options.parse_args()
    checkout = Path(__file__).resolve().parent.parent
    with tempfile.TemporaryDirectory(prefix="v33-frame-fees-") as scratch:
        root = Path(scratch)
        # The V33 rehearsal has no dependency on historical V32 fixture files.
        archive_cmd = ["git", "archive", "--format=tar", "HEAD", "--", ".", ":(exclude)local-chains/v32.0"]
        with subprocess.Popen(archive_cmd, cwd=checkout, stdout=subprocess.PIPE) as archive:
            with tarfile.open(fileobj=archive.stdout, mode="r|") as tar:
                tar.extractall(root, filter="data")
            if archive.wait():
                raise SystemExit("could not archive the Server revision")
        prepare_overlay(root)
        print(f"zkOS fee candidate: {CANDIDATE_REV}", flush=True)
        if args.prepare_only:
            return
        cargo = ["cargo"]
        env = dict(os.environ, CARGO_TARGET_DIR=str(root / "target"),
                   CARGO_PROFILE_TEST_DEBUG="false", ZKSYNC_USE_CUDA_STUBS="true")
        metadata = json.loads(subprocess.check_output(
            cargo + ["metadata", "--locked", "--format-version=1"], cwd=root, env=env,
        ))
        assert_resolved(metadata)
        for package, feature, filter_name in [
            ("zksync_os_multivm", MULTIVM_FEATURE, "frame_fee_admission"),
            ("zksync_os_rpc", RPC_FEATURE, "estimate_tank_fixture"),
        ]:
            subprocess.run(
                cargo + ["test", "--locked", "-p", package, "--features", feature,
                         "--lib", filter_name, "--", "--test-threads=1"],
                cwd=root, env=env, check=True,
            )


if __name__ == "__main__":
    main()
