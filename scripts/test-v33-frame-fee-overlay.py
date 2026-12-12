"""Regression tests for exact candidate selection, with no Cargo downloads."""
import importlib.util
from pathlib import Path
import shutil
import tempfile
import tomllib
import unittest

SPEC = importlib.util.spec_from_file_location(
    "overlay", Path(__file__).with_name("check-v33-frame-fee-overlay.py")
)
overlay = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(overlay)


class OverlayTests(unittest.TestCase):
    TRACKED = ("Cargo.toml", "Cargo.lock", "lib/multivm/Cargo.toml", "lib/rpc/Cargo.toml")

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        checkout = Path(__file__).resolve().parent.parent
        for path in self.TRACKED:
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(checkout / path, self.root / path)

    def test_exact_source_and_legacy_pins_unchanged(self):
        manifest = self.root / "Cargo.toml"
        lock = self.root / "Cargo.lock"
        old_deps = tomllib.loads(manifest.read_text())["workspace"]["dependencies"]
        old_lock = lock.read_text()
        overlay.prepare_overlay(self.root)
        new_deps = tomllib.loads(manifest.read_text())["workspace"]["dependencies"]
        self.assertEqual(set(new_deps), set(old_deps))
        for alias, previous in old_deps.items():
            if alias in overlay.ALIASES:
                self.assertEqual(new_deps[alias], dict(previous, rev=overlay.CANDIDATE_REV))
            else:
                self.assertEqual(new_deps[alias], previous)
        self.assertEqual(
            lock.read_text().replace(overlay.CANDIDATE_REV, overlay.STOCK_REV), old_lock
        )
        for crate, feature in [("multivm", overlay.MULTIVM_FEATURE), ("rpc", overlay.RPC_FEATURE)]:
            source = tomllib.loads((self.root / f"lib/{crate}/Cargo.toml").read_text())
            self.assertIn(feature, source["features"])

    def test_stale_candidate_ref_fails_closed(self):
        manifest = self.root / "Cargo.toml"
        manifest.write_text(manifest.read_text().replace(overlay.STOCK_REV, "9" * 40, 1))
        with self.assertRaisesRegex(ValueError, "unexpected stock V8 source"):
            overlay.prepare_overlay(self.root)

    def test_requires_exact_resolved_source_for_all_four_aliases(self):
        source = f"git+{overlay.OS_URL}?rev={overlay.CANDIDATE_REV}#{overlay.CANDIDATE_REV}"
        packages = [
            {"id": name, "name": name, "source": source}
            for name in overlay.ALIASES.values()
        ]
        deps = [{"name": alias, "pkg": name} for alias, name in overlay.ALIASES.items()]
        metadata = {
            "packages": packages,
            "workspace_members": ["server-test"],
            "resolve": {"nodes": [{"id": "server-test", "deps": deps}]},
        }
        overlay.assert_resolved(metadata)
        packages[-1]["source"] = source.replace(overlay.CANDIDATE_REV, overlay.STOCK_REV)
        with self.assertRaisesRegex(ValueError, "did not resolve to the exact candidate"):
            overlay.assert_resolved(metadata)
        deps.pop()
        with self.assertRaisesRegex(ValueError, "did not resolve all four"):
            overlay.assert_resolved(metadata)

    def test_refuses_partial_lock(self):
        lock = self.root / "Cargo.lock"
        lock.write_text(lock.read_text().replace(overlay.STOCK_REV, "9" * 40))
        with self.assertRaisesRegex(ValueError, "does not contain all four"):
            overlay.prepare_overlay(self.root)


if __name__ == "__main__":
    unittest.main()
