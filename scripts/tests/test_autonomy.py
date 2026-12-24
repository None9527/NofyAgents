import sys
from pathlib import Path
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from live_eval.autonomy import STRATA, build_tasks, build_clarified_tasks, build_hard_tasks, experiment_order
from live_eval.resource_advisory import resource_off_document


class AutonomyCorpus(unittest.TestCase):
    def test_preregistered_task_pairs_and_balanced_order(self):
        tasks=build_tasks()
        self.assertEqual(len(tasks),24)
        self.assertEqual(tasks,build_tasks())
        self.assertEqual(len({t["id"] for t in tasks}),24)
        for s in STRATA:
            self.assertEqual(sum(t["tags"]==[s] for t in tasks),4)
        order=list(experiment_order(tasks))
        self.assertEqual(len(order),30)
        self.assertEqual(sum(len(arms) for _,arms,_ in order),60)
        self.assertEqual(len({t["id"] for t,_,iteration in order if iteration==1}),6)
        self.assertEqual(sum(arms[0]=="main" for _,arms,repeat in order if repeat==0),12)

    def test_resource_advisory_ablation_changes_only_the_one_link_and_module(self):
        resource={"id":"resource-status","version":"1"}
        other={"id":"rules","version":"1"}
        model={"id":"model","version":"1"}
        doc={"name":"official","modules":[
            {"reference":resource,"factory":"context.resource_status","config":{}},
            {"reference":other,"factory":"context.rules","config":{"rules":"kept"}},
            {"reference":model,"factory":"model.chat","config":{"model":"same"}}],
            "programs":{"main":{"definition":{"context_sources":[other,resource],"model":model,
                                              "tool_packs":[{"id":"tools","version":"1"}]}}}}
        result=resource_off_document(doc,"off")
        self.assertEqual(len(doc["modules"]),3)
        self.assertEqual(result["modules"],doc["modules"][1:])
        self.assertEqual(result["programs"]["main"]["definition"]["context_sources"],[other])
        self.assertEqual(result["programs"]["main"]["definition"]["tool_packs"],
                         doc["programs"]["main"]["definition"]["tool_packs"])
        self.assertEqual(result["programs"]["main"]["definition"]["model"],model)
        with self.assertRaises(ValueError):
            resource_off_document(result,"off-again")

    def test_clarification_is_a_separate_protocol_no_answer_key_change(self):
        original={t["id"]:t for t in build_tasks()}
        fixed=build_clarified_tasks()
        self.assertEqual(len(fixed),8)
        for task in fixed:
            old=original[task["id"]]
            self.assertEqual(task["assertions"],old["assertions"])
            self.assertTrue(task["input"].startswith(old["input"]))
            self.assertIn("Use exactly these JSON keys:",task["input"])
            if task["tags"]==["document-data"]:
                self.assertIn("not units",task["input"])

    def test_hard_variants_keep_native_business_verifiers_without_forcing_topology(self):
        root=Path(__file__).resolve().parents[2]
        tasks=build_hard_tasks(root)
        self.assertEqual(len(tasks),4)
        for task in tasks:
            self.assertTrue(task["verifier"])
            self.assertNotIn("attached_exchange",task["assertions"])
            self.assertNotIn("max_steps",task["assertions"])
            self.assertIn("Choose your own execution approach",task["input"])
        mixed=tasks[-1]
        self.assertNotIn("subagent",mixed["workspace"]["files"]["README.md"].lower())

    def test_heldout_coding_verifier_not_writable_or_in_source_fixture(self):
        for case in build_tasks():
            if case["tags"] != ["coding"]:
                continue
            files=case["workspace"]["files"]
            self.assertEqual(len(files),2)
            self.assertNotIn("VERIFIED", "\n".join(files.values()))
            self.assertIn("assert ",case["verifier"]["args"][-1])
            self.assertEqual(case["workspace"]["readonly_paths"],["README.md"])
            self.assertEqual(case["verifier"]["processes"],"single")


if __name__ == "__main__":
    unittest.main()
