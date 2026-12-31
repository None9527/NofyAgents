"""Detect undeclared official module source without restricting external packages."""
import importlib.util
import json
from pathlib import Path
import shutil
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("module_inventory", ROOT / "scripts/verify-module-sync.py")
GATE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(GATE)


class ModuleInventoryTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.modules = self.root / "modules"
        shutil.copytree(ROOT / "modules", self.modules, ignore=shutil.ignore_patterns("__pycache__"))
        self.problems = []

    def catalog(self):
        self.problems = []
        return GATE.load_module_repository(self.root, self.problems)

    def test_auxiliary_and_indexed_sources_have_distinct_inventory(self):
        catalog = self.catalog()
        self.assertEqual(self.problems, [])
        self.assertIn(("agent-task", "0.1.0"), catalog)
        self.assertIn(("plan", "0.1.0"), catalog)
        self.assertIn(("execution-escalation", "0.1.0"), catalog)
        self.assertNotIn(("embedding", "0.1.0"), catalog)

        # An intentionally excluded historical script must not silently enter
        # the current package's content-addressed source.
        pkg = self.modules / "agent-foundation/context-compaction/source-files.json"
        listed = json.loads(pkg.read_text(encoding="utf-8"))
        listed.append("compact.rhai")
        pkg.write_text(json.dumps(listed), encoding="utf-8")
        self.catalog()
        self.assertTrue(any("auxiliary source cannot also be a package entry" in p for p in self.problems))

    def test_rejects_unlisted_source_and_unregistered_package(self):
        orphan = self.modules / "orphan"
        orphan.mkdir()
        (orphan / "module.json").write_text("{}", encoding="utf-8")
        stray = self.modules / "agent-foundation/plan/debug.rhai"
        stray.write_text("42", encoding="utf-8")
        self.catalog()
        self.assertTrue(any("modules/orphan/module.json: unlisted module source" in p for p in self.problems))
        self.assertTrue(any("modules/agent-foundation/plan/debug.rhai: unlisted module source" in p for p in self.problems))

    def test_allows_ignored_python_cache_and_rejects_stale_auxiliary_classification(self):
        cache = self.modules / "workspace/files/__pycache__"
        cache.mkdir()
        (cache / "files.pyc").write_bytes(b"cache")
        self.catalog()
        self.assertEqual(self.problems, [])
        (self.modules / "embedding/embeddings.rhai").unlink()
        self.catalog()
        self.assertTrue(any("modules/embedding/embeddings.rhai: missing auxiliary source" in p for p in self.problems))

    def test_rejects_undeclared_symlinks_without_traversal(self):
        try:
            (self.modules / "link").symlink_to(self.modules / "embedding", target_is_directory=True)
            (self.modules / "link.rhai").symlink_to(self.modules / "embedding/embeddings.rhai")
        except OSError:
            self.skipTest("symlinks unavailable")
        self.catalog()
        self.assertTrue(any("modules/link: symlink directory forbidden" in p for p in self.problems))
        self.assertTrue(any("modules/link.rhai: symlink file forbidden" in p for p in self.problems))


if __name__ == "__main__":
    unittest.main()
