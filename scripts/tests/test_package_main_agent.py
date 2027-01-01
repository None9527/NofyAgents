"""Offline distribution assembly and module-sync gate tests."""
import importlib.util
import json
from pathlib import Path
import shutil
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "package-main-agent.py"
spec = importlib.util.spec_from_file_location("package_main_agent", SCRIPT)
pkg = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pkg)


class DistributionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "repo"
        self.root.mkdir()
        self.out = self.root.parent / "bundle"
        self.cli = self.root.parent / "cli"
        self.host = self.root.parent / "host"
        self.cli.write_bytes(b"fixture cli bytes")
        self.host.write_bytes(b"fixture host bytes")
        for name in ("LICENSE", "THIRD-PARTY-NOTICES"):
            (self.root / name).write_text("fixture notice")
        self.put("modules/module-repository.json", {"format": "nofy.module-repository/v1", "packages": ["main"]})
        self.put("modules/main/module.json", {"format": "nofy.module-package/v1", "name": "delegate", "version": "0.2.0"})
        self.put("modules/main/source-files.json", ["source-files.json", "module.json"])
        names = ["source-files.json", "project.json", "preset.json", "settings.json", "settings.schema.json"]
        for name in names:
            self.put(pkg.PRESET + "/" + name, names if name == "source-files.json" else {})
        (self.root / ".env").write_text("private")
        (self.root / "modules/main/credentials.json").write_text("private")

    def put(self, path, data):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(json.dumps(data))

    def build(self):
        return pkg.assemble(self.root, self.out, self.cli, self.host, "0.1.0-test", "linux-x86_64-gnu")

    def test_roundtrip_and_allowlist(self):
        self.build()
        self.assertEqual(pkg.verify(self.out)["version"], "0.4.0")
        self.assertEqual(pkg.read_json(self.out / "presets/index.json"), pkg.preset_registry(pkg.MAIN_AGENT, "main-agent"))
        self.assertFalse((self.out / "presets/omni").exists())
        self.assertFalse((self.out / ".env").exists())
        self.assertFalse((self.out / "modules/main/credentials.json").exists())
        self.assertTrue((self.out / "LICENSE").exists())

    def test_historical_format_is_not_a_second_packaging_rail(self):
        self.build()
        # Model the old packaging format with fixture bytes. The current packager
        # must not maintain a second verification path for a historical product.
        old_preset = self.out / pkg.PRESET
        old_preset.rename(self.out / "presets/omni")
        registry_path = self.out / "presets/index.json"
        registry_path.write_text(json.dumps(pkg.preset_registry({"id": "omni", "version": "0.1.0"}, "omni")), encoding="utf-8")
        inventory_path = self.out / "inventory.json"
        inventory = pkg.read_json(inventory_path)
        inventory["version"] = "0.2.0"
        inventory["files"] = sorted(path.replace("presets/main-agent/", "presets/omni/") for path in inventory["files"])
        inventory_path.write_text(json.dumps(inventory), encoding="utf-8")
        manifest = {"format": "nofy.sha256-manifest/v1", "files": {
            path: {"sha256": pkg.digest(self.out / path), "size": (self.out / path).stat().st_size,
                   "executable": bool((self.out / path).stat().st_mode & 0o111)}
            for path in sorted(inventory["files"] + ["inventory.json"])}}
        (self.out / pkg.MANIFEST).write_text(json.dumps(manifest), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "original packager"):
            pkg.verify(self.out)

    def test_refuses_overwrite(self):
        self.build()
        with self.assertRaises(ValueError):
            self.build()

    def test_missing_binary_does_not_create_output(self):
        self.host.unlink()
        with self.assertRaises(OSError):
            self.build()
        self.assertFalse(self.out.exists())

    def test_tamper(self):
        self.build()
        (self.out / "bin/nofy").write_bytes(b"tampered")
        with self.assertRaisesRegex(ValueError, "checksum"):
            pkg.verify(self.out)

    def test_extra_file(self):
        self.build()
        (self.out / "unexpected").write_text("bad")
        with self.assertRaisesRegex(ValueError, "unexpected"):
            pkg.verify(self.out)

    def test_missing_file(self):
        self.build()
        (self.out / "bin/nofyd").unlink()
        with self.assertRaises(ValueError):
            pkg.verify(self.out)

    def test_source_escape(self):
        for escape in ("../outside", "/absolute", "C:/drive", "a\\b", "a//b", "./module.json", "credentials.json"):
            with self.subTest(escape=escape):
                self.put("modules/main/source-files.json", ["source-files.json", "module.json", escape])
                with self.assertRaises(ValueError):
                    self.build()
                self.assertFalse(self.out.exists())

    def test_symlink_input_and_output(self):
        original = self.host
        link = self.root.parent / "link"
        try:
            link.symlink_to(original)
        except OSError:
            self.skipTest("symlinks unavailable")
        self.host = link
        with self.assertRaises(ValueError):
            self.build()
        self.host = original
        self.out.symlink_to(self.root, target_is_directory=True)
        with self.assertRaises(ValueError):
            self.build()

    def test_symlink_in_bundle(self):
        self.build()
        path = self.out / "bin/nofy"
        path.unlink()
        try:
            path.symlink_to(self.cli)
        except OSError:
            self.skipTest("symlinks unavailable")
        with self.assertRaises(ValueError):
            pkg.verify(self.out)

    def test_shipped_declarations_with_fixture_binaries(self):
        self.root = SCRIPT.parents[1]
        if not (self.root / pkg.PRESET).exists():
            self.skipTest("composable preset not created yet")
        self.build()
        self.assertGreater(len(pkg.verify(self.out)["packages"]), 1)

    def test_windows_names(self):
        pkg.assemble(self.root, self.out, self.cli, self.host, "0.1.0", "windows-x86_64")
        self.assertTrue((self.out / "bin/nofy.exe").exists())
        pkg.verify(self.out)


SYNC_SCRIPT = Path(__file__).resolve().parents[1] / "verify-module-sync.py"
sync_spec = importlib.util.spec_from_file_location("verify_module_sync", SYNC_SCRIPT)
sync_mod = importlib.util.module_from_spec(sync_spec)
sync_spec.loader.exec_module(sync_mod)


class ModuleSyncGateTests(unittest.TestCase):
    def setUp(self):
        self.repo = Path(__file__).resolve().parents[2]

    def _copy_minimal_repo(self, dest: Path):
        shutil.copytree(
            self.repo / "modules",
            dest / "modules",
            ignore=shutil.ignore_patterns("__pycache__", "*.pyc"),
        )
        shutil.copytree(
            self.repo / "presets/main-agent",
            dest / "presets/main-agent",
            ignore=shutil.ignore_patterns("__pycache__", "*.pyc", ".nofy-module-packages"),
        )
        shutil.copytree(self.repo / "crates/nofy-agent-host/examples", dest / "crates/nofy-agent-host/examples")
        sf_path = dest / "presets/main-agent/source-files.json"
        listed = [
            entry
            for entry in json.loads(sf_path.read_text(encoding="utf-8"))
            if not entry.startswith(".nofy-module-packages/")
        ]
        sf_path.write_text(json.dumps(sorted(listed), indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        (dest / "presets/index.json").write_text(
            json.dumps(
                {
                    "format": "nofy.preset-registry/v1",
                    "default": {"id": "main-agent", "version": "0.3.23"},
                    "presets": [
                        {
                            "id": "main-agent",
                            "version": "0.3.23",
                            "path": "main-agent",
                            "status": "source-template",
                        }
                    ],
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )

    def test_shipped_repository_passes_module_sync_gate(self):
        problems, summary = sync_mod.verify_all(self.repo)
        self.assertEqual(problems, [], problems)
        self.assertEqual(summary["repository_packages"], 18)
        self.assertEqual(summary["main_agent_module_imports"], 15)
        self.assertGreaterEqual(summary["main_agent_source_files"], 9)

    def test_embedded_model_example_drift_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            self._copy_minimal_repo(root)
            path = root / "crates/nofy-agent-host/examples/system.json"
            doc = json.loads(path.read_text(encoding="utf-8"))
            protocol = next(mod for mod in doc["system"]["modules"] if mod["reference"]["id"] == "protocol-code")
            protocol["config"]["bundle"]["files"]["parameters.schema.json"] += "\n "
            path.write_text(json.dumps(doc, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
            problems, summary = sync_mod.verify_all(root)
            self.assertTrue(any("system.json: embedded model protocol differs" in p for p in problems), problems)
            self.assertEqual(summary["embedded_model_examples"], 7)

    def test_embedded_model_example_cannot_restore_retired_codec(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            self._copy_minimal_repo(root)
            path = root / "crates/nofy-agent-host/examples/system.json"
            doc = json.loads(path.read_text(encoding="utf-8"))
            protocol = next(mod for mod in doc["system"]["modules"] if mod["factory"] == "resource.model_protocol")
            protocol["config"]["native_codec"] = "chat_completions_v1"
            path.write_text(json.dumps(doc, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
            problems, summary = sync_mod.verify_all(root)
            self.assertTrue(any("system.json: embedded model protocol must use" in p for p in problems), problems)
            self.assertEqual(summary["embedded_model_examples"], 7)

    def test_official_model_script_cannot_reenter_repository(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            self._copy_minimal_repo(root)
            retired = root / "modules/models/chat-completions/common.rhai"
            retired.write_text("// retired", encoding="utf-8")
            problems, _ = sync_mod.verify_all(root)
            self.assertTrue(any("retired official model protocol scripts" in p for p in problems), problems)

    def test_clean_fixture_passes_and_rejects_retired_artifacts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            self._copy_minimal_repo(root)
            problems, summary = sync_mod.verify_all(root)
            self.assertEqual(problems, [], problems)
            self.assertEqual(summary["repository_packages"], 18)
            self.assertEqual(summary["main_agent_module_imports"], 15)

            # 1. Retired presets/coding directory re-entering git.
            (root / "presets/coding").mkdir(parents=True)
            problems, _ = sync_mod.verify_all(root)
            self.assertTrue(any("presets/coding" in p for p in problems), problems)
            shutil.rmtree(root / "presets/coding")

            # A second official identity must not quietly re-enter the registry.
            idx = root / "presets/index.json"
            registry = json.loads(idx.read_text(encoding="utf-8"))
            registry["presets"].append({"id": "omni", "version": "0.1.0", "path": "omni", "status": "source-template"})
            idx.write_text(json.dumps(registry), encoding="utf-8")
            problems, _ = sync_mod.verify_all(root)
            self.assertTrue(any("exactly one canonical" in p for p in problems), problems)
            registry["presets"].pop()
            idx.write_text(json.dumps(registry), encoding="utf-8")

            # 2. Frozen JSON blobs re-entering presets/main-agent/.nofy-module-packages.
            frozen_dir = root / "presets/main-agent/.nofy-module-packages"
            frozen_dir.mkdir(parents=True)
            (frozen_dir / ("a" * 64 + ".json")).write_text("{}", encoding="utf-8")
            problems, _ = sync_mod.verify_all(root)
            self.assertTrue(any("presets/main-agent/.nofy-module-packages" in p for p in problems), problems)
            shutil.rmtree(frozen_dir)

            # 3. Retired coding entry re-entering presets/index.json.
            idx_path = root / "presets/index.json"
            idx = json.loads(idx_path.read_text(encoding="utf-8"))
            idx["presets"].append({"id": "coding", "version": "0.1.0", "path": "coding"})
            idx_path.write_text(json.dumps(idx, indent=2) + "\n", encoding="utf-8")
            problems, _ = sync_mod.verify_all(root)
            self.assertTrue(any("presets/index.json" in p and "coding" in p for p in problems), problems)
            idx["presets"].pop()
            idx_path.write_text(json.dumps(idx, indent=2) + "\n", encoding="utf-8")

            # 4. Retired Omni manual mirror copies re-entering docs/manual/.
            (root / "docs/manual").mkdir(parents=True)
            for mirror in ("omni-agent.md", "omni-agent-prompt.md", "omni-agent-files.md"):
                mirror_path = root / "docs/manual" / mirror
                mirror_path.write_text("mirror copy\n", encoding="utf-8")
                problems, _ = sync_mod.verify_all(root)
                self.assertTrue(any(mirror in p for p in problems), problems)
                mirror_path.unlink()

    def test_gate_detects_import_drift_unknown_package_stray_file_and_schema_issues(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            self._copy_minimal_repo(root)

            # 1. Source drift between modules/ and presets/main-agent/preset.json digest.
            target = root / "modules/workspace/files/rules.md"
            target.write_text(target.read_text(encoding="utf-8") + "\ndrift\n", encoding="utf-8")
            problems, _ = sync_mod.verify_all(root)
            self.assertTrue(any("digest drifted" in p for p in problems), problems)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            self._copy_minimal_repo(root)

            # 2. Unresolvable package reference in presets/main-agent/preset.json.
            preset_path = root / "presets/main-agent/preset.json"
            preset = json.loads(preset_path.read_text(encoding="utf-8"))
            preset["system"]["module_imports"]["files"]["name"] = "nonexistent-pkg"
            preset_path.write_text(json.dumps(preset, indent=2) + "\n", encoding="utf-8")
            problems, _ = sync_mod.verify_all(root)
            self.assertTrue(any("not found in modules/" in p for p in problems), problems)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            self._copy_minimal_repo(root)

            # 3. Stray unlisted file in presets/main-agent.
            (root / "presets/main-agent/stray.txt").write_text("unlisted", encoding="utf-8")
            problems, _ = sync_mod.verify_all(root)
            self.assertTrue(any("unlisted in source-files.json" in p for p in problems), problems)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            self._copy_minimal_repo(root)

            # 4. Bare object schema and > JS_MAX_SAFE_INT budget cap.
            schema_path = root / "presets/main-agent/settings.schema.json"
            schema = json.loads(schema_path.read_text(encoding="utf-8"))
            schema["properties"]["process_tree"] = {"type": "object"}
            schema["properties"]["budget"]["properties"]["max_steps"]["maximum"] = 18446744073709551615
            schema_path.write_text(json.dumps(schema, indent=2) + "\n", encoding="utf-8")
            problems, _ = sync_mod.verify_all(root)
            self.assertTrue(any("process_tree" in p and "nested 'properties'" in p for p in problems), problems)
            self.assertTrue(any("JS safe integer" in p for p in problems), problems)


if __name__ == "__main__":
    unittest.main()
