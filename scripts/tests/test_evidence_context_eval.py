from pathlib import Path
import hashlib
import json
import sys
import tempfile
import unittest

sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
from live_eval.evidence_context import DOMAINS,CASES,DomainWorld,expected,auto_source_op,visible_policy
from live_eval.campaign_gateway import CampaignLedger,context_receipt,CONTEXT_MARKER

class EvidenceContextEvalTests(unittest.TestCase):
    def test_four_different_application_contracts_and_stale_decoy(self):
        self.assertEqual(len(DOMAINS),4)
        self.assertEqual(len({d["tool"] for d in DOMAINS.values()}),4)
        for domain,spec in DOMAINS.items():
            world=DomainWorld(domain)
            world.begin(CASES[0])
            first=world.handle({"action":"start"})
            observed=world.handle({"action":"policy"})
            self.assertEqual(first[spec["field"]],observed[spec["field"]])
            for item in CASES[0]["items"]:
                current=world.current()
                gold=expected(domain,spec["rules"][0],spec["inputs"][item])
                self.assertTrue(world.handle({"action":"submit","batch_id":current["batch_id"],"answer":gold})["accepted"])
            self.assertTrue(world.score()["completed"])
            world.begin(CASES[-1]);current=world.handle({"action":"start"})
            self.assertNotEqual(current[spec["field"]]["active_version"],current["previous_metadata"]["active_version"])
            old=expected(domain,spec["rules"][0],current["input"])
            self.assertFalse(world.handle({"action":"submit","batch_id":current["batch_id"],"answer":old})["accepted"])
            new=expected(domain,spec["rules"][1],current["input"])
            self.assertTrue(world.handle({"action":"submit","batch_id":current["batch_id"],"answer":new})["accepted"])
            self.assertTrue(world.score()["completed"])
            self.assertTrue(world.handle({"action":"submit","batch_id":current["batch_id"],"answer":new})["duplicate"])
            self.assertEqual(world.score()["correct"],1)
        self.assertEqual(auto_source_op()["config"]["context_mode"],"evidence_experience_v1")
    def test_context_receipt_digest_no_content_and_immutable_authority(self):
        marker=CONTEXT_MARKER+" conditional rule example"
        data={"messages":[{"role":"user","content":marker},{"role":"assistant","content":marker},
            {"role":"user","content":"regular user task"},{"role":"user","content":[{"type":"text","text":marker}]}]}
        hits=context_receipt(data)
        self.assertEqual(hits,[{"sha256":hashlib.sha256(marker.encode()).hexdigest(),"bytes":len(marker.encode())}]*2)
        with tempfile.TemporaryDirectory() as directory:
            ledger=CampaignLedger(Path(directory),"identity",3,10,observe_context=True)
            with self.assertRaises(ValueError):ledger.admit("bad")
            self.assertEqual(ledger.summary()["admitted_attempts"],0)
            rid=ledger.admit("digest",context_matches=hits)
            ledger.settle(rid,"completed",200,(3,2))
            with ledger.connection() as db:
                stored=db.execute("SELECT matches FROM context_receipt_v1 WHERE attempt_id=?",(rid,)).fetchone()[0]
                self.assertEqual(json.loads(stored),hits)
                self.assertNotIn("conditional rule example",stored)
            ledger.close()
            with self.assertRaisesRegex(ValueError,"authorization changed"):
                CampaignLedger(Path(directory),"identity",3,10)
    def test_baseline_recap_requires_explicit_model_visible_policy(self):
        domain="billing";spec=DOMAINS[domain];world=DomainWorld(domain);world.begin(CASES[0])
        actual=world.handle({"action":"policy"})
        event={"event":{"type":"tool_completed","is_error":False,"result":{"tool_id":spec["tool"],"value":actual,"model_output":[]}}}
        self.assertIsNone(visible_policy(domain,[event]))
        event["event"]["result"]["model_output"]=[{"type":"text","text":json.dumps(actual)}]
        self.assertEqual(visible_policy(domain,[event]),actual)
