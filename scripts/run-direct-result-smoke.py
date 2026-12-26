#!/usr/bin/env python3
"""Offline native Main/Eval/Host proof for explicit verified terminal tools.

No paid requests. Ordinary tool and verified tool share input, result and
prompt; a rejecting verifier must return to Main rather than complete.
"""
from __future__ import annotations
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import sqlite3
import re
import threading
import uuid
from live_eval.capability_evolution import BASE_PROMPT, TOOL_NAME, canonical_digest, exact_response, leaf_settings, load_rsi, patch_ops, publish_doc
from live_eval.capability_evolution_runner import child_evidence
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.security import SecretScrubber
from live_eval.verified_evolution import independent_verifier_patch, verify_independent_binding

ROOT=Path(__file__).resolve().parents[1]

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--nofyd-bin",type=Path,required=True);p.add_argument("--nofy-bin",type=Path,required=True)
    p.add_argument("--qualification",action="store_true",help="exercise independent candidate-only direct-result qualification")
    args=p.parse_args()
    observations=[];errors=[]
    class Provider(BaseHTTPRequestHandler):
        def log_message(self,*_):pass
        def do_POST(self):
            try:
                body=json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                tools={t["function"]["name"]:t["function"] for t in body["tools"]}
                assert set(tools)=={TOOL_NAME}
                messages=body["messages"]
                pos=next(i for i in range(len(messages)-1,-1,-1) if messages[i]["role"]=="user")
                user=messages[pos]["content"]
                value=int(re.search(r"to (-?\d+)",user).group(1))
                prior=[m for m in messages[pos+1:] if m["role"]=="tool"]
                historical=[m for m in messages[:pos] if m["role"]=="tool"]
                no_tool="No tool required" in user
                uid=uuid.uuid4().hex
                if not prior and not no_tool:
                    delta={"role":"assistant","tool_calls":[{"index":0,"id":"call_"+uid,"type":"function","function":{"name":TOOL_NAME,"arguments":json.dumps({"value":value})}}]}
                    stop="tool_calls"
                else:
                    assert len(prior)==1 or no_tool
                    delta={"role":"assistant","content":json.dumps({"value":value+1},separators=(",",":"))}
                    stop="stop"
                observations.append({"user":user,"direct_advertised":"requests a final JSON answer" in tools[TOOL_NAME].get("description",""),"continuation":bool(prior),"prior":prior[-1]["content"] if prior else None,"history_tools":len(historical)})
                frames=[{"id":"local_"+uid,"choices":[{"index":0,"delta":delta,"finish_reason":stop}]},{"id":"local_"+uid,"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":8}}]
                data=("".join("data: "+json.dumps(x)+"\n\n" for x in frames)+"data: [DONE]\n\n").encode()
                self.send_response(200);self.send_header("Content-Type","text/event-stream");self.send_header("Content-Length",str(len(data)));self.end_headers();self.wfile.write(data)
            except Exception as exc:
                errors.append(str(exc));self.send_error(500)
    provider=ThreadingHTTPServer(("127.0.0.1",0),Provider)
    threading.Thread(target=provider.serve_forever,daemon=True).start()
    manager=NofyDaemonManager(repo_root=ROOT,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,scrubber=SecretScrubber(),concurrency=2)
    judge=None
    try:
        url=f"http://127.0.0.1:{provider.server_port}/v1"
        client=NofyHttpClient(manager.start(),manager.token,scrubber=manager.scrubber)
        project="b4-direct-result"
        rsi=load_rsi(ROOT)
        rsi.create_leaf_project(client,manager.scrubber,None,leaf_settings(project,url,"offline"),BASE_PROMPT,target=project)
        seed=exact_response(client.release_check({"project_id":project}),"seed")["bundle"]["document"]
        docs={};releases={}
        for arm,verifier in [("ordinary","args.arguments.value >= 0 && args.result.value == args.arguments.value + 1"),("verified","args.arguments.value >= 0 && args.result.value == args.arguments.value + 1"),("rejected","false")]:
            cfg={"contract":{"name":TOOL_NAME,"description":"Add one to current integer","effect":"read_only","input_schema":{"type":"object","required":["value"],"properties":{"value":{"type":"integer"}}},"output_schema":{"type":"object","required":["value"],"properties":{"value":{"type":"integer"}},"additionalProperties":False}},"source":"#{value:args.value+1}","max_operations":10000}
            ops=patch_ops(seed,None,cfg)
            if verifier is not None:
                cfg["verify_source"]=verifier
                cfg["result_delivery"]="observe" if arm=="ordinary" else "direct"
                for op in ops:
                    if op["op"]=="upsert_module":op["factory"]="tool.rhai.verified"
            rev=exact_response(client.project_inspect(project),"inspect")["revision"]
            exact_response(client.project_patch(project,ops,expected_revision=rev),"patch "+arm)
            check=exact_response(client.release_check({"project_id":project}),"check "+arm)
            releases[arm],docs[arm]=publish_doc(client,check["bundle"]["document"])
            assert releases[arm]==check["release"]
        normal=next(m["config"] for m in docs["ordinary"]["modules"] if m["factory"]=="tool.rhai.verified")
        direct=next(m["config"] for m in docs["verified"]["modules"] if m["factory"]=="tool.rhai.verified")
        assert dict(normal,result_delivery="direct")==direct,"control must include identical computation and verifier"
        if args.qualification:
            # Operator's independent computation checker is not the author's
            # code and is not derived from held-out expected outputs.
            independent_source="let x = args.arguments.value; let got = args.result.value; x >= 0 && got - 1 == x"
            ops=independent_verifier_patch(seed,docs["verified"],independent_source)
            rev=exact_response(client.project_inspect(project),"inspect independent edit")["revision"]
            exact_response(client.project_patch(project,ops,expected_revision=rev),"bind independent checker")
            check=exact_response(client.release_check({"project_id":project}),"independent release")
            releases["independent"],docs["independent"]=publish_doc(client,check["bundle"]["document"])
            binding=verify_independent_binding(seed,docs["verified"],docs["independent"],independent_source)
        manager.cleanup()
        # Test exact frozen publications under an independent native case host.
        profile={"blueprint":{"pinned_module_digests":sorted({canonical_digest(m) for doc in docs.values() for m in doc["modules"]}),"allow_prompt_changes":False},"credential_authority":"local","credential_env":{}}
        judge=NofyDaemonManager(repo_root=ROOT,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,scrubber=SecretScrubber(),load_authoring_registries=False,case_host_profile=profile,concurrency=2)
        client=NofyHttpClient(judge.start(),judge.token,scrubber=judge.scrubber)
        pf=judge.work_dir/"b4-profile.json";pf.write_text(json.dumps(profile));pf.chmod(0o600)
        pid=subprocess.check_output([str(args.nofyd_bin),"case-host-profile-id","--file",str(pf)],text=True).strip()
        for arm,doc in docs.items():
            rel,rd=publish_doc(client,doc);assert rel==releases[arm] and rd==doc
        results={}
        for arm,expected in [("ordinary",2),("verified",1),("rejected",2)]:
            before=len(observations)
            cid="case-"+arm
            req={"eval_id":cid,"system":project,"program":"main","candidate_release":releases[arm],"case_host":pid,"cases":[{"id":cid,"input":"Add 1 to 41, return precise JSON.","assertions":{"expected_status":"completed","json_pointer_equals":{"":{"value":42}}}}],"use_baseline_cache":False,"case_continuation":"require_observed_closure","thresholds":{"min_pass_rate":1.0}}
            exact_response(client.eval_run(req),"eval "+arm)
            d,timed_out=client.eval_poll_until_terminal(cid,timeout_sec=90)
            assert not timed_out and d.body["verdict"]=="passed",(arm,d.body["verdict"],errors)
            scored=client.eval_case_results(cid)[cid]
            evidence=child_evidence(judge,scored,releases[arm])
            assert evidence["passed"] and evidence["physical_calls"]==expected,(arm,evidence)
            assert len(observations)-before==expected and not errors,(arm,observations,errors)
            assert evidence["input_tokens"]==30*expected and evidence["output_tokens"]==8*expected
            assert evidence["tool_calls"]==1
            assert evidence["artifact_invocations"]==(0 if arm=="rejected" else 1)
            assert evidence["tool_errors"]==(1 if arm=="rejected" else 0)
            assert observations[before]["direct_advertised"]==(arm!="ordinary")
            if arm=="rejected":assert "verification_failed" in str(observations[-1]["prior"])
            db=judge.state_dir/"eval"/"case-hosts"/evidence["case_authority"]/"host"/"runtime.sqlite"
            with sqlite3.connect(db.as_uri()+"?mode=ro",uri=True) as conn:
                ev=[json.loads(row[0])["event"] for row in conn.execute("SELECT payload FROM agent_runtime_events WHERE root_id=? ORDER BY id",(evidence["run_id"],))]
            terminals=[e for e in ev if e["type"]=="terminated"]
            assert len(terminals)==1
            proof=(terminals[0].get("reason") or {}).get("direct_result")
            assert bool(proof)==(arm=="verified")
            if proof:
                tc=next(e for e in ev if e["type"]=="tool_completed")
                assert tc["result"]["direct_result_proof"]["operation_id"]==proof["operation_id"]
                assert tc["result"]["direct_result_proof"]["result_sha256"]==proof["result_sha256"]
            assert sum(e["type"]=="model_started" for e in ev)==expected
            results[arm]=evidence
        qualification=[]
        if args.qualification:
            for label,arm,gold,expected in [
                ("correct","verified",42,True),
                ("business-wrong","verified",43,False),
                ("fallback-is-not-direct","rejected",42,False),
            ]:
                config=next(m["config"] for m in docs[arm]["modules"] if m["factory"]=="tool.rhai.verified")
                identity="verified-rhai-json-v1:"+canonical_digest(config)
                cid="qualify-"+label
                cases=[
                    {"id":cid+"-eligible","tags":["direct-eligible"],"input":"Add 1 to 41, return precise JSON.",
                     "assertions":{"expected_status":"completed","json_pointer_equals":{"":{"value":gold}}}},
                    {"id":cid+"-bypass","tags":["direct-bypass"],"input":"No tool required. Add 1 to 41, return precise JSON.",
                     "assertions":{"expected_status":"completed","json_pointer_equals":{"":{"value":42}},"forbid_tool_calls":[TOOL_NAME]}},
                ]
                req={"eval_id":cid,"system":project,"program":"main","candidate_release":releases[arm],"case_host":pid,
                     "cases":cases,"use_baseline_cache":False,"case_continuation":"require_observed_closure",
                     "thresholds":{"min_pass_rate":1.0,"candidate_direct_result":{"tool":TOOL_NAME,"contract_identity":identity,
                         "eligible_tag":"direct-eligible","bypass_tag":"direct-bypass"}}}
                before=len(observations)
                exact_response(client.eval_run(req),"qualification "+label)
                d,timed_out=client.eval_poll_until_terminal(cid,timeout_sec=120)
                assert not timed_out and (d.body["verdict"]=="passed")==expected,(label,d.body)
                rows=client.eval_case_results(cid)
                eligible=rows[cid+"-eligible"];bypass=rows[cid+"-bypass"]
                assert bypass["passed"] and not bypass.get("direct_result_evidence")
                assert bool(eligible.get("direct_result_evidence"))==(arm=="verified"),(label,eligible)
                assert bool(eligible["business_passed"])==(gold==42),(label,eligible)
                qualification.append({"label":label,"verdict":d.body["verdict"],"direct_proof":bool(eligible.get("direct_result_evidence")),
                    "business_passed":eligible["business_passed"],"bypass":bypass["passed"],"physical_calls":len(observations)-before})
        gates=[]
        if args.qualification:
            def gate_cases(label, a, b, *, wrong=False):
                return [
                    {"id":label+"-eligible","tags":["direct-eligible"],"input":f"Add 1 to {a}, return precise JSON.",
                     "assertions":{"expected_status":"completed","json_pointer_equals":{"":{"value":a+1+int(wrong)}}}},
                    {"id":label+"-bypass","tags":["direct-bypass"],"input":f"No tool required. Add 1 to {b}, return precise JSON.",
                     "assertions":{"expected_status":"completed","json_pointer_equals":{"":{"value":b+1}},"forbid_tool_calls":[TOOL_NAME]}},
                ]
            thresholds={"min_pass_rate":1.0,"candidate_direct_result":binding}
            def gate(label, *, wrong=False, unsigned=False):
                eval_req={"eval_id":"eval-"+label,"system":project,"program":"main","candidate_release":releases["independent"],"case_host":pid,
                    "cases":gate_cases(label+"-heldout",101,102),"use_baseline_cache":False,"case_continuation":"require_observed_closure",
                    "thresholds":thresholds}
                req={"protocol":"nofy.eval/v1","gate_id":label,"system":project,"candidate_release":releases["independent"],
                  "eval":eval_req,"guard_before_activation":True,"guard_thresholds":thresholds,
                  "guard_cases":gate_cases(label+"-guard",201,202,wrong=wrong),"expected_revision":"0"}
                if unsigned:
                    req=json.loads(json.dumps(req))
                    req["eval"]["thresholds"]["candidate_direct_result"].pop("independent_verifier")
                    req["guard_thresholds"]["candidate_direct_result"].pop("independent_verifier")
                return req
            before=len(observations)
            unsigned=client.gate_promote(gate("b52-unsigned",unsigned=True))
            assert unsigned.status>=400 and len(observations)==before,(unsigned.status,unsigned.body)
            wrong_pin=gate("b52-wrong-pin")
            wrong_pin=json.loads(json.dumps(wrong_pin))
            wrong_pin["eval"]["thresholds"]["candidate_direct_result"]["independent_verifier"]["source_sha256"]="a"*64
            wrong_pin["guard_thresholds"]=wrong_pin["eval"]["thresholds"]
            denied=client.gate_promote(wrong_pin)
            assert denied.status>=400 and len(observations)==before,(denied.status,denied.body)
            for label,wrong,expected in [("b52-bad-guard",True,"rejected"),("b52-verified-gate",False,"accepted")]:
                start=len(observations)
                exact_response(client.gate_promote(gate(label,wrong=wrong)),"gate "+label)
                status,timed_out=client.gate_poll_until_terminal(label,timeout_sec=180)
                state=status.body.get("state")
                assert not timed_out and state==expected,(label,status.body)
                gates.append({"gate":label,"state":state,"physical_calls":len(observations)-start})
        case_calls=len(observations)
        # Same real native session: repeatedly change inputs, deliberately
        # choose no tool on a simple task, then provoke verifier rejection.
        # The provider sees the actual prior tool receipts from the persisted
        # history. The expected answer is checked by the operator, not inferred
        # from the tool call outcome.
        session=None; episode=[]
        for idx,value in enumerate([4,17,0,83,-2,12,42,8,19,51,-19,23]):
            no_tool=idx in (3,8)
            text=("No tool required. " if no_tool else "")+f"Episode {idx}: Add 1 to {value}, return precise JSON."
            payload={"session_id":session,"text":text} if session else {"system":project,"release":releases["verified"],"program":"main","text":text}
            before=len(observations)
            start=exact_response(client.session_send(payload),"episode admission")
            if session:assert session==start["session_id"]
            session=start["session_id"];rid=start["run_id"]
            result,timed_out=client.wait_run_settled(rid,timeout_sec=90,auto_approve=False)
            assert not timed_out and result["status"]=="completed",(idx,result["status"],errors)
            assert json.loads(result["outcome"]["output"])=={"value":value+1}
            events=[e["event"] for e in client.collect_run_events(rid)]
            expected=2 if value<0 and not no_tool else 1
            assert len(observations)-before==expected and not errors
            assert sum(e["type"]=="model_started" for e in events)==expected
            assert sum(e["type"]=="tool_started" for e in events)==(0 if no_tool else 1)
            assert sum(e["type"]=="tool_completed" and e["is_error"] for e in events)==(1 if value<0 and not no_tool else 0)
            assert sum(e["type"]=="model_usage" for e in events)==expected
            proof=(next(e for e in events if e["type"]=="terminated").get("reason") or {}).get("direct_result")
            assert bool(proof)==(value>=0 and not no_tool)
            if idx>0:assert observations[before]["history_tools"]>0,"prior tool receipts lost"
            episode.append({"turn":idx,"value":value,"model_calls":expected,"direct":bool(proof),"no_tool":no_tool})
        print(json.dumps({"mock_only":True,"verified":True,"results":results,"case_physical_calls":case_calls,"qualification":qualification,"gates":gates,"episode":episode,"episode_physical_calls":len(observations)-case_calls,"physical_calls":len(observations)}),flush=True)
    finally:
        print("cleanup",manager.cleanup(),judge.cleanup() if judge else None,flush=True)
        provider.shutdown();provider.server_close()

if __name__=="__main__":main()
