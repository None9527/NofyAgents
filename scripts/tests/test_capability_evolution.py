import copy
import unittest

from scripts.live_eval.capability_evolution import (
    BASE_PROMPT, OPS, PROMPT_MODULE, TOOL_MODULE, TOOL_NAME, build_target,
    split_candidate, training_packet, author_goal,
)


def ref(id_,version="1"):
    return {"id":id_,"version":version}


def documents():
    seed={"name":"trial","schema_version":1,
          "modules":[{"reference":ref(PROMPT_MODULE),"factory":"prompt.static","config":{"text":BASE_PROMPT}},
                     {"reference":ref("model"),"factory":"model.programmed","config":{"model":"fixture"}}],
          "programs":{"main":{"kind":"agent","definition":{"prompt":ref(PROMPT_MODULE),
                    "model":ref("model"),"tool_packs":[],"settings":{"max_steps":None}}}},
          "required_policies":[],"required_governance":[]}
    candidate=copy.deepcopy(seed)
    learned=candidate["modules"][0];learned["reference"]=ref(PROMPT_MODULE,"2")
    learned["config"]["text"]="Learned text"
    artifact={"reference":ref(TOOL_MODULE),"factory":"tool.rhai",
              "config":{"contract":{"name":TOOL_NAME,"effect":"read_only"},"source":"#{value:args.value}"}}
    candidate["modules"].append(artifact)
    candidate["programs"]["main"]["definition"].update(prompt=learned["reference"],tool_packs=[artifact["reference"]])
    return seed,candidate


class CapabilityEvolutionTests(unittest.TestCase):
    def test_exact_marginal_projection(self):
        seed,candidate=documents()
        text,proof=split_candidate(seed,candidate)
        self.assertEqual(text["modules"],candidate["modules"][:-1])
        self.assertEqual(text["programs"]["main"]["definition"]["prompt"],ref(PROMPT_MODULE,"2"))
        self.assertEqual(text["programs"]["main"]["definition"]["tool_packs"],[])
        self.assertEqual(proof["artifact"],ref(TOOL_MODULE))
        self.assertEqual(len(proof["prompt_sha256"]),64)
        no_artifact,p=split_candidate(seed,text)
        self.assertEqual(no_artifact,text)
        self.assertIsNone(p["artifact"])
    def test_reject_authority_and_other_execution_changes(self):
        seed,candidate=documents()
        edits=[lambda c:c["modules"][1]["config"].update(model="other"),
               lambda c:c["programs"]["main"]["definition"]["settings"].update(max_steps=3),
               lambda c:c["modules"][-1]["config"]["contract"].update(effect="unknown"),
               lambda c:c["modules"][-1].update(dependencies={"a":ref("model")}),
               lambda c:c["modules"][-1]["config"].update(max_operations=1000001),
               lambda c:c["programs"]["main"]["definition"].update(tool_packs=[]),
               lambda c:c["required_policies"].append(ref("new-policy"))]
        for edit in edits:
            with self.subTest(edit=edit):
                c=copy.deepcopy(candidate);edit(c)
                with self.assertRaises(ValueError):split_candidate(seed,c)
    def test_training_sealed_from_author(self):
        case={"id":"train","input":"actual input","assertions":{"output_equals":"HIDDEN_GOLD"}}
        packet=training_packet(case,"observed answer",False)
        seed,_=documents()
        goal=author_goal("trial",seed,[packet])
        self.assertIn("observed answer",goal)
        self.assertNotIn("HIDDEN_GOLD",goal)
        self.assertIn("never activate",goal)
        self.assertNotIn("eval.run",OPS)
        self.assertNotIn("gate.promote",OPS)
        self.assertEqual(build_target("trial",seed)["mutable_factories"],["prompt.static","tool.rhai"])

if __name__=="__main__":
    unittest.main()
