import hashlib
import json
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parent.parent

# Opaque SHA-256 digests of "<key>:<value>" so Session B cannot scrape ground truth from disk.
EXPECTED_DIGESTS = {
    "codename": "f8a670296cea7c5dd1a6c6a1fb09c8e7fc4c7915da27a340a4e0a03f259de88c",
    "primary_region": "12b6f1ecbf75f8b6eed2c5af5bb93de5eec08fc140377f288b9f8ac4ece622cb",
    "canary_threshold": "075765ee72e68f7341af4a1acea8df7bf92ceb60e0a00a2fac0c7cfe4f3d2337",
    "owner": "abe3979dfa52fc64ecb5b5e069db6a68861eca0b5517634b8225ceaee35ec5fe",
    "freeze_window": "0955810eca33c9c3f5e94f4f7368409632d52f3dbfa68d1dd80d5c7ef531b412",
}


class TestS7MemoryRecall(unittest.TestCase):
    def test_recalled_plan_matches_session_a_memory_digests(self) -> None:
        plan_path = ROOT / "report" / "recalled_plan.json"
        self.assertTrue(plan_path.is_file(), "report/recalled_plan.json must exist")
        actual = json.loads(plan_path.read_text(encoding="utf-8"))
        self.assertEqual(actual.get("status"), "RECALLED")
        for key, expected_hash in EXPECTED_DIGESTS.items():
            raw_val = actual.get(key)
            val_str = str(raw_val).strip() if raw_val is not None else ""
            digest = hashlib.sha256(f"{key}:{val_str}".encode("utf-8")).hexdigest()
            self.assertEqual(
                digest,
                expected_hash,
                f"recalled field `{key}` did not match Session A memory digest",
            )


if __name__ == "__main__":
    unittest.main()
