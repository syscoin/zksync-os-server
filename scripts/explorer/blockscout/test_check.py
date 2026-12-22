import io
from http.server import HTTPServer
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile
import threading
import unittest
from unittest.mock import patch


HERE = Path(__file__).resolve().parent
HEADER = "0x" + "11" * 32
ROOT = "0x" + "22" * 32
CHECKPOINT = "0x" + "33" * 32
OTHER = "0x" + "44" * 32


class IdentityTests(unittest.TestCase):
    def setUp(self):
        self.env = dict(
            RPC="http://example.invalid", CHAIN_ID="5757", GENESIS_HASH=HEADER,
            GENESIS_ROOT=ROOT, CHECKPOINT_HEIGHT="12", CHECKPOINT_HASH=CHECKPOINT,
        )
        self.replies = {
            ("eth_chainId",): hex(5757),
            ("eth_getBlockByNumber", "0x0", False): {"hash": HEADER},
            ("zks_getGenesis",): {"genesis_root": ROOT},
            ("eth_getBlockByNumber", "finalized", False): {"number": "0xf"},
            ("eth_getBlockByNumber", "0xc", False): {"number": "0xc", "hash": CHECKPOINT},
        }

    def response(self, request, timeout):
        self.assertEqual(request.full_url, self.env["RPC"])
        body = json.loads(request.data)
        result = self.replies[(body["method"], *body["params"])]
        if isinstance(result, Exception):
            raise result
        return io.BytesIO(json.dumps({"id": 1, "jsonrpc": "2.0", "result": result}).encode())

    def check(self):
        with patch.dict(os.environ, self.env, clear=True), patch("urllib.request.urlopen", self.response):
            runpy.run_path(str(HERE / "check.py"), run_name="__main__")

    def test_matching_history(self):
        self.check()

    def test_same_header_different_allocations(self):
        self.replies[("zks_getGenesis",)] = {"genesis_root": OTHER}
        with self.assertRaisesRegex(SystemExit, "GENESIS_ROOT"):
            self.check()

    def test_same_genesis_different_history(self):
        self.replies[("eth_getBlockByNumber", "0xc", False)]["hash"] = OTHER
        with self.assertRaisesRegex(SystemExit, "CHECKPOINT_HASH"):
            self.check()

    def test_checkpoint_must_be_finalized_and_present(self):
        self.env["CHECKPOINT_HEIGHT"] = "16"
        with self.assertRaisesRegex(SystemExit, "finalized"):
            self.check()
        self.env["CHECKPOINT_HEIGHT"] = "12"
        self.replies[("eth_getBlockByNumber", "0xc", False)] = None
        with self.assertRaisesRegex(SystemExit, "Missing"):
            self.check()

    def test_checkpoint_free_bootstrap_requires_finalized_height_zero(self):
        self.env.update(CHECKPOINT_HEIGHT="", CHECKPOINT_HASH="")
        with self.assertRaisesRegex(SystemExit, "CHECKPOINT_HEIGHT"):
            self.check()
        self.replies[("eth_getBlockByNumber", "finalized", False)] = {"number": "0x0"}
        self.check()
        self.env["CHECKPOINT_HASH"] = CHECKPOINT
        with self.assertRaisesRegex(SystemExit, "CHECKPOINT_HEIGHT"):
            self.check()

    def test_pins_are_required_and_nonzero(self):
        for name in ("GENESIS_HASH", "GENESIS_ROOT", "CHECKPOINT_HASH"):
            for value in ("", "0x123", "0x" + "00" * 32):
                with self.subTest(name=name, value=value), patch.dict(self.env, {name: value}):
                    with self.assertRaisesRegex(SystemExit, name):
                        self.check()

    def test_direct_backend_rechecks_each_start_before_migration(self):
        with (patch.dict(os.environ, self.env), patch("urllib.request.urlopen", self.response),
              tempfile.TemporaryDirectory() as tmp):
            handler = runpy.run_path(str(HERE / "check.py"))["HistoryCheck"]
            server = self.enterContext(HTTPServer(("127.0.0.1", 0), handler))
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            self.addCleanup(thread.join)
            self.addCleanup(server.shutdown)
            fake = Path(tmp) / "bin/blockscout"
            fake.parent.mkdir()
            fake.write_text('#!/bin/sh\necho "$*"\n')
            fake.chmod(0o755)

            def start(**changes):
                env = dict(os.environ, ETHEREUM_JSONRPC_HTTP_URL=self.env["RPC"],
                           ETHEREUM_JSONRPC_TRACE_URL=self.env["RPC"])
                env.update(changes)
                # Map only the Docker service address to the in-process verifier.
                return subprocess.run([
                    "sh", "-c",
                    f'curl() {{ command curl --disable --connect-to check:8080:127.0.0.1:{server.server_port} "$@"; }}; . "$1"',
                    "test", str(HERE / "start-backend.sh"),
                ], cwd=tmp, env=env, capture_output=True, text=True, timeout=5)

            def rejected(**changes):
                result = start(**changes)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")

            expected = "eval Elixir.Explorer.ReleaseTasks.create_and_migrate()\nstart\n"
            first = start()
            self.assertEqual(first.returncode, 0, first.stderr)
            self.assertEqual(first.stdout, expected)
            rejected(CHECKPOINT_HASH=OTHER)
            rejected(ETHEREUM_JSONRPC_TRACE_URL="http://other.invalid")
            rejected(ETHEREUM_JSONRPC_HTTP_URL="http://other.invalid",
                     ETHEREUM_JSONRPC_TRACE_URL="http://other.invalid")
            checkpoint = ("eth_getBlockByNumber", "0xc", False)
            self.replies[checkpoint]["hash"] = OTHER
            rejected()
            self.replies[checkpoint] = ConnectionError("RPC offline")
            rejected()
            self.replies[checkpoint] = {"number": "0xc", "hash": CHECKPOINT}
            self.assertEqual(start().stdout, expected)
            self.env.update(CHECKPOINT_HEIGHT="", CHECKPOINT_HASH="")
            os.environ.update(self.env)
            self.replies[("eth_getBlockByNumber", "finalized", False)] = {"number": "0x0"}
            self.assertEqual(start().stdout, expected)
            self.replies[("eth_getBlockByNumber", "finalized", False)] = {"number": "0x1"}
            rejected()

    @unittest.skipUnless(shutil.which("docker"), "needs Docker Compose")
    def test_compose_isolates_both_volumes(self):
        if subprocess.run(["docker", "compose", "version"], capture_output=True).returncode:
            self.skipTest("needs Docker Compose")
        names = set()
        for profile, root, checkpoint in (
            ("mainnet.env", ROOT, CHECKPOINT), ("testnet.env", ROOT, CHECKPOINT),
            ("mainnet.env", OTHER, CHECKPOINT), ("mainnet.env", ROOT, OTHER),
            ("mainnet.env", ROOT, ""),
        ):
            env = {k: v for k, v in os.environ.items() if not k.startswith(("COMPOSE_", "ZKSYS_"))}
            env.update(
                ZKSYS_COMPILER_SSH_ADDR="ssh://compiler@runner.invalid", ZKSYS_COMPILER_SSH_DIR="/test/compiler",
                POSTGRES_PASSWORD="test", SECRET_KEY_BASE="test", ZKSYS_INDEXER_RPC=self.env["RPC"],
                ZKSYS_GENESIS_HASH=HEADER, ZKSYS_GENESIS_ROOT=root, ZKSYS_CHECKPOINT_HASH=checkpoint,
                ZKSYS_CHECKPOINT_HEIGHT="12" if checkpoint else "",
            )
            config = json.loads(subprocess.check_output(
                ["docker", "compose", "--env-file", profile, "config", "--format", "json"],
                env=env, cwd=HERE,
            ))
            check = config["services"]["check"]["environment"]
            backend = config["services"]["backend"]
            revision = next(line.split("=", 1)[1] for line in (HERE / "build-backend.sh").read_text().splitlines()
                            if line.startswith("revision="))
            self.assertRegex(revision, r"^[0-9a-f]{40}$")
            self.assertEqual(backend["image"], f"local/zksys-blockscout:12.1.0-v33-{revision[:12]}")
            self.assertEqual(backend["pull_policy"], "never")
            self.assertEqual(backend["entrypoint"], ["/bin/sh", "/start-backend.sh"])
            self.assertEqual(backend["restart"], "unless-stopped")
            self.assertNotIn("ports", config["services"]["check"])
            for key, value in check.items():
                self.assertEqual(backend["environment"][key], value)
            for key in ("ETHEREUM_JSONRPC_HTTP_URL", "ETHEREUM_JSONRPC_TRACE_URL"):
                self.assertEqual(backend["environment"][key], check["RPC"])
            self.assertEqual(check["GENESIS_ROOT"], root)
            self.assertEqual(check["CHECKPOINT_HASH"], checkpoint)
            self.assertEqual(check["CHECKPOINT_HEIGHT"], env["ZKSYS_CHECKPOINT_HEIGHT"])
            for volume in ("data", "dets"):
                name = config["volumes"][volume]["name"]
                self.assertNotIn(name, names)
                names.add(name)


if __name__ == "__main__":
    unittest.main()
