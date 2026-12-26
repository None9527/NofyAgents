#!/usr/bin/env python3
"""Continue only never-admitted B3 benchmark cases after a metered guard error.

Keep original release identities and all negative scores. Separate single-case
Eval manifests avoid a failed case suppressing the other arms. No retraining,
repair of the score, repeat admission, new authority or product activation.
"""
from __future__ import annotations
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import urlparse
from live_eval.capability_evolution_runner import corpus, child_evidence
from live_eval.capability_evolution import exact_response, publish_doc
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.security import SecretScrubber
from live_eval.context_quality_runner import _file_digest

ROOT=Path(__file__).resolve().parents[1]
spec=importlib.util.spec_from_file_location("full_eval_entry",ROOT/"scripts/run-full-agent-eval.py")
entry=importlib.util.module_from_spec(spec);spec.loader.exec_module(entry)

def main():
    p=argparse.ArgumentParser()
    p.add_argument("--state-dir",type=Path,required=True)
    p.add_argument("--nofyd-bin",type=Path,required=True)
    p.add_argument("--nofy-bin",type=Path,required=True)
    p.add_argument("--dry-run",action="store_true")
    a=p.parse_args()
    os.umask(0o077)
    state=a.state_dir.resolve(strict=True); old=state/"l11-capability-evolution-v3"
    m=json.loads((old/"manifest.json").read_text()); s=json.loads((old/"summary.json").read_text())
    f=json.loads((old/"benchmark-audit"/"frozen.json").read_text())
    assert not s["complete"] and s["domains"][-1]["failure"]=="guard-paired non-quality terminal: error"
    assert m["cases"]==corpus() and s["gateway_after"]["states"]=={"completed":178}
    assert m["binary_sha256"]=={"nofyd":_file_digest(a.nofyd_bin),"nofy":_file_digest(a.nofy_bin)}
    old_host=Path(f["judge_state_dir"]).resolve(strict=True)
    pubs=json.loads((old_host/"catalog.json").read_text())["view"]["data"]["publications"]
    releases={k:f[k] for k in ("seed","text","candidate")}
    docs={k:pubs[v]["bundle"]["document"] for k,v in releases.items()}
    urls={mod["config"]["base_url"] for doc in docs.values() for mod in doc["modules"] if mod["factory"]=="resource.model_connection"}
    assert len(urls)==1
    u=urlparse(urls.pop()); assert u.scheme=="http" and u.hostname=="127.0.0.1" and u.port and u.path=="/v1/"
    cases=[c for c in corpus() if c["domain"]=="benchmark-audit"]
    old_scores={}
    for path in sorted((old_host/"eval/case-admission-intents").glob("*.score")):
        row=json.loads(path.read_text())["result"]
        assert row["case_evidence"]["release"]==releases["text"] and row["case_evidence"]["profile"]==f["profile"]
        assert row["case_id"] not in old_scores
        old_scores[row["case_id"]]=child_evidence(SimpleNamespace(state_dir=old_host),row,releases["text"])|{"status":row["status"],"failure_class":row.get("failure_class"),"prior_score_sha256":_file_digest(path)}
    assert set(old_scores)=={c["id"] for c in cases if c["split"]=="guard"}
    assert sum(x["physical_calls"] for x in old_scores.values())==3
    assert sum(x["status"]=="failed" for x in old_scores.values())==1 and sum(x["passed"] for x in old_scores.values())==1
    todo=[(arm,c) for c in cases if c["split"] in ("guard","fresh")
          for arm in (("candidate",) if c["split"]=="guard" else ("seed","text","candidate"))]
    if a.dry_run:
        print(json.dumps({"prior":old_scores,"new_cases":[(arm,c["id"]) for arm,c in todo]},ensure_ascii=False));return 0
    profile=json.loads((old_host.parent/"b3-profile.json").read_text())
    with entry.GatewaySession(state,request_limit=600,port=u.port) as gateway:
        before=gateway.assert_open()
        assert before==s["gateway_after"] and gateway.model==m["model"] and gateway.base_url.rstrip("/") == u.geturl().rstrip("/")
        scrub=SecretScrubber();scrub.register(gateway.token)
        out=entry.phase_dir(state,"l11-benchmark-remaining",{"protocol":"nofy.b3.remaining/v1","prior_summary_sha256":_file_digest(old/"summary.json"),"frozen_sha256":_file_digest(old/"benchmark-audit"/"frozen.json"),"releases":releases,"profile":f["profile"],"prior_scores":old_scores,"todo":[(arm,c["id"]) for arm,c in todo]})
        judge=NofyDaemonManager(repo_root=ROOT,nofyd_bin=a.nofyd_bin,nofy_bin=a.nofy_bin,scrubber=scrub,load_authoring_registries=False,case_host_profile=profile,concurrency=2,keep_state=True,extra_env={"NOFY_CASE_SECRET_B3_GATEWAY":gateway.token})
        rows=[];failure=None
        try:
            client=NofyHttpClient(judge.start(),judge.token,scrubber=scrub)
            for arm,doc in docs.items():
                rel,d=publish_doc(client,doc);assert rel==releases[arm] and d==doc
            entry.write_once(out/"judge.json",{"state_dir":str(judge.state_dir)})
            score_dir=judge.state_dir/"eval/case-admission-intents"
            known=set(score_dir.glob("*.score"))
            for arm,c in todo:
                ref=releases[arm]; name=arm+"-"+c["id"]; pre=gateway.assert_open()
                request={"eval_id":name,"system":"b3-benchmark-audit","program":"main","candidate_release":ref,"case_host":f["profile"],"use_baseline_cache":False,"case_continuation":"require_observed_closure","cases":[c["spec"]],"thresholds":{"min_pass_rate":1.0,"forbid_any_regression":True}}
                entry.write_once(out/(name+".intent.json"),{"request_digest":hashlib.sha256(entry.canonical(request).encode()).hexdigest(),"gateway_before":pre})
                exact_response(client.eval_run(request),name)
                diag,timed_out=client.eval_poll_until_terminal(name,timeout_sec=900)
                verdict=diag.body.get("verdict")
                if timed_out or verdict not in ("passed","rejected","error"):raise RuntimeError("unresolved independent case")
                now=set(score_dir.glob("*.score")); new=now-known
                if len(new)!=1:raise RuntimeError("expected one independent score")
                score=json.loads(next(iter(new)).read_text())["result"]
                assert score["case_id"]==c["id"] and score["case_evidence"]["profile"]==f["profile"]
                row=child_evidence(judge,score,ref)|{"case":c["id"],"arm":arm,"status":score["status"],"failure_class":score.get("failure_class"),"verdict":verdict}
                if score["status"] not in ("completed","failed"):raise RuntimeError("unsettled case outcome")
                if score["status"]=="failed":
                    # Only the specifically proven completion-length failure may be recorded and continued.
                    import sqlite3
                    db=score_dir.parent/"case-hosts"/row["case_authority"]/"host/runtime.sqlite"
                    with sqlite3.connect(db.as_uri()+"?mode=ro",uri=True) as con:
                        ev=[json.loads(x[0])["event"] for x in con.execute("select payload from agent_runtime_events where root_id=?",(row["run_id"],))]
                    terminal=[x for x in ev if x["type"]=="terminated"]
                    assert len(terminal)==1 and terminal[0]["reason"]["model_failure"]["code"]=="completion_length"
                post=gateway.summary()
                assert post["admitted_attempts"]-pre["admitted_attempts"]==row["physical_calls"]
                for k in ("input_tokens","output_tokens"):
                    assert post["confirmed_"+k]-pre["confirmed_"+k]==row[k]
                assert not any(post["states"].get(k,0) for k in ("admitted","unknown","usage_unknown"))
                row["gateway_before"]=pre; row["gateway_after"]=post
                entry.write_once(out/(name+".result.json"),row); rows.append(row); known=now
                print(json.dumps({"case":c["id"],"arm":arm,"passed":row["passed"],"status":row["status"],"physical_calls":row["physical_calls"]}),flush=True)
        except Exception as exc:
            failure=scrub.scrub_text(str(exc))
        finally:
            cleanup=judge.cleanup()
        after=gateway.summary()
        matched=all(sum(r[k] for r in rows)==after[g]-before[g] for k,g in (("physical_calls","admitted_attempts"),("input_tokens","confirmed_input_tokens"),("output_tokens","confirmed_output_tokens")))
        result={"complete":len(rows)==len(todo) and failure is None,"ledger_matches":matched,"failure":failure,"prior_scores":old_scores,"rows":rows,"gateway_before":before,"gateway_after":after,"cleanup":cleanup}
        entry.write_once(out/"summary.json",result)
        print(json.dumps({k:v for k,v in result.items() if k not in ("prior_scores","rows")}),flush=True)
        return 0 if result["complete"] and matched else 1

if __name__=="__main__":
    raise SystemExit(main())
