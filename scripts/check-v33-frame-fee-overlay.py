"""Verify the locked V33 host dependencies and exercise the 5757 fee profile."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import tomllib

OS_URL = "https://github.com/syscoin/zksync-os"
CANDIDATE_REV = "062f5ae9e9629b8177c3b6e0d07fef5336d92215"
CANDIDATE_SOURCE = f"git+{OS_URL}?rev={CANDIDATE_REV}#{CANDIDATE_REV}"
ALIASES = {
    "zk_os_api_0_5_6": "zksync_os_api",
    "zk_os_forward_system_0_5_6": "forward_system",
    "zk_ee_0_5_6": "zk_ee",
    "zk_os_basic_system_0_5_6": "basic_system",
}
MULTIVM_FEATURE = "zk_os_api_0_5_6/zksys-5757"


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
        def run(*args):
            subprocess.run(cargo + ["test", "--locked", *args], cwd=root, env=env, check=True)

        env.update(RUST_MIN_STACK=str(64 << 20),
                   PALI_FRAME_FIXTURE=str(root / "lib/multivm/tests/fixtures/pali-5757-prepaid.bin"))
        run("-p", "zksync_os_multivm", "-p", "zksync_os_server", "-p", "zksync_os_mempool",
            "-p", "zksync_os_network", "--features", MULTIVM_FEATURE, "--lib", "--", "--include-ignored",
            "frame_fee_admission", "replay_profile_tests", "frame_holds",
            "sender_snapshot_separates_pending_and_queued_transactions",
            "canonical_replays_only_advance_the_registered_chain",
            "batcher::direct_poda::tests", "batcher::direct_range::tests",
            "prover_api::direct_receipts::tests", "direct_finality_tests")
        run("-p", "zksync_os_rpc", "--features", MULTIVM_FEATURE,
            "--lib", "--", "--include-ignored", "--test-threads=1", "estimate_tank", "sandbox::",
            "simulate_block_overrides_reject_beacon_withdrawals")
        run("-p", "zksync_os_server", "--features", MULTIVM_FEATURE,
            "--example", "ordinary_private_fixture", "rpc_reads_only_applied_blocks_while_the_wal_is_ahead")
        run("-p", "zksync_os_network", "--test", "e2e", "--", "--test-threads=1",
            "canonical_record_rejects_unselected_context_and_local_archive_tags",
            "streams_exact_canonical_frame_to_external_node",
            "external_node_rejects_untrusted_replay_peer_before_requesting_data")


if __name__ == "__main__":
    main()
