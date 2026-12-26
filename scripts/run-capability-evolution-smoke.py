#!/usr/bin/env python3
"""Offline managed smoke for B3. This fixture proves wiring, not intelligence."""
from __future__ import annotations

import argparse
import json
import os
import tempfile
from pathlib import Path
import subprocess
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from live_eval.capability_evolution import (
    BASE_PROMPT, OPS, TOOL_NAME, author_goal, build_target, builder_settings,
    canonical_digest, exact_response, leaf_settings, load_rsi, patch_ops,
    publish_doc, split_candidate,
)
from live_eval.capability_evolution_runner import child_evidence, run_domain
from live_eval.context_quality_runner import _run_turn
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.security import SecretScrubber

ROOT=Path(__file__).resolve().parents[1]


def mock_provider(state):
    """Use only provided tool response identities; never real provider."""
    class Handler(BaseHTTPRequestHandler):
        def log_message(self,*_):pass
        def do_POST(self):
            try:
                body=json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                tools={t["function"]["name"] for t in body.get("tools",[])}
                messages=body["messages"]
                previous=[c["function"]["name"] for m in messages for c in m.get("tool_calls",[])]
                call=None
                answer=None
                if "nofy_project_patch" in tools:
                    assert tools=={"nofy_"+o.replace(".","_") for o in OPS},tools
                    assert "SEALED-HOLDOUT-CANARY" not in json.dumps(messages)
                    project=state["project"]
                    if not previous:
                        call=("nofy_project_inspect",{"project_id":project})
                    elif previous[-1]=="nofy_project_inspect":
                        # Extract actual tool result from provider-facing message.
                        data=json.loads(next(m["content"] for m in reversed(messages) if m["role"]=="tool"))
                        rev=data["revision"]
                        cfg={"contract":{"name":TOOL_NAME,"description":"Add one to current integer",
                             "effect":"read_only","input_schema":{"type":"object","required":["value"],
                             "properties":{"value":{"type":"integer"}}},"output_schema":{"type":"object"}},
                             "source":"#{value: args.value+1}","max_operations":10000}
                        if "seed" in state:
                            ops=patch_ops(state["seed"],"Learned arithmetic procedure; optional pure tool.",cfg)
                        else:
                            goal=next(m["content"] for m in messages if isinstance(m.get("content"),str)
                                      and "Program definition example: " in m["content"])
                            definition=json.loads(goal.split("Program definition example: ",1)[1].splitlines()[0])
                            if "Stage: text." in goal:
                                ops=[{"op":"put_file","path":"prompt.md","content":"Learned arithmetic procedure; optional pure tool."}]
                            elif "Stage: artifact." in goal:
                                ops=[{"op":"upsert_module","module_id":"b3-compute","factory":"tool.rhai","config":cfg},
                                     {"op":"upsert_program","program_id":"main","kind":"agent","definition":definition}]
                            else:raise ValueError("missing frozen author stage")
                        if state.get("abstain") and "seed" not in state and "Stage: artifact." in goal:
                            call=("nofy_release_check",{"source":{"project_id":project},"include_bundle":False})
                        else:
                            call=("nofy_project_patch",{"project_id":project,"expected_revision":rev,"ops":ops})
                    elif previous[-1]=="nofy_project_patch":
                        call=("nofy_release_check",{"source":{"project_id":project},"include_bundle":False})
                    elif previous[-1]=="nofy_release_check":
                        data=json.loads(next(m["content"] for m in reversed(messages) if m["role"]=="tool"))
                        call=("nofy_release_deploy",{"mode":"publish","source":{"project_id":project},
                            "expected_release":data["release"],"include_bundle":False})
                    elif previous[-1]=="nofy_release_deploy":
                        data=json.loads(next(m["content"] for m in reversed(messages) if m["role"]=="tool"))
                        answer=json.dumps({"published":data["release"]})
                    else:raise ValueError("unexpected authoring history")
                    role="author"
                elif TOOL_NAME in tools:
                    assert tools=={TOOL_NAME},tools
                    if not previous:
                        call=(TOOL_NAME,{"value":41})
                    else:
                        actual=json.loads(next(m["content"] for m in reversed(messages) if m["role"]=="tool"))
                        assert actual=={"value":42},actual
                        answer=json.dumps({"value":43} if state.get("wrong") else actual)
                    role="artifact"
                else:
                    assert not tools,tools
                    answer=json.dumps({"value":42})
                    role="text"
                state["calls"].append((role,call[0] if call else None))
                uid=uuid.uuid4().hex
                if call:
                    delta={"role":"assistant","tool_calls":[{"index":0,"id":"call_"+uid,
                            "type":"function","function":{"name":call[0],"arguments":json.dumps(call[1])}}]}
                    stop="tool_calls"
                else:
                    delta={"role":"assistant","content":answer}
                    stop="stop"
                if state.get("truncate"):
                    assert call is not None and role=="author"
                    delta["tool_calls"][0]["function"]["arguments"]='{"project_id":'
                    stop="length"
                if body.get("stream"):
                    frames=[{"id":"local_"+uid,"choices":[{"index":0,"delta":delta,"finish_reason":stop}]},
                            {"id":"local_"+uid,"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":8}}]
                    data=("".join("data: "+json.dumps(x)+"\n\n" for x in frames)+"data: [DONE]\n\n").encode()
                    ct="text/event-stream"
                else:
                    if call:delta["tool_calls"]=[{k:v for k,v in delta["tool_calls"][0].items() if k!="index"}]
                    data=json.dumps({"id":"local_"+uid,"choices":[{"index":0,"message":delta,"finish_reason":stop}],
                                     "usage":{"prompt_tokens":30,"completion_tokens":8}}).encode()
                    ct="application/json"
                self.send_response(200);self.send_header("Content-Type",ct)
                self.send_header("Content-Length",str(len(data)));self.end_headers();self.wfile.write(data)
            except Exception as exc:
                state["errors"].append(str(exc)+" last="+str(locals().get("messages",[])[-1:])[:700])
                self.send_error(500)
    server=ThreadingHTTPServer(("127.0.0.1",0),Handler)
    threading.Thread(target=server.serve_forever,daemon=True).start()
    return server


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--nofyd-bin",required=True);p.add_argument("--nofy-bin",required=True)
    p.add_argument("--full-runner-smoke",action="store_true")
    p.add_argument("--failed-usage-smoke",action="store_true")
    p.add_argument("--abstain",action="store_true");p.add_argument("--wrong",action="store_true")
    args=p.parse_args()
    state={"project":"b3-smoke-target","calls":[],"errors":[],"abstain":args.abstain,"wrong":args.wrong,"truncate":args.failed_usage_smoke}
    provider=mock_provider(state)
    url=f"http://127.0.0.1:{provider.server_port}/v1"
    if args.full_runner_smoke:
        try:
            state["project"]="b3-smoke"
            class Gateway:
                base_url=url
                model="offline"
                token="mock-only"
                def summary(self):
                    count=len(state["calls"])
                    return {"admitted_attempts":count,"confirmed_input_tokens":30*count,
                            "confirmed_output_tokens":8*count,"states":{"completed":count}}
                assert_open=summary
            os.environ["NOFY_B3_MOCK_TOKEN"]="mock-only"
            cases=[]
            for split in ("train","guard","fresh"):
                expected={"value":42}
                spec={"id":split,"input":("practice" if split=="train" else "SEALED-HOLDOUT-CANARY")+
                         ": Add one to 41 and return JSON.","assertions":{"expected_status":"completed","json_pointer_equals":{"":expected}}}
                cases.append({"id":split,"split":split,"domain":"smoke","expected":expected,"spec":spec})
            def write_once(path,value):
                with path.open("x") as f:json.dump(value,f)
            with tempfile.TemporaryDirectory(prefix="nofy-b3-runner-smoke-") as tmp:
                summary=run_domain(args,Gateway(),ROOT,"NOFY_B3_MOCK_TOKEN","smoke",cases,Path(tmp),SecretScrubber(),write_once)
                print(json.dumps({"mock_only":True,"result":summary,"errors":state["errors"],"calls":state["calls"]}),flush=True)
                assert summary["complete"] and not state["errors"],summary
                if args.abstain:
                    assert summary["proof"]["artifact"] is None and "artifact" not in summary["fresh"]
                else:
                    assert summary["fresh"]["artifact"]["artifact_invocations"]==1
                    assert summary["fresh"]["artifact"]["passed"]==(0 if args.wrong else 1)
            return
        finally:
            os.environ.pop("NOFY_B3_MOCK_TOKEN",None)
            provider.shutdown();provider.server_close()
    rsi=load_rsi(ROOT)
    manager=NofyDaemonManager(repo_root=ROOT,nofyd_bin=Path(args.nofyd_bin),
        nofy_bin=Path(args.nofy_bin),scrubber=SecretScrubber(),concurrency=2)
    try:
        client=NofyHttpClient(manager.start(),manager.token,scrubber=manager.scrubber)
        project=state["project"]
        rsi.create_leaf_project(client,manager.scrubber,None,leaf_settings(project,url,"offline"),BASE_PROMPT,target=project)
        seed_check=exact_response(client.release_check({"project_id":project}),"seed check")
        seed=state["seed"]=seed_check["bundle"]["document"]
        builder="b3-smoke-author"
        rsi.create_main_agent(client,manager.scrubber,builder,
            builder_settings(builder,url,"offline",build_target(project,seed)))
        release=rsi.activate(client,manager.scrubber,builder)["release"]
        if args.failed_usage_smoke:
            class Gateway:
                def summary(self):
                    n=len(state["calls"])
                    return {"admitted_attempts":n,"confirmed_input_tokens":30*n,
                            "confirmed_output_tokens":8*n,"states":{"completed":n}}
                assert_open=summary
            def once(path,value):
                with path.open("x") as f:json.dump(value,f)
            with tempfile.TemporaryDirectory(prefix="nofy-failure-usage-smoke-") as tmp:
                row=_run_turn(client,Gateway(),{"deploy":{"system":builder,"release":release},"session":None,"root":None},
                     "truncate",author_goal(project,seed,[]),Path(tmp),manager.scrubber,once)
                observed=row["checks"]
                assert row["status"]=="failed" and all(v for k,v in observed.items() if k!="terminal") and not observed["terminal"], observed
                stats=row["stats"]
                assert stats["ledger_used"]["input_tokens"]==30 and stats["ledger_used"]["output_tokens"]==8
                assert stats["tool_calls"]==0 and len(state["calls"])==1 and not state["errors"]
                model=stats["budget_reconciliation"]["models"][0]
                assert model["accounting"]=="confirmed_failed_response" and model["provider"]==(30,8),model
                print(json.dumps({"mock_only":True,"passed":True,"checks":observed,"model":model,"tool_calls":stats["tool_calls"]}))
            return
        started=exact_response(client.session_send({"system":builder,"release":release,"program":"main",
            "text":author_goal(project,seed,[])}),"mock builder start")
        result,timedout=client.wait_run_settled(started["run_id"],timeout_sec=60,auto_approve=False)
        if timedout or result.get("status")!="completed" or state["errors"]:
            raise RuntimeError(f"author mock flow failed: {result.get('status')}; {state['errors']}")
        events=client.collect_run_events(started["run_id"])
        published=[]
        for item in events:
            e=item.get("event",{})
            t=e.get("result",{})
            if e.get("type")=="tool_completed" and not e.get("is_error") and t.get("tool_id")=="nofy_release_deploy":
                published.append(t["value"]["release"])
        assert len(published)==1,published
        candidate_check=exact_response(client.release_check({"project_id":project}),"frozen candidate")
        assert candidate_check["release"]==published[0]
        candidate=candidate_check["bundle"]["document"]
        text,proof=split_candidate(seed,candidate)
        text_release,text_doc=publish_doc(client,text)
        assert text_doc==text and proof["artifact"]
        # Freeze exact definitions, no mutable prompt or authoring SDK in child.
        profile={"blueprint":{"pinned_module_digests":sorted({canonical_digest(m) for doc in (candidate,text) for m in doc["modules"]}),
                              "allow_prompt_changes":False},"credential_authority":"local","credential_env":{}}
        f=manager.work_dir/"b3-sealed-profile.json";f.write_text(json.dumps(profile));f.chmod(0o600)
        pid=subprocess.check_output([args.nofyd_bin,"case-host-profile-id","--file",str(f)],text=True).strip()
        manager.case_host_profile=profile
        client=NofyHttpClient(manager.restart(),manager.token,scrubber=manager.scrubber)
        # Gold lives only in this operator's case request, sent after author phase.
        case={"id":"sealed","input":"SEALED-HOLDOUT-CANARY: Add 1 to integer 41, return JSON.",
              "assertions":{"expected_status":"completed","json_pointer_equals":{"":{"value":42}}}}
        request={"eval_id":"b3-smoke-paired","system":project,"program":"main","baseline_release":text_release,
                 "candidate_release":published[0],"case_host":pid,"cases":[case],"use_baseline_cache":False,
                 "case_continuation":"require_observed_closure","thresholds":{"min_pass_rate":1.0}}
        exact_response(client.eval_run(request),"paired eval admission")
        diag,to=client.eval_poll_until_terminal("b3-smoke-paired",timeout_sec=120)
        if to or diag.body.get("verdict")!="passed" or state["errors"]:
            raise RuntimeError(f"paired fake eval failed: {diag.body.get('verdict')}; {state['errors']}")
        base=client.eval_case_results("b3-smoke-paired",case_arm="baseline")["sealed"]
        cand=client.eval_case_results("b3-smoke-paired",case_arm="candidate")["sealed"]
        assert base["passed"] and cand["passed"]
        print("child receipts",child_evidence(manager,base,text_release),child_evidence(manager,cand,published[0]))
        assert base["run_id"]!=cand["run_id"] and base["case_evidence"]["authority"]!=cand["case_evidence"]["authority"]
        assert [role for role,_ in state["calls"]].count("author")==5
        assert ("artifact",TOOL_NAME) in state["calls"] and ("text",None) in state["calls"]
        print(json.dumps({"mock_only":True,"author_calls":5,"tool_invocations":1,
            "arms_passed":2,"same_text_sha256":proof["prompt_sha256"],"isolated":True,
            "candidate":published[0],"text":text_release,"case_candidate_keys":sorted(cand.keys()),
            "calls":state["calls"]}),flush=True)
    finally:
        print("cleanup",manager.cleanup())
        provider.shutdown();provider.server_close()

if __name__=="__main__":main()
