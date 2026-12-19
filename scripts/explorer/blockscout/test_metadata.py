import contextlib
import importlib.util
import io
import os
from pathlib import Path
import unittest
from unittest.mock import patch

import check


HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("publisher", HERE / "publish-token-metadata.py")
publisher = importlib.util.module_from_spec(spec)
spec.loader.exec_module(publisher)
ROOT = "0x" + "22" * 32
BLOCK = "0x" + "33" * 32
KEY = "ab" * 32


class MetadataTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(os.environ, dict(
            CHAIN_ID="57057", GENESIS_ROOT=ROOT, CHECKPOINT_HEIGHT="12", CHECKPOINT_HASH=BLOCK,
        ), clear=True))
        self.history = self.enterContext(patch.object(check, "verify_history", return_value=204))
        self.enterContext(patch.object(publisher, "request", self.api))
        self.output = self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        self.posts = []
        self.version = "v12.1.0"
        self.chain = 57057
        self.hash = BLOCK
        self.manifest = dict(
            chain_id=57057, genesis_root=ROOT, checkpoint_height=12, checkpoint_hash=BLOCK,
            blockscout_revision=publisher.REVISION, tokens=[
                dict(symbol="USDC", address="0x" + "11" * 20, decimals=6,
                     icon_url="https://bridge-zk.tanenbaum.io/usdc-logo.png"),
                dict(symbol="ZKSYS", address="0x" + "22" * 20, decimals=18,
                     icon_url="https://explorer-zk.tanenbaum.io/branding-assets/zksys-token-icon.svg"),
            ])
        self.index()

    def index(self):
        self.rows = {t["address"]: dict(address_hash=t["address"], type="ERC-20", symbol=t["symbol"],
                                      decimals=str(t["decimals"]), name=t["symbol"], icon_url=None)
                     for t in self.manifest["tokens"]}

    def api(self, path, payload=None):
        if path == "v2/config/backend-version":
            return {"backend_version": self.version}
        if path == "eth-rpc":
            self.assertEqual(payload["method"], "eth_chainId")
            return dict(jsonrpc="2.0", id=1, result=hex(self.chain))
        if path == "v2/blocks/12":
            return dict(height=12, hash=self.hash)
        if path.startswith("v2/tokens/"):
            return self.rows[path.split("/")[-1]].copy()
        self.assertEqual(path, "v2/import/token-info")
        self.posts.append(payload)
        self.assertEqual(payload["api_key"], KEY)
        self.assertIsNone(payload["token_name"])
        self.assertIsNone(payload["token_symbol"])
        self.rows[payload["token_address"]]["icon_url"] = payload["icon_url"]
        return {"message": "Success"}

    def test_read_only_then_import_and_repeat(self):
        publisher.publish(self.manifest)
        self.assertEqual(self.posts, [])
        self.assertEqual(self.output.getvalue().count("needs-import"), 2)
        publisher.publish(self.manifest, KEY)
        publisher.publish(self.manifest, KEY)
        self.assertEqual(len(self.posts), 2)
        self.assertEqual(self.output.getvalue().count("already-current"), 2)
        self.assertNotIn(KEY, self.output.getvalue())

    def test_5757_requires_tank_proxy_and_matching_icon(self):
        os.environ["CHAIN_ID"] = "5757"
        self.manifest["chain_id"] = self.chain = 5757
        token = self.manifest["tokens"].pop()
        self.manifest["tokens"] = [token]
        with self.assertRaises(SystemExit):
            publisher.publish(self.manifest, KEY)
        token["icon_url"] = token["icon_url"].replace("tanenbaum.io", "syscoin.org")
        with self.assertRaises(SystemExit):
            publisher.publish(self.manifest, KEY)
        self.assertEqual(self.posts, [])
        token["address"] = "0x6EBb170f69D886916D9ee9E585CE39E626CbC35d"
        self.index()
        publisher.publish(self.manifest, KEY)
        self.assertEqual(len(self.posts), 1)

    def test_reject_wrong_history_or_identity_before_import(self):
        for field, value in (("chain_id", 5757), ("genesis_root", BLOCK), ("checkpoint_height", 0),
                             ("checkpoint_hash", ROOT), ("blockscout_revision", "old"), ("tokens", [])):
            with self.subTest(field=field), self.assertRaises(SystemExit):
                publisher.publish({**self.manifest, field: value}, KEY)
        for field, value in (("version", "v9.0.2"), ("chain", 5757), ("hash", ROOT)):
            with patch.object(self, field, value), self.assertRaises(SystemExit):
                publisher.publish(self.manifest, KEY)
        for key in ("", "bad", KEY + "0"):
            with self.assertRaises(SystemExit):
                publisher.publish(self.manifest, key)
        second = self.manifest["tokens"][1]
        with patch.dict(second, address=self.manifest["tokens"][0]["address"]), self.assertRaises(SystemExit):
            publisher.publish(self.manifest, KEY)
        with patch.dict(self.rows[second["address"]], decimals="6"), self.assertRaises(SystemExit):
            publisher.publish(self.manifest, KEY)
        self.history.return_value = 409
        with self.assertRaises(SystemExit):
            publisher.publish(self.manifest, KEY)
        self.assertEqual(self.posts, [])

    def test_no_retries_on_ambiguous_import_or_unchanged_icon(self):
        for failure in (TimeoutError, None):
            writes = []

            def broken(path, payload=None):
                if path != "v2/import/token-info":
                    return self.api(path, payload)
                writes.append(path)
                if failure:
                    raise failure(KEY)
                return {"message": "Success"}

            with patch.object(publisher, "request", broken), self.assertRaises(failure or SystemExit):
                publisher.publish(self.manifest, KEY)
            self.assertEqual(len(writes), 1)
            self.assertNotIn(KEY, self.output.getvalue())

    def test_publisher_matches_build(self):
        self.assertIn("revision=" + publisher.REVISION, (HERE / "build-backend.sh").read_text().splitlines())
        image = f"local/zksys-blockscout:12.1.0-v33-{publisher.REVISION[:12]}"
        self.assertIn(f"image: {image}", (HERE / "compose.yaml").read_text())
        guide = (HERE / "README.md").read_text()
        self.assertIn(image, guide)
        self.assertIn(f"https://github.com/syscoin/zksys-blockscout/commit/{publisher.REVISION}", guide)
        self.assertIn(publisher.REVISION, (HERE / "TOKEN-METADATA.md").read_text())
        self.assertTrue((HERE / "assets/zksys-token-icon.svg").is_file())
