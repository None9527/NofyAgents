"""Deterministic controls for the operator topology pilot."""
import copy
import json
import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))
from live_eval import controlled_topology as control, topology_fixtures as fixtures, topology_plan, topology_execution

spec = importlib.util.spec_from_file_location("rsi_topology_test", SCRIPTS/"run-rsi-live.py")
rsi = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rsi)


class ControlledTopologyTests(unittest.TestCase):
    def test_synthetic_execution_excludes_remote_credentials_and_proxies(self):
        from unittest.mock import patch
        import os
        from types import SimpleNamespace
        with patch.dict(os.environ, {"NOFY_CASE_SECRET_TEST": "never-forward", "HTTP_PROXY": "http://proxy.invalid",
                                     "PATH": "/usr/bin", "NOFY_SECRET_OTHER": "never-forward"}, clear=True):
            self.assertEqual(topology_execution.synthetic_environment(),
                {"PATH": "/usr/bin", "NO_PROXY": "127.0.0.1,::1", "no_proxy": "127.0.0.1,::1"})
        plan = {"profile": {"file": "profile.json"}, "arms": {a: {"file": a+".json"} for a in control.ARMS}}
        profile = {"credential_authority": "local", "credential_env": {}}
        def deployment(url, *, credentials=None, factory="resource.model_connection"):
            return {"runtime_sources": [], "system": {"document": {"programs": {"main": {}},
                "modules": [{"factory": factory, "config": {"base_url": url, "header_credentials": credentials or {}}}]}}}
        def check(value, p=None):
            with patch.object(topology_plan, "artifact", side_effect=lambda out,name:
                    ({}, p or profile) if name == "profile.json" else ({}, value)):
                return topology_execution.local_provider(None, plan)
        self.assertEqual(check(deployment("http://127.0.0.1:8123/v1/")), "http://127.0.0.1:8123/v1/")
        for url in ("http://localhost:8123/v1", "http://127.0.0.1.example.invalid/v1",
                    "https://example.invalid/v1", "http://user@127.0.0.1:8123/v1",
                    "http://127.0.0.1:8123/v1?next=external", "http://127.0.0.1/v1"):
            with self.assertRaises(ValueError, msg=url):
                check(deployment(url))
        with self.assertRaises(ValueError):
            check(deployment("http://127.0.0.1:8123/v1", credentials={"Authorization":"ref"}))
        with self.assertRaises(ValueError):
            check(deployment("http://127.0.0.1:8123/v1", factory="tool.http"))
        with self.assertRaises(ValueError):
            check(deployment("http://127.0.0.1:8123/v1"), dict(profile, credential_env={"ref":"NOFY_CASE_SECRET_TEST"}))
        with self.assertRaises(ValueError):
            topology_execution.execute(SimpleNamespace(synthetic_local=False), lambda *a: None)

    @unittest.skipUnless(sys.platform.startswith("linux"), "POSIX durable synthetic adapter")
    def test_prepared_watchdog_records_process_without_killing(self):
        from unittest.mock import MagicMock, patch
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            child=MagicMock(pid=101)
            child.wait.side_effect=subprocess.TimeoutExpired("nofyd",1)
            with patch.object(topology_execution.subprocess,"Popen",return_value=child):
                with self.assertRaisesRegex(RuntimeError,"disposition unknown"):
                    topology_execution.invoke_retaining_case(["nofyd"],{},root,"synthetic",1)
            child.kill.assert_not_called()
            child.terminate.assert_not_called()
            self.assertEqual(json.loads((root/"synthetic-process.json").read_text())["pid"],101)
            # A durable marker itself is never silently replaced.
            marker=root/"marker.json"
            topology_execution.write_json(marker,{"state":"unknown"})
            with self.assertRaises(FileExistsError):
                topology_execution.write_json(marker,{"state":"closed"})
            self.assertEqual(json.loads(marker.read_text()),{"state":"unknown"})

    def test_numeric_cohort_and_execution_refusal(self):
        from types import SimpleNamespace
        from unittest.mock import patch
        cases = fixtures.cases(rsi, "train")
        selected = topology_plan.select_cases(cases, topology_plan.TRAIN)
        self.assertEqual(tuple(case["id"] for case in selected), topology_plan.TRAIN)
        with self.assertRaises(ValueError):
            topology_plan.select_cases(cases[:-1], topology_plan.TRAIN)
        with self.assertRaises(ValueError):
            topology_plan.select_cases(cases + cases, topology_plan.TRAIN)
        self.assertEqual(topology_plan.BUDGET["max_case_authorities"], 8)
        self.assertEqual(topology_plan.BUDGET["native_model_calls_upper_bound"], 8 * 16)
        self.assertEqual(topology_plan.BUDGET["native_total_tokens_upper_bound"], 8 * 100000)
        spec = importlib.util.spec_from_file_location("topology_prepare_refusal", SCRIPTS/"run-topology-live.py")
        runner = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(runner)
        with patch.object(runner, "NofyDaemonManager") as manager:
            with self.assertRaisesRegex(ValueError, "preparation only"):
                runner.run(SimpleNamespace(study="numeric-v2", dry_run=False))
            manager.assert_not_called()

    def test_reference_mutants_and_diagnostic_independence(self):
        all_fixtures = fixtures.fixtures()
        self.assertEqual(len(all_fixtures),6)
        self.assertEqual(len({f.id for f in all_fixtures}),6)
        for fixture in all_fixtures:
            case = fixture.case(rsi)
            self.assertEqual(len(fixture.files),4)
            self.assertEqual(len(fixture.fixes),2)
            self.assertEqual(case["workspace"]["readonly_paths"],["tests"])
            self.assertEqual(case["verifier"]["args"],["-B","-m","unittest","discover","-s","tests"])
            self.assertEqual(case["workspace"]["files"],{**fixture.files,
                "tests/test_contract.py":case["workspace"]["files"]["tests/test_contract.py"]})
            keys = list(fixture.fixes)
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                test = root/"tests"/"test_contract.py"
                test.parent.mkdir()
                test.write_text(case["workspace"]["files"]["tests/test_contract.py"])
                for variant in ([], keys[:1], keys[1:], keys):
                    for name, source in fixture.repaired(variant).items():
                        (root/name).write_text(source)
                    run = subprocess.run([sys.executable,*case["verifier"]["args"]],cwd=root,
                        capture_output=True,text=True,timeout=10)
                    self.assertIn("Ran 4 tests",run.stderr,(fixture.id,variant,run.stderr))
                    if variant == keys:
                        self.assertEqual(run.returncode,0,(fixture.id,run.stderr))
                    else:
                        self.assertNotEqual(run.returncode,0,(fixture.id,variant))
                        # No syntax/import error may masquerade as diagnosis.
                        self.assertNotIn("ERROR:",run.stderr,run.stderr)
                        if variant == keys[:1]:
                            self.assertIn(f"FAIL: test_{fixture.diagnostic[1]}",run.stderr)
                            if fixture.topology=="disjoint":
                                self.assertNotIn(f"FAIL: test_{fixture.diagnostic[0]}",run.stderr)
                        elif variant == keys[1:]:
                            self.assertIn(f"FAIL: test_{fixture.diagnostic[0]}",run.stderr)
                            if fixture.topology=="disjoint":
                                self.assertNotIn(f"FAIL: test_{fixture.diagnostic[1]}",run.stderr)
                        else:
                            for idx in fixture.diagnostic:
                                self.assertIn(f"FAIL: test_{idx}",run.stderr)
                self.assertEqual(test.read_text(),case["workspace"]["files"]["tests/test_contract.py"])
        for pair in {f.pair for f in all_fixtures}:
            cohort = [f for f in all_fixtures if f.pair == pair]
            self.assertEqual({f.topology for f in cohort},{"disjoint","coupled"})
            sizes = [sum(len(s.splitlines()) for s in f.files.values()) for f in cohort]
            self.assertLessEqual(max(sizes)-min(sizes),8)

    def test_same_writer_and_scheduler_only(self):
        ref = lambda id:{"id":id,"version":"1"}
        refs = {"model":ref("model"),"cwd":ref("cwd"),"planner_tools":[ref("read"),ref("list")],
                "coder_tools":[ref("read"),ref("list"),ref("write")],"planner_floor":ref("floor"),
                "fan_in_adapter":ref("adapter")}
        patches=control.ops(refs)
        v2=control.ops(refs, analyst_max_steps=4)
        self.assertEqual(v2["single"], patches["single"])
        self.assertEqual([a["definition"]["settings"]["max_steps"] for a in
                          v2["parallel"][-1]["definition"]["document"]["agents"]], [4,4,12])
        with self.assertRaises(ValueError):
            control.ops(refs, analyst_max_steps=0)
        doc=lambda name:{"programs":{"main":patches[name][-1]["definition"]}}
        control.validate_graph_change(doc("serial"),doc("parallel"))
        self.assertEqual(doc("single")["programs"]["main"]["document"]["agents"][0],
                         doc("parallel")["programs"]["main"]["document"]["agents"][-1])
        altered=copy.deepcopy(doc("parallel"))
        altered["programs"]["main"]["document"]["agents"][0]["definition"]["settings"]["max_steps"]=6
        with self.assertRaises(ValueError): control.validate_graph_change(doc("serial"),altered)
        writer_module={"reference":ref("candidate-coder"),"factory":"prompt.static","config":{"text":"writer"}}
        a={**doc("single"),"modules":[writer_module],"required_governance":["fixed"]}
        b={**doc("serial"),"modules":[writer_module,{"reference":ref("candidate-second"),"factory":"prompt.static"},
                                      {"reference":ref("candidate-first"),"factory":"prompt.static"}],"required_governance":["fixed"]}
        control.validate_writer_authority(a,b)
        wrong=copy.deepcopy(b);wrong["required_governance"]=[]
        with self.assertRaises(ValueError):control.validate_writer_authority(a,wrong)
        self.assertEqual({control.order(i)[0] for i in range(3)},set(control.ARMS))
        graph=doc("parallel")["programs"]["main"]["document"]
        self.assertEqual(graph["workflows"][0]["nodes"][-1]["needs"],["join"])
        self.assertEqual(graph["workflows"][0]["nodes"][-2]["needs"],["first","second"])
        for agent in graph["agents"][:2]:
            self.assertEqual(agent["definition"]["tool_packs"],refs["planner_tools"])
            self.assertEqual(agent["definition"]["policies"],[refs["planner_floor"]])

    def test_retained_case_disposition_is_not_ledger_finalization(self):
        def result(status, job, passed=False):
            return {"status":status,"passed":passed,"run_id":"root","case_evidence":{"authority":"isolated"},
                "case_evidence_digest":"root-digest","case_runtime_observation":{
                    "state":"bound","run_id":"root","authority":"isolated","scored_root_evidence_digest":"root-digest",
                    "job_submission_digest":"submission","job_status":job,"scored_execution_record_digest":"record",
                    "observed_execution_record_digest":"record","root_tool_recovery":"not_observed",
                     "attached_tool_recovery":"not_observed",
                    "native_budget":{"page_exhausted":True,"root_ledgers":[{"active_operations":0,"active_children":0,
                        "reserved":dict.fromkeys(("steps","model_calls","tool_calls","child_calls","input_tokens","output_tokens"),0)}]}}}
        for status in ("paused","budget_exceeded"):
            self.assertEqual(control.disposition(result(status,"waiting"),0),"retained_waiting")
            self.assertEqual(control.disposition(result(status,"waiting"),2),"retained_waiting")
            self.assertEqual(control.disposition({"status":status},0),"retained_unclassified")
        self.assertEqual(control.disposition(result("completed","closed"),0),"scored")
        self.assertEqual(control.disposition(result("completed","closed",True),1),"retained_processes")
        self.assertEqual(control.disposition(result("failed","failed"),0),"retained_failed")
        self.assertEqual(control.disposition(result("completed","waiting",True),0),"retained_waiting")
        self.assertEqual(control.disposition({"status":"completed","passed":True},0),"retained_unclassified")
        row=result("completed","closed",True)
        for field, value in (("authority","wrong"),("observed_execution_record_digest","different"),
                ("attached_tool_recovery","unknown"),("root_tool_recovery","present"),("native_budget",None)):
            invalid=copy.deepcopy(row)
            invalid["case_runtime_observation"][field]=value
            self.assertEqual(control.disposition(invalid,0),"retained_unclassified")
        with self.assertRaises(ValueError):control.disposition({"status":"completed"},-1)

    def test_waiting_case_result_is_saved_with_disposition(self):
        from types import SimpleNamespace
        from unittest.mock import patch
        from live_eval.security import SecretScrubber
        runner_spec=importlib.util.spec_from_file_location("topology_runner_test",SCRIPTS/"run-topology-live.py")
        runner=importlib.util.module_from_spec(runner_spec);runner_spec.loader.exec_module(runner)
        case=fixtures.cases(rsi,"train")[0]
        row={"case_id":case["id"],"run_id":"root","case_evidence":{"authority":"isolated","release":"release"},
             "case_evidence_digest":"root-digest","case_effective_release":"effective","case_verifier_evidence":"verifier",
             "case_workspace_identity":"workspace","passed":False,"business_passed":False,"status":"budget_exceeded",
             "metrics":{"total_confirmed_tokens":5,"wall_ms":10,"tool_calls":1},
             "case_runtime_observation":{"state":"bound","run_id":"root","authority":"isolated",
                 "scored_root_evidence_digest":"root-digest","job_submission_digest":"submission",
                 "job_status":"waiting","scored_execution_record_digest":"record",
                 "observed_execution_record_digest":"record","root_tool_recovery":"not_observed",
                 "attached_tool_recovery":"unknown"}}
        result=SimpleNamespace(stdout=json.dumps(row),returncode=1,stderr="")
        with tempfile.TemporaryDirectory() as tmp:
            out=Path(tmp)
            with patch.object(runner.subprocess,"run",return_value=result) as invoked, \
                 patch.object(runner,"find_state_dir_processes",return_value=[{"state":"S"},{"state":"S"}]):
                saved=runner.trial(SimpleNamespace(nofyd_bin="offline"),out,case,"serial","release",out/"profile.json",{},SecretScrubber())
            self.assertEqual(invoked.call_count,1)
            self.assertEqual(saved["trial_disposition"],"retained_waiting")
            self.assertEqual(saved["related_process_count"],2)
            path=out/(case["id"]+"-serial-result.json")
            self.assertEqual(json.loads(path.read_text()),saved)
            self.assertEqual(saved["status"],"budget_exceeded")

    def test_strict_native_status_must_match_the_original_frozen_score(self):
        runner_spec=importlib.util.spec_from_file_location("topology_runner_boundary",SCRIPTS/"run-topology-live.py")
        runner=importlib.util.module_from_spec(runner_spec);runner_spec.loader.exec_module(runner)
        ceiling=runner.NATIVE_CASE_CEILING
        row={"case_id":"one","case_evidence":{"authority":"a"},"passed":True,
             "case_runtime_observation":{"state":"bound"},"native_case_budget_ceiling":ceiling}
        status={"case_id":"one","evidence":row["case_evidence"],"quality_passed":True,
                "native_at_score":row["case_runtime_observation"],"original_score_digest":rsi.canonical_digest(row),
                "finalization_observation":"no_intent_observed","strict_boundary_at_score":None}
        self.assertIsNone(runner.strict_boundary_observation(row,status,ceiling))
        status["strict_boundary_at_score"]="model_usage_unknown"
        self.assertEqual(runner.strict_boundary_observation(row,status,ceiling),"model_usage_unknown")
        missing=copy.deepcopy(status);missing.pop("strict_boundary_at_score")
        with self.assertRaises(ValueError):runner.strict_boundary_observation(row,missing,ceiling)
        wrong=copy.deepcopy(status);wrong["original_score_digest"]="wrong"
        with self.assertRaises(ValueError):runner.strict_boundary_observation(row,wrong,ceiling)
        changed=copy.deepcopy(status);changed["finalization_observation"]="intent_observed"
        with self.assertRaises(ValueError):runner.strict_boundary_observation(row,changed,ceiling)

    def test_selection_verdict_complete_usage_and_no_reused_authority(self):
        cases=fixtures.cases(rsi,"train")
        def row(cid,arm,cost,peak):
            span=lambda node,start,end:{"node":node,"start_cursor":start,"end_cursor":end,"start_ms":start,"end_ms":end}
            witnesses=[{"run_id":"first","start_cursor":2,"end_cursor":5}]
            if peak==2:witnesses.append({"run_id":"second","start_cursor":3,"end_cursor":6})
            proof={"root_run_id":arm+cid,"root_evidence_digest":"root","parallelism":peak,"adapter_node":"join",
                   "upstream":[{"node":"first","run_id":"first"},{"node":"second","run_id":"second"}],
                   "downstream":{"node":"repair","run_id":"writer"},
                   "node_spans":[span("first",1,7),span("second",2 if peak==2 else 8,12),span("join",13,14),span("repair",15,20)]}
            return {"case_evidence":{"authority":arm+cid},"run_id":arm+cid,"passed":True,"business_passed":True,
                    "usage_evidence_complete":True,"metrics":{"total_confirmed_tokens":cost,"wall_ms":100,"tool_calls":4},
                    "elapsed_process_ms":120,"distinct_model_runs":1 if arm=="single" else 3,
                    "case_evidence_digest":"root","model_overlap_evidence":{"root_evidence_digest":"root",
                        "peak_completed_overlap":peak,"witnesses":witnesses,"workflow_fan_in":proof}}
        rows={a:{c["id"]:row(c["id"],a,{"single":100,"serial":110,"parallel":80}[a],2 if a=="parallel" else 1)
                 for c in cases} for a in control.ARMS}
        summary=control.summarize(rows,cases)
        self.assertEqual(control.selection(summary,rows),"parallel")
        self.assertEqual(summary["disjoint"]["parallel"]["confirmed_tokens"],160)
        self.assertEqual(summary["all"]["parallel"]["fork_join_ms_sum"],52)
        self.assertTrue(summary["all"]["serial"]["fan_in_complete"])
        boundary=copy.deepcopy(rows)
        for row in boundary["parallel"].values():
            row["metrics"]["total_confirmed_tokens"]=95
        self.assertEqual(control.selection(control.summarize(boundary,cases),boundary),"parallel")
        for row in boundary["parallel"].values():
            row["metrics"]["total_confirmed_tokens"]=96
        self.assertIsNone(control.selection(control.summarize(boundary,cases),boundary))
        altered=copy.deepcopy(rows["parallel"][cases[0]["id"]])
        altered["model_overlap_evidence"]["workflow_fan_in"]["node_spans"][2]["start_cursor"]=6
        self.assertIsNone(control.fan_in_span(altered,"parallel"))
        cid=cases[0]["id"]
        rows["parallel"][cid]["usage_evidence_complete"]=False
        summary=control.summarize(rows,cases)
        self.assertIsNone(summary["all"]["parallel"]["confirmed_tokens"])
        self.assertIsNone(control.selection(summary,rows))
        rows["parallel"][cid]["usage_evidence_complete"]=True
        rows["serial"][cid]["model_overlap_evidence"]["root_evidence_digest"]="wrong"
        self.assertIsNone(control.selection(control.summarize(rows,cases),rows))
        rows["serial"][cid]["case_evidence"]["authority"]=rows["single"][cid]["case_evidence"]["authority"]
        with self.assertRaises(ValueError):control.summarize(rows,cases)


if __name__ == "__main__":
    unittest.main()
