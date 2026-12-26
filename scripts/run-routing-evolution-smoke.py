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
from live_eval.routing_evolution_runner import run_domain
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
                                      and ("Program definition example: " in m["content"] or "Program definition: " in m["content"]))
                            definition=json.loads(goal.split("Program definition example: " if "Program definition example: " in goal else "Program definition: ",1)[1].splitlines()[0])
                            if "Stage: text." in goal:
                                ops=[{"op":"put_file","path":"prompt.md","content":"Learned arithmetic procedure; optional pure tool."}]
                            elif "Program definition: " in goal:
                                cfg["verify_source"]="args.result.value == args.arguments.value + 1"
                                cfg["result_delivery"]="direct"
                                cfg["contract"]["output_schema"]={"type":"object","properties":{"value":{"type":"integer"}},"required":["value"],"additionalProperties":False}
                                ops=[{"op":"upsert_module","module_id":"b3-compute","factory":"tool.rhai.verified","config":cfg},
                                     {"op":"upsert_program","program_id":"main","kind":"agent","definition":definition}]
                            else:raise ValueError("missing frozen author stage")
                        if state.get("abstain") and "seed" not in state and "Program definition: " in goal:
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
    if True:
        try:
            state["project"]="b4-smoke"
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
            for split in ("practice","guard","fresh"):
                expected={"value":42}
                spec={"id":split,"input":("practice" if split=="practice" else "SEALED-HOLDOUT-CANARY")+
                         ": Add one to 41 and return JSON.","assertions":{"expected_status":"completed","json_pointer_equals":{"":expected}}}
                cases.append({"id":split,"split":split,"domain":"smoke","expected":expected,"spec":spec})
            def write_once(path,value):
                with path.open("x") as f:json.dump(value,f)
            with tempfile.TemporaryDirectory(prefix="nofy-b3-runner-smoke-") as tmp:
                summary=run_domain(args,Gateway(),ROOT,"NOFY_B3_MOCK_TOKEN","smoke",cases,Path(tmp),SecretScrubber(),write_once)
                print(json.dumps({"mock_only":True,"result":summary,"errors":state["errors"],"calls":state["calls"]}),flush=True)
                assert summary["complete"] and not state["errors"],summary
                if args.abstain:
                    assert summary["proof"] is None and "direct" not in summary["fresh"]
                else:
                    assert summary["fresh"]["direct"]["direct_delivered"]==1
                    assert summary["fresh"]["direct"]["physical_calls"]==1
                    assert summary["fresh"]["observe"]["physical_calls"]==2
                    assert summary["fresh"]["direct"]["passed"]==1
                    assert summary["fresh"]["observe"]["passed"]==(0 if args.wrong else 1)
            return
        finally:
            os.environ.pop("NOFY_B3_MOCK_TOKEN",None)
            provider.shutdown();provider.server_close()

if __name__=="__main__":main()
