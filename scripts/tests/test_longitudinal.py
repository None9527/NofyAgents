import sys
from pathlib import Path
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from live_eval.longitudinal import ARMS, FAMILIES, build_cases, ordered_arms, score_expected, summarize
from live_eval.longitudinal_runner import successful_memory_writes
from live_eval.longitudinal_rsi import profile_for_longitudinal_data, deployment_cases
from live_eval.snapshot_distillation import task_cases, build_profile, snapshot_text, digest
from live_eval.campaign_boundary import sealed_pair_complete


class LongitudinalTest(unittest.TestCase):
    def test_frozen_chronological_manifest(self):
        cases = build_cases()
        self.assertEqual(cases, build_cases())
        self.assertEqual(len(cases), 30)
        self.assertEqual(len({c["id"] for c in cases}), 30)
        self.assertEqual(len({item["id"] for c in cases for item in c["inputs"]}), 90)
        for wave in range(5):
            subset = [c for c in cases if c["wave"] == wave]
            self.assertEqual(len(subset), 6)
            self.assertEqual({c["family"] for c in subset}, set(FAMILIES))
            self.assertEqual(sum(c["recall"] for c in subset), 0 if wave == 0 else 3)
            self.assertEqual(sum(c["heldout"] for c in subset), 6 if wave == 4 else 0)
            self.assertEqual(sum(ordered_arms(c)[0] == ARMS[0] for c in subset), 3)
        self.assertTrue(all("Current authoritative policy:" not in c["prompt"] for c in cases if c["recall"]))

    def test_revision_changes_expected_results(self):
        route = {"id": "x", "restricted": False, "international": True, "amount": 600}
        self.assertEqual(score_expected("routing", 1, route)["label"], "SAND")
        self.assertEqual(score_expected("routing", 2, route)["label"], "JADE")
        rec = {"id": "y", "units": 12, "returns": 0, "unit_cents": 100, "shipping": 10}
        self.assertEqual(score_expected("reconciliation", 1, rec)["net_cents"], 1110)
        self.assertEqual(score_expected("reconciliation", 2, rec)["net_cents"], 1210)
        incident = {"id": "z", "corruption": False, "failed_nodes": 2, "lag_ms": 500}
        self.assertEqual(score_expected("incident", 1, incident)["tier"], "P2")
        self.assertEqual(score_expected("incident", 2, incident)["tier"], "P1")

    def test_only_successful_durable_memory_tools_count(self):
        def event(kind, **k):
            return {"scope": {"run_id": "root"}, "event": {"type":kind, **k}}
        events = [
            event("tool_started", call={"id":"a","name":"memory","arguments":{"operation":"remember"}}),
            event("tool_completed", call_id="a", is_error=False),
            event("tool_started", call={"id":"b","name":"memory","arguments":{"operation":"revise"}}),
            event("tool_completed", call_id="b", is_error=True),
            event("tool_started", call={"id":"c","name":"memory","arguments":{"operation":"list"}}),
            event("tool_completed", call_id="c", is_error=False),
        ]
        self.assertEqual(successful_memory_writes(events), 1)

    def test_rsi_uses_disjoint_frozen_train_guard_and_deployment(self):
        profile, seed, task = profile_for_longitudinal_data("target")
        train = {c["id"] for c in profile["cases"]}
        guard = {c["id"] for c in profile["guard_cases"]}
        deploy = {c["id"] for c in deployment_cases()}
        self.assertEqual((len(train), len(guard), len(deploy)), (4, 3, 2))
        self.assertFalse(train & guard or train & deploy or guard & deploy)
        self.assertEqual(profile["round_limit"], 2)
        self.assertTrue(profile["thresholds"]["forbid_any_regression"])
        self.assertTrue(profile["guard_before_activation"])
        self.assertTrue(all(case["id"] not in task for case in profile["guard_cases"]))
        self.assertTrue(all(case["id"] not in task for case in deployment_cases()))
        self.assertIn("Current corrections:", task)
        self.assertIn("knows only revision R1", seed)

    def test_snapshot_distillation_same_source_and_disjoint_sealed_tasks(self):
        raw={"topics":[{"text":"Synthetic active R1 and R2 memories."}],"topic_count":1}
        raw["snapshot_digest"]=digest(raw)
        profile,seed,goal,deploy=build_profile(raw,"target")
        self.assertIn(snapshot_text(raw),seed)
        self.assertIn(snapshot_text(raw),goal)
        self.assertEqual(len(profile["cases"]),4)
        self.assertEqual(len(profile["guard_cases"]),6)
        self.assertEqual(len(deploy),2)
        ids=[c["id"] for c in task_cases()]
        self.assertEqual(len(ids),len(set(ids)))
        for case in profile["guard_cases"]:
            self.assertNotIn(case["id"],goal)
        self.assertTrue(profile["thresholds"]["forbid_any_regression"])
        self.assertEqual(profile["thresholds"]["min_token_savings_if_equal_pass"],0.05)

    def test_sealed_replay_has_its_own_terminal_evidence(self):
        row={"passed":True,"case_evidence_digest":"digest","run_id":"run"}
        archives={"baseline":{"g1":row},"candidate":{"g1":row}}
        self.assertTrue(sealed_pair_complete({"verdict":"passed"},False,archives,{"g1"}))
        self.assertFalse(sealed_pair_complete({"verdict":"error","case_continuation_block":{"reason":"retained_job"}},False,archives,{"g1"}))
        self.assertFalse(sealed_pair_complete({"verdict":"passed"},True,archives,{"g1"}))
        self.assertFalse(sealed_pair_complete({"verdict":"passed"},False,{"candidate":{"g1":row}},{"g1"}))
        self.assertFalse(sealed_pair_complete({"verdict":"passed"},False,{"baseline":{"g1":row},"candidate":{"g1":{"passed":True}}},{"g1"}))

    def test_summary_counts_failed_tasks_and_feedback_cost(self):
        row = dict(arm="experience", wave=1, recall=True, passed=False, total_confirmed_tokens=30,
                   feedback_tokens=20, physical_attempts=3, feedback_attempts=2,
                   memory_writes=1, human_questions=0, wall_ms=500)
        summary = summarize([row])[0]
        self.assertEqual(summary["attempted"], 1)
        self.assertEqual(summary["passed"], 0)
        self.assertEqual(summary["recall_attempted"], 1)
        self.assertEqual(summary["task_tokens"], 30)
        self.assertEqual(summary["learning_feedback_tokens"], 20)
        self.assertEqual(summary["accepted_task_wall_ms"], 0)


if __name__ == "__main__":
    unittest.main()
