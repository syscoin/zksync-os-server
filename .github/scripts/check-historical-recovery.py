"""Run upstream signature recovery controls against the exact server build artifacts."""

import json
import subprocess
import tempfile
import tomllib
from pathlib import Path


def main():
    with open("Cargo.lock", "rb") as lock:
        packages = tomllib.load(lock)["package"]
    lanes = {}
    for package in packages:
        name = package["name"]
        source = package.get("source", "")
        # The v0.4 adapter is the only platform crate used by historical lanes.
        if name == "crypto" or (name == "airbender-crypto" and source.endswith("#38a465a2570c9d57285223cd6dde14d3c24fd361")):
            git_url, revision = source.rsplit("#", 1)
            lanes[f"{git_url}#{name}@{package['version']}"] = revision
    if len(lanes) != 5:
        raise ValueError(f"Expected five historical consumers, found {lanes}")

    command = ["cargo", "test", "--locked", "-p", "zksync_os_server", "--lib",
               "--no-run", "--message-format=json"]
    artifacts = {}
    native_paths = set()
    with subprocess.Popen(command, stdout=subprocess.PIPE, text=True) as build:
        for line in build.stdout:
            message = json.loads(line)
            if message["reason"] == "build-script-executed":
                native_paths.update(message["linked_paths"])
            if message["reason"] != "compiler-artifact":
                continue
            package_id = message["package_id"]
            if package_id in lanes and "secp256k1-static-context" in message["features"]:
                for artifact in message["filenames"]:
                    if artifact.endswith(".rlib"):
                        artifacts[package_id] = Path(artifact)
        if build.wait():
            raise RuntimeError("Server test compilation failed")
    if artifacts.keys() != lanes.keys():
        raise ValueError(f"Missing server artifacts for {lanes.keys() - artifacts.keys()}")

    with tempfile.TemporaryDirectory() as directory:
        main_rs = Path(directory) / "main.rs"
        executable = Path(directory) / "recovery"
        rustc = ["rustc", "--edition=2024", str(main_rs), "-o", str(executable)]
        calls = []
        for index, (package_id, artifact) in enumerate(sorted(artifacts.items())):
            alias = f"historical_{index}"
            rustc.extend(["--extern", f"{alias}={artifact}", "-L", f"dependency={artifact.parent}"])
            calls.append(f'{alias}::secp256k1::ecrecover_test(); println!("passed {lanes[package_id]}");')
        for path in sorted(native_paths):
            rustc.extend(["-L", path])
        main_rs.write_text("fn main() {\n" + "\n".join(calls) + "\n}\n")
        subprocess.run(rustc, check=True)
        subprocess.run([executable], check=True)


if __name__ == "__main__":
    main()
