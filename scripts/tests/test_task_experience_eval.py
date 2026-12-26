import unittest
from scripts.live_eval.task_experience import CASES,Scenario,experience_events,patch_ops
class TestTaskExperienceEval(unittest.TestCase):
    def test_idempotent_commits_wrong_attempt_revision_and_no_future(self):
        s=Scenario(CASES[0])
        first=s.handle({"action":"start"})
        self.assertEqual(first["revision"],1)
        self.assertNotIn("future",str(first))
        self.assertEqual(s.handle({"action":"submit","batch_id":"batch-01","route":"wrong","charge":0})["accepted"],False)
        for i,units in enumerate(CASES[0]["units"]):
            current=s.handle({"action":"start"})
            self.assertEqual(current["batch_id"],f"batch-{i+1:02d}")
            self.assertEqual("verified_rule" in current,i in (0,4))
            r=s.rule(i)
            args={"action":"submit","batch_id":current["batch_id"],"route":r["above_route"] if units>=r["threshold"] else r["below_route"],"charge":units*r["multiplier"]+r["addend"]}
            self.assertTrue(s.handle(args)["accepted"])
            if i==0:
                self.assertTrue(s.handle(args)["duplicate"])
        score=s.score()
        self.assertTrue(score["completed"])
        self.assertEqual(score["correct"],8)
        self.assertEqual(score["wrong_attempts"],1)
        self.assertEqual(score["duplicate_attempts"],1)
        self.assertEqual(score["duplicate_effects"],0)
        self.assertTrue(s.handle({"action":"start"})["done"])
    def test_experience_counts_use_tool_receipts(self):
        sc={"run_id":"r"}
        rows=[{"scope":sc,"event":{"type":"tool_started","call":{"id":"p","name":"task_experience","arguments":{"action":"propose"}}}},
        {"scope":sc,"event":{"type":"tool_completed","call_id":"p","is_error":False,"result":{"value":{"proposal":{"id":"x","supersedes":"old"}}}}},
        {"scope":sc,"event":{"type":"tool_started","call":{"id":"l","name":"task_experience","arguments":{"action":"lessons"}}}},
        {"scope":sc,"event":{"type":"tool_completed","call_id":"l","is_error":False,"result":{"value":{"items":[{"id":"x"}]}}}}]
        self.assertEqual(experience_events(rows)["retrieved_proposals"],1)
        self.assertEqual(experience_events(rows)["supersessions"],1)
        self.assertEqual(experience_events(rows)["unsettled"],0)
    def test_scenario_only_uses_local_http(self):
        ops=patch_ops("http://127.0.0.1:12345/")
        self.assertEqual(ops[0]["config"]["base_url"],"http://127.0.0.1:12345/")
        self.assertEqual(ops[1]["config"]["contract"]["effect"],"idempotent")
