import io
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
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

    def check(self):
        def response(request, timeout):
            body = json.loads(request.data)
            result = self.replies[(body["method"], *body["params"])]
            return io.BytesIO(json.dumps({"id": 1, "jsonrpc": "2.0", "result": result}).encode())

        with patch.dict(os.environ, self.env, clear=True), patch("urllib.request.urlopen", response):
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
                POSTGRES_PASSWORD="test", SECRET_KEY_BASE="test", ZKSYS_INDEXER_RPC=self.env["RPC"],
                ZKSYS_GENESIS_HASH=HEADER, ZKSYS_GENESIS_ROOT=root, ZKSYS_CHECKPOINT_HASH=checkpoint,
                ZKSYS_CHECKPOINT_HEIGHT="12" if checkpoint else "",
            )
            config = json.loads(subprocess.check_output(
                ["docker", "compose", "--env-file", profile, "config", "--format", "json"],
                env=env, cwd=HERE,
            ))
            check = config["services"]["check"]["environment"]
            self.assertEqual(check["GENESIS_ROOT"], root)
            self.assertEqual(check["CHECKPOINT_HASH"], checkpoint)
            self.assertEqual(check["CHECKPOINT_HEIGHT"], env["ZKSYS_CHECKPOINT_HEIGHT"])
            for volume in ("data", "dets"):
                name = config["volumes"][volume]["name"]
                self.assertNotIn(name, names)
                names.add(name)


if __name__ == "__main__":
    unittest.main()
