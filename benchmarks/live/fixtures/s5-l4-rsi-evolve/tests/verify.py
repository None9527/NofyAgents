import json
from pathlib import Path
import sys
import unittest


if __name__ == "__main__":
    workspace = Path(__file__).resolve().parents[1]
    sys.path.insert(0, str(workspace))
    tests = unittest.defaultTestLoader.discover(
        str(workspace / "tests"), pattern=sys.argv[1], top_level_dir=str(workspace)
    )
    result = unittest.TextTestRunner(verbosity=2).run(tests)
    print(json.dumps({
        "failed_tests": [] if result.errors or result.skipped else [test.id() for test, _ in result.failures],
        "checks": {"ran": result.testsRun, "errors": len(result.errors), "skipped": len(result.skipped)},
    }))
    sys.exit(0 if result.testsRun and not result.skipped and result.wasSuccessful() else 1)
