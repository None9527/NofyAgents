#!/usr/bin/env python3
"""B4 continuation after an externally metered but cancelled native author.

The original failed ledger is immutable; only never-admitted holdouts/domains
run. Reuse exact original seed/text docs and original authority/endpoint.
"""
import argparse, importlib.util, json, os, sqlite3, subprocess
from pathlib import Path
from urllib.parse import urlparse
from live_eval import routing_workload
from live_eval.routing_evolution_runner import case_eval, aggregate, run_domain, COUNTERS
from live_eval.capability_evolution import canonical_digest, publish_doc, split_candidate
from live_eval.capability_evolution_runner import receipt_publications
from live_eval.context_quality_runner import _file_digest
from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.security import SecretScrubber
ROOT=Path(__file__).resolve().parents[1]
spec=importlib.util.spec_from_file_location("full_eval_entry",ROOT/"scripts/run-full-agent-eval.py")
entry=importlib.util.module_from_spec(spec);spec.loader.exec_module(entry)

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--state-dir",type=Path,required=True)
    p.add_argument("--author-state",type=Path,required=True)
    p.add_argument("--nofyd-bin",type=Path,required=True)
    p.add_argument("--nofy-bin",type=Path,required=True)
    p.add_argument("--dry-run",action="store_true")
    a=p.parse_args();os.umask(0o077)
    state=a.state_dir.resolve(strict=True); old=state/"b4.2"; raw=old/"data-quality"
    old_manifest=json.loads((old/"manifest.json").read_text())
    summary=json.loads((old/"summary.json").read_text())
    cases=[dict(c,spec=routing_workload.eval_case(c)) for c in routing_workload.corpus()]
    assert cases==old_manifest["cases"] and [d["domain"] for d in summary["domains"]]==["ledger","data-quality"]
    assert summary["domains"][0]["complete"] and summary["domains"][0]["ledger_matches"] and not summary["complete"]
    assert summary["gateway_after"]["states"]=={"completed":66}
    assert old_manifest["binary_sha256"]=={"nofyd":_file_digest(a.nofyd_bin),"nofy":_file_digest(a.nofy_bin)}
    previous=json.loads((raw/"author-artifact.result.json").read_text());author_text=json.loads((raw/"author-text.result.json").read_text())
    assert previous["status"]=="running" and previous["wall_ms"]>=300000 and not receipt_publications(previous)
    assert all(author_text["checks"].values()) and len(receipt_publications(author_text))==1
    practices=[c for c in cases if c["domain"]=="data-quality" and c["split"]=="practice"]
    practice_rows=[]
    seed_refs=set()
    for c in practices:
        rp=raw/("practice-"+c["id"]+".result.json");ip=raw/("practice-"+c["id"]+".intent.json")
        r=json.loads(rp.read_text());intent=json.loads(ip.read_text());assert all(r["checks"].values())
        import hashlib
        assert intent["prompt_sha256"]==hashlib.sha256(c["spec"]["input"].encode()).hexdigest()
        seed_refs.add(intent["release"]);practice_rows.append({"case":c["id"],"sha256":_file_digest(rp)})
    assert len(seed_refs)==1 and not list(raw.glob("guard-*")) and not list(raw.glob("fresh-*"))
    astate=a.author_state.resolve(strict=True)
    with sqlite3.connect((astate/"runtime.sqlite").as_uri()+"?mode=ro",uri=True) as c:
        ev=[json.loads(x[0])["event"] for x in c.execute("select payload from agent_runtime_events where root_id=? order by id",(previous["run_id"],))]
        roots=[json.loads(x[0]) for x in c.execute("select payload from agent_runtime_budget_roots")]
    terminal=[e for e in ev if e["type"]=="terminated"]
    assert len(terminal)==1 and terminal[0]["status"]=="cancelled"
    assert not any(e["type"]=="tool_completed" and not e["is_error"] and (e.get("result") or {}).get("tool_id")=="nofy_release_deploy" for e in ev)
    root=[r for r in roots if (r.get("spec") or {}).get("scope",{}).get("root_run_id")==previous["run_id"]]
    assert len(root)==1 and not any(root[0]["reserved"].values()) and not root[0]["active_operations"] and not root[0]["active_children"]
    pre=previous["gateway_before"];post=summary["gateway_after"];used=root[0]["used"]
    gap={"native_input":used["input_tokens"],"native_output":used["output_tokens"],"native_model_calls":used["model_calls"],
         "gateway_input":post["confirmed_input_tokens"]-pre["confirmed_input_tokens"],"gateway_output":post["confirmed_output_tokens"]-pre["confirmed_output_tokens"],
         "gateway_calls":post["admitted_attempts"]-pre["admitted_attempts"],"terminal":"cancelled","original_run":previous["run_id"]}
    pub=json.loads((astate/"catalog.json").read_text())["view"]["data"]["publications"]
    rels={"seed":seed_refs.pop(),"text":receipt_publications(author_text)[0]}
    docs={arm:pub[rel]["bundle"]["document"] for arm,rel in rels.items()}
    text,proof=split_candidate(docs["seed"],docs["text"]);assert text==docs["text"] and proof["artifact"] is None
    connections=[m["config"] for doc in docs.values() for m in doc["modules"] if m["factory"]=="resource.model_connection"]
    urls={m["base_url"] for m in connections};refs={m["api_key_ref"] for m in connections};assert len(urls)==len(refs)==1
    u=urlparse(urls.pop());ref=refs.pop();assert u.scheme=="http" and u.hostname=="127.0.0.1" and u.port and u.path=="/v1/"
    manifest={"protocol":"nofy.b4.2.continuation/v1","prior_manifest_sha256":_file_digest(old/"manifest.json"),
        "prior_summary_sha256":_file_digest(old/"summary.json"),"cancelled_result_sha256":_file_digest(raw/"author-artifact.result.json"),
        "text_result_sha256":_file_digest(raw/"author-text.result.json"),"practice":practice_rows,"unreconciled_cancelled_author":gap,"releases":rels,
        "remaining_domains":list(routing_workload.DOMAINS[2:]),"wait_watchdog_seconds":1800,
        "runner_sha256":_file_digest(ROOT/"scripts/live_eval/routing_evolution_runner.py")}
    if a.dry_run:
        print(json.dumps(manifest));return 0
    with entry.GatewaySession(state,request_limit=600,port=u.port) as gateway:
        before=gateway.assert_open();assert before==post and gateway.model==old_manifest["model"]
        out=entry.phase_dir(state,"b4.2-continuation",manifest)
        scrub=SecretScrubber();scrub.register(gateway.token)
        profile={"blueprint":{"pinned_module_digests":sorted({canonical_digest(m) for doc in docs.values() for m in doc["modules"]}),"allow_prompt_changes":False},
            "credential_authority":"local","credential_env":{ref:"NOFY_CASE_SECRET_B4_GATEWAY"}}
        judge=NofyDaemonManager(repo_root=ROOT,nofyd_bin=a.nofyd_bin,nofy_bin=a.nofy_bin,scrubber=scrub,load_authoring_registries=False,
            case_host_profile=profile,concurrency=2,keep_state=True,extra_env={"NOFY_CASE_SECRET_B4_GATEWAY":gateway.token})
        d=out/"data-quality";d.mkdir(mode=0o700);rows=[];failure=None
        try:
            client=NofyHttpClient(judge.start(),judge.token,scrubber=scrub)
            pf=judge.work_dir/"b4-profile.json";pf.write_text(json.dumps(profile));pf.chmod(0o600)
            pid=subprocess.check_output([str(a.nofyd_bin),"case-host-profile-id","--file",str(pf)],text=True).strip()
            for arm,doc in docs.items():
                got,rd=publish_doc(client,doc);assert got==rels[arm] and rd==doc
            entry.write_once(d/"frozen.json",{"releases":rels,"profile":pid,"judge_state_dir":str(judge.state_dir)})
            for split in ("guard","fresh"):
                arms=["text"] if split=="guard" else ["seed","text"]
                for i,c in enumerate(c for c in cases if c["domain"]=="data-quality" and c["split"]==split):
                    for arm in arms[i%len(arms):]+arms[:i%len(arms)]:
                        row=case_eval(client,judge,gateway,"b4-data-quality",pid,c,arm,rels[arm],d,entry.write_once);rows.append(row)
                        print(json.dumps({"domain":"data-quality","case":c["id"],"arm":arm,"passed":row["passed"],"physical":row["physical_calls"]}),flush=True)
        except Exception as exc:failure=scrub.scrub_text(str(exc))
        finally:cleanup=judge.cleanup()
        after=gateway.summary()
        matched=all(sum(r[k] for r in rows)==after[g]-before[g] for k,g in COUNTERS)
        result={"domain":"data-quality","complete":len(rows)==19 and failure is None and matched and not cleanup["remaining_orphans"],
            "failure":failure,"ledger_matches":matched,"artifact_outcome":"cancelled_original_no_publication","cleanup":cleanup,
            "guard":{a:aggregate([r for r in rows if r["split"]=="guard" and r["arm"]==a]) for a in ("text",)},
            "fresh":{a:aggregate([r for r in rows if r["split"]=="fresh" and r["arm"]==a]) for a in docs},
            **{"actual_"+k:sum(r[k] for r in rows) for k,_ in COUNTERS}}
        entry.write_once(d/"summary.json",result);print(json.dumps(result),flush=True)
        domains=[result]
        if result["complete"]:
            for domain in routing_workload.DOMAINS[2:]:
                d=out/domain;d.mkdir(mode=0o700)
                r=run_domain(a,gateway,ROOT,entry.LOCAL_KEY_ENV,domain,[c for c in cases if c["domain"]==domain],d,scrub,entry.write_once)
                domains.append(r);entry.write_once(d/"summary.json",r)
                print(json.dumps({k:v for k,v in r.items() if k not in ("rows","practice")}),flush=True)
                if not r["complete"] or any(v is None or v["remaining_orphans"] for v in r["cleanup"].values()):break
        after=gateway.summary();matched=all(sum(d.get("actual_"+k,0) for d in domains)==after[g]-before[g] for k,g in COUNTERS)
        complete=len(domains)==5 and all(d["complete"] for d in domains)
        entry.write_once(out/"summary.json",{"complete":complete,"continuation_ledger_matches":matched,"original_cancelled_author_ledger_gap":gap,
            "domains":[{k:v for k,v in d.items() if k!="rows"} for d in domains],"gateway_before":before,"gateway_after":after})
        return 0 if complete and matched else 1
if __name__=="__main__":raise SystemExit(main())
