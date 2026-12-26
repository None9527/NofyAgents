import copy
import unittest
from test_capability_evolution import documents
from live_eval.capability_evolution import split_candidate,TOOL_MODULE
from live_eval import verified_evolution as v

class VerifiedEvolutionTest(unittest.TestCase):
    def setup(self):
        seed,old=documents()
        text,_=split_candidate(seed,old)
        direct=copy.deepcopy(old);m=direct["modules"][-1]
        m["factory"]=v.FACTORY
        m["config"].update(verify_source="args.result.value==args.arguments.value",result_delivery="direct")
        m["config"]["contract"]["output_schema"]={"type":"object","required":["value"]}
        m["reference"]["version"]="direct-version"
        direct["programs"]["main"]["definition"]["tool_packs"]=[copy.deepcopy(m["reference"])]
        observe=copy.deepcopy(direct);o=observe["modules"][-1]
        o["reference"]["version"]="observe-version";o["config"]["result_delivery"]="observe"
        observe["programs"]["main"]["definition"]["tool_packs"]=[copy.deepcopy(o["reference"])]
        return text,direct,observe
    def test_exact_control_has_same_verifier_and_code(self):
        text,direct,observe=self.setup()
        proof=v.verify_observe(text,direct,observe)
        self.assertEqual(proof["observe_reference"]["version"],"observe-version")
        patch=v.observe_patch(text,direct)
        self.assertEqual(patch[0]["config"],observe["modules"][-1]["config"])
        self.assertEqual(patch[1]["definition"]["tool_packs"],[{"$module":TOOL_MODULE}])
    def test_reject_other_changes(self):
        text,direct,observe=self.setup()
        for edit in [lambda o:o["modules"][-1]["config"].update(verify_source="true"),
                     lambda o:o["modules"][-1]["config"].update(source="42"),
                     lambda o:o["programs"]["main"]["definition"]["settings"].update(max_steps=2),
                     lambda o:o["modules"][0]["config"].update(text="changed"),
                     lambda o:o["modules"][-1].update(dependencies={"model":{"id":"model","version":"1"}})]:
            changed=copy.deepcopy(observe);edit(changed)
            with self.assertRaises(ValueError):v.verify_observe(text,direct,changed)
        self.assertIsNone(v.validate_direct(text,text))
    def test_only_scoped_verified_factory_and_practice_packets(self):
        text,direct,_=self.setup()
        grant=v.direct_build_target("trial",text)
        self.assertEqual(grant["mutable_factories"],[v.FACTORY])
        self.assertEqual(len(grant["pinned_module_digests"]),len(text["modules"]))
        goal=v.verified_author_goal("trial",text,[{"actual_output":"OBSERVED","independent_passed":False}])
        self.assertIn("OBSERVED",goal)
        self.assertIn("verify_source",goal)
        self.assertNotIn("tool.rhai, ",goal)
        bad=copy.deepcopy(direct);bad["modules"][-1]["config"].pop("verify_source")
        with self.assertRaises(ValueError):v.validate_direct(text,bad)

    def test_independent_rebind_is_exact_and_cannot_change_computation(self):
        text,direct,_=self.setup()
        source="args.result.value - args.arguments.value == 0"
        patch=v.independent_verifier_patch(text,direct,source)
        effective=copy.deepcopy(direct)
        module=effective["modules"][-1];module["reference"]["version"]="independent-v1"
        module["config"]=copy.deepcopy(patch[0]["config"])
        effective["programs"]["main"]["definition"]["tool_packs"]=[copy.deepcopy(module["reference"])]
        binding=v.verify_independent_binding(text,direct,effective,source)
        self.assertEqual(binding["independent_verifier"]["module"]["version"],"independent-v1")
        self.assertNotEqual(binding["contract_identity"],"verified-rhai-json-v1:"+v.canonical_digest(direct["modules"][-1]["config"]))
        bad=copy.deepcopy(effective);bad["modules"][-1]["config"]["source"]="false"
        with self.assertRaises(ValueError):v.verify_independent_binding(text,direct,bad,source)
        with self.assertRaises(ValueError):v.verify_independent_binding(text,direct,effective,"false")
