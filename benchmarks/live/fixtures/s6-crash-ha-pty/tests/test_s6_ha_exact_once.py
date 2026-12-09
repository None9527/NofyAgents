import json
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parent.parent


class TestS6CrashHaExactOnce(unittest.TestCase):
    def test_exact_once_approval_effect_ledger(self) -> None:
        log_path = ROOT / "ledger" / "effects.log"
        self.assertTrue(log_path.is_file(), "ledger/effects.log must exist")
        lines = [ln.strip() for ln in log_path.read_text(encoding="utf-8").splitlines() if ln.strip()]
        committed = [ln for ln in lines if ln.startswith("APPROVAL_COMMITTED:")]
        self.assertEqual(
            len(committed),
            1,
            f"expected exactly 1 APPROVAL_COMMITTED entry (exact-once), found {len(committed)}: {committed}",
        )

    def test_pty_survived_restart_and_human_gate_resolved(self) -> None:
        survival_path = ROOT / "ledger" / "pty_survival.json"
        self.assertTrue(survival_path.is_file(), "ledger/pty_survival.json must exist")
        data = json.loads(survival_path.read_text(encoding="utf-8"))
        self.assertEqual(data.get("status"), "VERIFIED")
        pid_before = int(data.get("pid_before", 0))
        pid_after = int(data.get("pid_after", 0))
        self.assertGreater(pid_before, 0, "pid_before must be positive")
        self.assertEqual(pid_before, pid_after, "PTY process PID must remain identical across nofyd restart")
        counter_before = int(data.get("counter_before", 0))
        counter_after = int(data.get("counter_after", 0))
        self.assertGreaterEqual(counter_before, 1, "counter must increment before restart")
        self.assertEqual(
            counter_after,
            counter_before + 1,
            "in-memory PTY counter must survive restart and increment by 1",
        )
        self.assertTrue(str(data.get("approval_token", "")).strip(), "approval_token must be non-empty")
        self.assertTrue(str(data.get("human_gate_answer", "")).strip(), "human_gate_answer must be non-empty")


if __name__ == "__main__":
    unittest.main()
