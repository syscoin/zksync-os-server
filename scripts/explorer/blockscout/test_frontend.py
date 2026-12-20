import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import unittest


HERE = Path(__file__).resolve().parent
PALI_WALLET_ID = "981ee0b205893921cdb52c94070acedd39283e911de238c478652dedf0e1d76d"
PROFILES = {
    "mainnet.env": ("5757", "zkSYS", "SYS", "syscoin.org", "57", "explorer-blockbook.syscoin.org"),
    "testnet.env": ("57057", "zkTanenbaum", "TSYS", "tanenbaum.io", "5700", "explorer-blockbook-dev.syscoin.org"),
}


def frontend(profile, project_id=None):
    env = {key: os.environ[key] for key in ("PATH", "HOME", "DOCKER_CONFIG") if key in os.environ}
    env.update(
        POSTGRES_PASSWORD="test", SECRET_KEY_BASE="test", ZKSYS_INDEXER_RPC="http://private.invalid",
        ZKSYS_GENESIS_HASH="0x" + "11" * 32, ZKSYS_GENESIS_ROOT="0x" + "22" * 32,
    )
    if project_id is not None:
        env["ZKSYS_WALLET_CONNECT_PROJECT_ID"] = project_id
    config = json.loads(subprocess.check_output(
        ["docker", "compose", "--env-file", profile, "config", "--format", "json"],
        env=env, cwd=HERE,
    ))
    return config["services"]["frontend"]


def pin(component, name):
    source = (HERE / f"build-{component}.sh").read_text()
    return re.search(rf"^{name}=([0-9a-f]{{40}})$", source, re.MULTILINE).group(1)


class ExplorerBuildTests(unittest.TestCase):
    def test_images_share_the_fee_contract(self):
        backend = pin("backend", "revision")
        self.assertEqual(pin("frontend", "revision"), backend)
        tree = pin("frontend", "tree")
        compose = (HERE / "compose.yaml").read_text()
        self.assertIn(f"local/zksys-blockscout:12.1.0-v33-{backend[:12]}", compose)
        self.assertIn(f"local/zksys-frontend:2.13.1-{tree[:12]}", compose)


@unittest.skipUnless(shutil.which("docker"), "needs Docker Compose")
class FrontendTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if subprocess.run(["docker", "compose", "version"], capture_output=True).returncode:
            raise unittest.SkipTest("needs Docker Compose")

    def test_branding_and_direct_settlement(self):
        for profile, (chain, name, symbol, domain, nevm, utxo) in PROFILES.items():
            with self.subTest(profile=profile):
                env = frontend(profile)["environment"]
                self.assertEqual(env["NEXT_PUBLIC_NETWORK_ID"], chain)
                self.assertEqual(env["NEXT_PUBLIC_NETWORK_MULTIPLE_GAS_CURRENCIES"], "true")
                self.assertEqual(env["NEXT_PUBLIC_NETWORK_NAME"], name)
                self.assertEqual(env["NEXT_PUBLIC_NETWORK_CURRENCY_NAME"], symbol)
                self.assertEqual(env["NEXT_PUBLIC_NETWORK_CURRENCY_SYMBOL"], symbol)
                self.assertEqual(env["NEXT_PUBLIC_NETWORK_CURRENCY_DECIMALS"], "18")
                self.assertEqual(env["NEXT_PUBLIC_NETWORK_RPC_URL"], f"https://rpc-zk.{domain}")
                self.assertEqual(env["NEXT_PUBLIC_APP_HOST"], f"explorer-zk.{domain}")
                self.assertEqual(env["NEXT_PUBLIC_PROMOTE_BLOCKSCOUT_IN_TITLE"], "false")
                self.assertNotIn("NEXT_PUBLIC_WEB3_WALLETS", env)
                self.assertNotEqual(env.get("NEXT_PUBLIC_HIDE_INDEXING_ALERT_INT_TXS"), "true")
                groups = json.loads(env["NEXT_PUBLIC_FOOTER_LINKS"])
                links = {link["text"]: link["url"] for group in groups for link in group["links"]}
                self.assertEqual(links, {
                    "Website": "https://syscoin.org",
                    "X": "https://x.com/syscoin",
                    "Discord": "https://discord.gg/syscoin",
                    "Contribute": "https://github.com/syscoin",
                    f"NEVM ({nevm})": f"https://explorer.{domain}",
                    "UTXO": f"https://{utxo}",
                })

    def test_pali_is_featured_and_walletconnect_is_opt_in(self):
        for profile in PROFILES:
            for project_id in (None, "ab" * 16, ""):
                with self.subTest(profile=profile, project_id=project_id):
                    env = frontend(profile, project_id)["environment"]
                    self.assertEqual(env["NEXT_PUBLIC_WALLET_CONNECT_PROJECT_ID"], project_id or "")
                    self.assertEqual(
                        json.loads(env["NEXT_PUBLIC_WALLET_CONNECT_FEATURED_WALLET_IDS"]), [PALI_WALLET_ID]
                    )
                    self.assertNotIn("NEXT_PUBLIC_WALLET_CONNECT_INCLUDE_WALLET_IDS", env)


if __name__ == "__main__":
    unittest.main()
