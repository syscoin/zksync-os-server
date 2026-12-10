"""Check the V33 Frame fee candidate without repinning the ordinary server."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import tomllib

OS_URL = "https://github.com/syscoin/zksync-os"
STOCK_REV = "2b7a82e741f85c31ea46587174d046cddf0b326c"
# zkOS #31, V33 tank-first Frame execution and paid fees.
CANDIDATE_REV = "d093bc08aab366e7dd1015229c441d8bf040ec12"
TOOLCHAIN = "nightly-2026-08-09"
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
    manifest = root / "Cargo.toml"
    raw = manifest.read_text()
    deps = tomllib.loads(raw)["workspace"]["dependencies"]
    for alias, package in ALIASES.items():
        entry = deps[alias]
        if (entry["package"], entry["git"], entry["rev"]) != (package, OS_URL, STOCK_REV):
            raise ValueError(f"unexpected stock V8 source for {alias}; review the candidate pin")
        raw, replaced = re.subn(
            rf'^(?P<prefix>{alias}\s*=\s*\{{[^\n]*\brev\s*=\s*"){STOCK_REV}"',
            rf'\g<prefix>{CANDIDATE_REV}"', raw, flags=re.MULTILINE,
        )
        if replaced != 1:
            raise ValueError(f"cannot stage an exact overlay for {alias}")
    manifest.write_text(raw)

    # Only rewrite source identities. Cargo's --locked check refuses any
    # unreviewed dependency-graph change rather than updating the resolver.
    lockfile = root / "Cargo.lock"
    raw = lockfile.read_text()
    source_prefix = f"git+{OS_URL}?rev="
    old_source = f"{source_prefix}{STOCK_REV}#{STOCK_REV}"
    new_source = f"{source_prefix}{CANDIDATE_REV}#{CANDIDATE_REV}"
    old_packages = {
        p["name"] for p in tomllib.loads(raw)["package"] if p.get("source") == old_source
    }
    if not set(ALIASES.values()) <= old_packages:
        raise ValueError("the ordinary server lock does not contain all four V8 aliases")
    raw = raw.replace(old_source, new_source)
    # Dependency references in Cargo.lock encode a rev selector without the
    # trailing commit hash. The exact repo/rev prevents touching legacy lanes.
    raw = raw.replace(f"{source_prefix}{STOCK_REV}", f"{source_prefix}{CANDIDATE_REV}")
    lockfile.write_text(raw)

    # Do not advertise these features to ordinary --all-features CI. They
    # compile against, and may be enabled only with, this matched V8 source.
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
    expected = f"git+{OS_URL}?rev={CANDIDATE_REV}#{CANDIDATE_REV}"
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
            if package["name"] != ALIASES[dep["name"]] or package["source"] != expected:
                raise ValueError(f"{dep['name']} did not resolve to the exact candidate")
            aliases[dep["name"]] = package["name"]
    if aliases != ALIASES:
        raise ValueError("metadata did not resolve all four coordinated V8 aliases")


def main() -> None:
    options = argparse.ArgumentParser(description=__doc__)
    options.add_argument("--prepare-only", action="store_true", help="validate the overlay without compiling it")
    args = options.parse_args()
    checkout = Path(__file__).resolve().parent.parent
    with tempfile.TemporaryDirectory(prefix="v33-frame-fees-") as scratch:
        root = Path(scratch)
        # Only the committed checkout enters the disposable workspace.
        with subprocess.Popen(["git", "archive", "--format=tar", "HEAD"], cwd=checkout, stdout=subprocess.PIPE) as archive:
            with tarfile.open(fileobj=archive.stdout, mode="r|") as tar:
                tar.extractall(root, filter="data")
            if archive.wait():
                raise SystemExit("could not archive the Server revision")
        prepare_overlay(root)
        print(f"zkOS fee candidate: {CANDIDATE_REV}", flush=True)
        if args.prepare_only:
            return
        cargo = ["cargo", f"+{TOOLCHAIN}"]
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
