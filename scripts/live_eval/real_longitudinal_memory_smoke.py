"""Deterministic offline test of native Eval memory training and held-out re-open."""
import argparse,json,uuid,threading,sys,types
from pathlib import Path
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project
from .cross_task_experience import memory_ops,readonly_release,observed_learning
from .security import SecretScrubber
def main(argv=None):
    p=argparse.ArgumentParser(description=__doc__)
    for k in ("root","nofyd-bin","nofy-bin","output"):p.add_argument("--"+k,type=Path,required=True)
    args=p.parse_args(argv)
    root=args.root
    state={"mode":"learn","index":0,"requests":0,"proposal":None,"error":None}
    def walk(x,key):
        if isinstance(x,dict):
            if key in x:return x[key]
            for v in x.values():
                found=walk(v,key)
                if found is not None:return found
        if isinstance(x,list):
            for v in x:
                found=walk(v,key)
                if found is not None:return found
        if isinstance(x,str):
            try:y=json.loads(x)
            except (ValueError,TypeError):return None
            if y!=x:return walk(y,key)
        return None
    def last_result(body):
        messages=body.get("messages",[])
        for m in reversed(messages):
            if m.get("role")=="tool":return m.get("content")
        return None
    def action(body):
        idx=state["index"];state["index"]+=1
        result=last_result(body)
        if state["mode"]=="learn":
            if idx==0:return ("read_file",{"path":"evidence.txt"},"read")
            if idx==1:return ("task_experience",{"action":"evidence"},"list")
            if idx==2:
                items=walk(result,"items")
                evidence=next(i["id"] for i in items if i["call_id"]=="call_read")
                return ("task_experience",{"action":"propose","lesson":"Recheck current runtime executable availability before retrying a failed launch.","applies_when":"A local command cannot resolve its executable; previous environment assumptions may be stale.","evidence_ids":[evidence]},"propose")
            if idx==3:
                state["proposal"]=walk(result,"proposal")["id"]
                return ("memory",{"operation":"retain_experience","request":{"proposal_id":state["proposal"]}},"retain")
            if idx==4:
                assert walk(result,"authority")=="model_proposal" and walk(result,"target"),str(result)[:1800]
                return None
        elif state["mode"]=="holdout":
            if idx==0:return ("memory",{"operation":"search","request":{"query":"runtime executable availability","max_results":20,"min_score":0.0}},"search")
            if idx==1:
                hits=walk(result,"hits")
                assert hits and any("executable" in json.dumps(h).lower() for h in hits)
                return None
        elif state["mode"]=="cold":
            if idx==0:return ("memory",{"operation":"search","request":{"query":"runtime executable availability","max_results":20,"min_score":0.0}},"search")
            if idx==1:
                assert walk(result,"hits")==[]
                return None
        raise RuntimeError("unexpected deterministic sequence")
    class Handler(BaseHTTPRequestHandler):
        def log_message(self,*_):pass
        def do_POST(self):
            raw=self.rfile.read(int(self.headers["Content-Length"]));body=json.loads(raw)
            state["requests"]+=1
            try:call=action(body);output='{"done":true}'
            except Exception as e:
                state["error"]=type(e).__name__+": "+str(e)
                call=None;output='{"done":false}'
            if call:
                name,args,id=call
                delta={"role":"assistant","tool_calls":[{"index":0,"id":"call_"+id,"type":"function","function":{"name":name,"arguments":json.dumps(args)}}]}
                stop="tool_calls"
            else:delta={"role":"assistant","content":output};stop="stop"
            wire={"id":str(uuid.uuid4()),"choices":[{"index":0,"delta":delta,"finish_reason":stop}]}
            usage={"choices":[],"usage":{"prompt_tokens":max(1,len(raw)//4),"completion_tokens":8}}
            data=("data: "+json.dumps(wire)+"\n\ndata: "+json.dumps(usage)+"\n\ndata: [DONE]\n\n").encode()
            self.send_response(200);self.send_header("Content-Type","text/event-stream");self.send_header("Content-Length",str(len(data)));self.end_headers();self.wfile.write(data)
    provider=ThreadingHTTPServer(("127.0.0.1",0),Handler);threading.Thread(target=provider.serve_forever,daemon=True).start()
    scrub=SecretScrubber();m=NofyDaemonManager(repo_root=root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,scrubber=scrub,concurrency=1)
    rows=[]
    def deploy(client,id,learn):
        return deploy_main_agent_project(client,project_id=id,system_name=id,model="offline-memory",workspace_dir=m.omni_ws_dir,
                                        base_url=f"http://127.0.0.1:{provider.server_port}/v1",extra_patch_ops=memory_ops(id,learn),
                                        settings_overrides={"max_concurrency":1,"allowed_tools":json.loads((root/"presets/main-agent/settings.schema.json").read_text())["properties"]["allowed_tools"]["default"]+["memory"]})
    def run(client,dep,mode):
        state.update(mode=mode,index=0,error=None)
        case={"id":"smoke-"+mode,"tags":["offline"],"input":"Exercise the real project memory authority. Return exact JSON when finished.",
            "workspace":{"files":{"evidence.txt":"A runtime command can fail when the configured executable is unavailable. Recheck current environment."},"readonly_paths":["evidence.txt"]},
            "assertions":{"expected_status":"completed","json_pointer_equals":{"/done":True}},"timeout_ms":120000}
        eid=case["id"];payload={"protocol":"nofy.eval/v1","eval_id":eid,"system":dep["system"],"program":"main","candidate_release":dep["release"],
            "cases":[case],"use_baseline_cache":False,"change_policy":{"allowed_modules":[],"forbid_floor_changes":[],"forbid_new_resources":False},
            "approval_policy":"auto_approve_effects","thresholds":{"min_pass_rate":1.0}}
        client.expect_ok(client.eval_run(payload),eid);report,timeout=client.eval_poll_until_terminal(eid,timeout_sec=120)
        receipt=client.eval_case_results(eid)[eid]
        events=client.collect_run_events(receipt["run_id"])
        learning=observed_learning(events)
        if state["error"]:
            for raw in events:
                e=raw.get("event",raw)
                if e.get("type")=="tool_completed": print("TOOL_RESULT",e.get("call_id"),json.dumps(scrub.scrub_obj(e.get("result")))[:1700],flush=True)
        row={"mode":mode,"passed":receipt["passed"],"timeout":timeout,"retained":len(learning["retained"]),"reads":len(learning["reads"]),"error":state["error"]}
        rows.append(row);print(json.dumps(row),flush=True)
        if state["error"]:print(json.dumps(scrub.scrub_obj(report.body))[:2000],flush=True)
        assert row["passed"] and not row["timeout"] and not row["error"]
        if mode=="learn":assert row["retained"]==1
        else:assert row["reads"]==1 and row["retained"]==0
    try:
        client=NofyHttpClient(m.start(),m.token,scrubber=scrub)
        dep=deploy(client,"c5-smoke-learning",True)
        run(client,dep,"learn")
        dep=readonly_release(client,dep)
        client=NofyHttpClient(m.restart(hard_kill=True),m.token,scrubber=scrub)
        run(client,dep,"holdout")
        cold=deploy(client,"c5-smoke-empty",False)
        run(client,cold,"cold")
    finally:
        clean=m.cleanup();provider.shutdown();provider.server_close()
        result={"valid":len(rows)==3 and all(x["passed"] and not x["error"] for x in rows),"rows":rows,"paid_requests":0,
                "loopback_requests":state["requests"],"cleanup":clean}
        args.output.write_text(json.dumps(result,indent=2))


if __name__=="__main__":
    main()
