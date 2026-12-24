#!/usr/bin/env python3
"""Kill a private real nofyd at independent leaf effect / verifier boundaries.

No model or external service. Each scenario uses a freshly owned daemon and
tests only the isolated fixture. The parent process is killed by its own Popen
handle, never by process name. Reports do not retain host paths or credentials.
"""
from __future__ import annotations
import argparse
import hashlib
import json
import time
from pathlib import Path
import subprocess

from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.security import SecretScrubber
from live_eval.main_agent import DEFAULT_PROCESS_ENV

ROOT = Path(__file__).resolve().parents[1]


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode()).hexdigest()


def require(response, status):
    if response.status != status:
        raise RuntimeError(f"expected HTTP {status}: {response.status}: {response.body}")
    return response.body


def document(original, phase):
    r = lambda name: {"id": name, "version": "1"}
    delay = 8 if phase == "tool" else 0
    script = ("import json, os, sys, time\nfrom pathlib import Path\njson.load(sys.stdin)\n"
              "p=Path(os.environ['NOFY_DIRECTORY_WORKSPACE'])\n"
              "assert (p/'test.txt').read_text()=='protected'\n"
              "with (p/'source.txt').open('a') as f:\n f.write('repair\\n')\n f.flush()\n os.fsync(f.fileno())\n"
              f"time.sleep({delay})\nprint('{{}}')\n")
    return {"schema_version":1,"name":"leaf-crash","modules":[
        {"reference":r("local"),"factory":"resource.process_local","config":DEFAULT_PROCESS_ENV,"dependencies":{}},
        {"reference":r("directory"),"factory":"resource.directory","config":{"path":str(original),"access":"read_write"},"dependencies":{}},
        {"reference":r("code"),"factory":"resource.artifact","config":{"bundle":{"schema_version":1,"files":{"main.py":script}}},"dependencies":{}},
        {"reference":r("sandbox"),"factory":"resource.process_sandbox","config":{"processes":"single","cpu_seconds":20,"filesystem_mode":"workspace_write"},"dependencies":{}},
        {"reference":r("repair"),"factory":"tool.process","config":{"contract":{"name":"repair","effect":"non_idempotent"},"entrypoint":"main.py","directories":{"WORKSPACE":"workspace"}},"dependencies":{"environment":r("local"),"artifact":r("code"),"sandbox":r("sandbox"),"workspace":r("directory")}}
        ],"programs":{"main":{"kind":"tool","definition":{"name":"leaf-repair","tool_packs":[r("repair")]},"call":{"id":"repair","name":"repair","arguments":{}}}}}


def run(args, phase):
    manager=NofyDaemonManager(repo_root=ROOT,nofyd_bin=Path(args.nofyd_bin),nofy_bin=Path(args.nofy_bin),load_authoring_registries=False,concurrency=2,scrubber=SecretScrubber())
    result={"phase":phase,"status":"incomplete"}
    try:
        manager.prepare_workspace()
        original=manager.omni_ws_dir
        marker=original/"source.txt"
        marker.write_text("parent-original")
        doc=document(original,phase)
        helper=manager.proc_daemon_bin
        grants=[{"path":v["path"],"canonical_path":str(Path(v["path"]).resolve(strict=True)),"execute":v.get("execute",False)} for v in DEFAULT_PROCESS_ENV["paths"]]
        config={"blueprint":{"pinned_module_digests":[digest(m) for m in doc["modules"]],"leaf_process":{"helper_path":str(helper),"helper_digest":hashlib.sha256(helper.read_bytes()).hexdigest(),"runtime_mounts":grants}},"credential_authority":"leaf-crash"}
        profile_file=manager.work_dir/"profile-id.json"
        profile_file.write_text(json.dumps(config))
        profile_file.chmod(0o600)
        profile=subprocess.check_output([args.nofyd_bin,"case-host-profile-id","--file",str(profile_file)],text=True).strip()
        manager.case_host_profile=config
        client=NofyHttpClient(manager.start(),manager.token,scrubber=manager.scrubber)
        release=require(client.request("POST","/api/v1/releases/deploy",payload={"mode":"publish","source":{"document":doc}}),200)["release"]
        verifier_delay=8 if phase=="verifier" else 0
        verifier=f"from pathlib import Path; import os,time; p=Path(os.environ['NOFY_EVAL_WORKSPACE']); assert (p/'source.txt').read_text()=='before\\nrepair\\n'; assert (p/'test.txt').read_text()=='protected'; time.sleep({verifier_delay}); print('{{}}')"
        case={"id":"repair","timeout_ms":90000,"workspace":{"files":{"source.txt":"before\n","test.txt":"protected"},"readonly_paths":["test.txt"]},
            "verifier":{"program":"python3","processes":"single","timeout_ms":20000,"args":["-I","-B","-c",verifier]},"assertions":{"expected_status":"completed"}}
        if phase=="standalone":
            exported=client.release_inspect(release,view="deployment")
            require(exported,200)
            artifact=manager.work_dir/"locked-deployment.json"
            artifact.write_bytes(exported.raw);artifact.chmod(0o600)
            case_file=manager.work_dir/"case.json"
            case_file.write_text(json.dumps(case));case_file.chmod(0o600)
            retired=manager.work_dir/"retired-original"
            original.rename(retired)
            clean=manager.work_dir/"clean-scoring-state"
            cmd=[args.nofyd_bin,"case-host-evaluate","--profile-file",str(profile_file),"--deployment",str(artifact),
                 "--case-file",str(case_file),"--state-dir",str(clean),"--trial","clean-replay","--program","main"]
            first=json.loads(subprocess.check_output(cmd,text=True,timeout=60))
            second=json.loads(subprocess.check_output(cmd,text=True,timeout=60))
            authority=clean/"eval"/"case-hosts"/first["case_evidence"]["authority"]
            manifest=json.loads((authority/"case.json").read_text())
            ws=Path(manifest["workspace"]["path"])
            result["original_path_retired"]=not original.exists()
            result["source_release_distinct"]=first["case_effective_release"]!=release
            result["marker_once"]=(ws/"source.txt").read_text()=="before\nrepair\n"
            result["parent_intact"]=(retired/"source.txt").read_text()=="parent-original"
            result["exact_replay"]=first["passed"] and second["passed"] and all(first[k]==second[k] for k in ("run_id","case_effective_release","case_evidence_digest","case_verifier_evidence"))
            if not all(result[k] for k in ("original_path_retired","source_release_distinct","marker_once","parent_intact","exact_replay")):
                raise RuntimeError("standalone clean execution/replay evidence failed")
            result["status"]="recovery_verified"
            return result
        require(client.eval_run({"eval_id":"crash-eval","system":doc["name"],"program":"main","candidate_release":release,"case_host":profile,"use_baseline_cache":False,"thresholds":{"min_pass_rate":1.0},"cases":[case]}),202)
        case_root=manager.state_dir/"eval"/"case-hosts"
        deadline=time.monotonic()+45
        started=None
        workspace=None
        authority=None
        while time.monotonic()<deadline:
            for manifest in case_root.glob("*/case.json"):
                data=json.loads(manifest.read_text())
                ws=Path(data["workspace"]["path"])
                source=ws/"source.txt"
                if not source.is_file() or source.read_text()!="before\nrepair\n":
                    continue
                status=manifest.parent/"host/eval/retained-verifier"
                if phase=="verifier":
                    if not (status/"verifier-started.json").exists() or (status/"verifier-completed.json").exists():
                        continue
                    started=(status/"verifier-started.json").read_bytes()
                elif (status/"verifier-started.json").exists():
                    raise RuntimeError("tool crash window missed")
                workspace=ws
                authority=manifest.parent
                break
            if workspace is not None:
                break
            time.sleep(.02)
        if workspace is None or authority is None:
            raise RuntimeError("did not reach requested crash boundary")
        killed=manager.kill_hard()
        result["killed_owned_nofyd"]=killed is not None
        client=NofyHttpClient(manager.start(),manager.token,scrubber=manager.scrubber)
        diag,timed_out=client.eval_poll_until_terminal("crash-eval",timeout_sec=120)
        result["verdict"]=diag.body.get("verdict")
        result["timed_out"]=timed_out
        result["marker_once"]=workspace.joinpath("source.txt").read_text()=="before\nrepair\n"
        result["parent_intact"]=marker.read_text()=="parent-original"
        intents=manager.state_dir/"eval"/"case-admission-intents"
        result["dispatch_fence_retained"]=(intents/(authority.name+".dispatch")).is_file()
        result["original_case_authority_retained"]=len(list(case_root.glob("*/case.json")))==1
        if phase=="verifier":
            v=authority/"host/eval/retained-verifier"
            result["unknown_verifier_not_replayed"]=(v/"verifier-started.json").read_bytes()==started and not (v/"verifier-completed.json").exists() and result["verdict"]!="passed"
        else:
            result["unknown_verifier_not_replayed"]=None
        if not all(result[k] for k in ("killed_owned_nofyd","marker_once","parent_intact","dispatch_fence_retained","original_case_authority_retained")) or timed_out:
            raise RuntimeError("recovery evidence missing or duplicate effect")
        if phase=="verifier" and not result["unknown_verifier_not_replayed"]:
            raise RuntimeError("unknown verifier did not fail closed")
        if result["verdict"] not in ("passed","rejected","error","failed"):
            raise RuntimeError("unexpected terminal verdict")
        result["status"]="recovery_verified"
    except Exception as e:
        result["status"]="failed"
        result["error"]=manager.scrubber.scrub_text(str(e))
    finally:
        result["cleanup"]=manager.cleanup()
    return result


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--nofyd-bin",required=True)
    p.add_argument("--nofy-bin",required=True)
    p.add_argument("--phase",choices=("tool","verifier","standalone","both","all"),default="all")
    p.add_argument("--out",required=True)
    args=p.parse_args()
    phases=("tool","verifier","standalone") if args.phase=="all" else ("tool","verifier") if args.phase=="both" else (args.phase,)
    results=[run(args,phase) for phase in phases]
    Path(args.out).write_text(json.dumps(results,indent=2)+"\n")
    print(json.dumps(results))
    return int(any(r["status"]!="recovery_verified" for r in results))


if __name__=="__main__":
    raise SystemExit(main())
