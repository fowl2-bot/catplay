"""No-browser negative tests for the compiled SPA asset integrity gate."""
import importlib.util
import json
from pathlib import Path
import shutil
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("compiled_spa_smoke", HERE / "compiled-spa-smoke.py")
module = importlib.util.module_from_spec(SPEC)
assert SPEC.loader
SPEC.loader.exec_module(module)


class CompiledAssetsTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="catplay-spa-test-")
        self.addCleanup(self.tmp.cleanup)
        self.assets = Path(self.tmp.name) / "assets"
        shutil.copytree(HERE / "dist", self.assets)

    def test_manifest_and_identity_variants(self):
        manifest, assets = module.read_assets(self.assets)
        self.assertEqual(set(manifest["assets"]), {"/admin.html", next(x for x in manifest["assets"] if x.endswith(".js"))})
        self.assertEqual(len(assets), 6)
        module.check_firmware_assets(self.assets, manifest, assets)

    def test_modified_compressed_variant_rejected(self):
        manifest, _ = module.read_assets(self.assets)
        name = next(x for x in manifest["assets"] if x.endswith(".js"))
        path = self.assets / (name[1:] + ".br")
        path.write_bytes(path.read_bytes() + b"injected")
        with self.assertRaises(AssertionError):
            module.read_assets(self.assets)

    def test_replaced_firmware_manifest_rejected(self):
        manifest, assets = module.read_assets(self.assets)
        pin = self.assets / "asset-manifest.json"
        data = json.loads(pin.read_text())
        data["assets"]["/admin.html"]["identity"]["size"] += 1
        pin.write_text(json.dumps(data))
        with self.assertRaises(AssertionError):
            module.check_firmware_assets(self.assets, manifest, assets)

    def test_unexpected_extra_asset_rejected(self):
        (self.assets / "unexpected.js").write_text("alert('unexpected')")
        with self.assertRaises(AssertionError):
            module.read_assets(self.assets)

    def test_missing_or_renamed_js_rejected(self):
        manifest, _ = module.read_assets(self.assets)
        js = next(name for name in manifest["assets"] if name.endswith(".js"))
        (self.assets / js[1:]).unlink()
        with self.assertRaises(FileNotFoundError):
            module.read_assets(self.assets)


if __name__ == "__main__":
    unittest.main()
