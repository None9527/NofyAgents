"""C7: a real maintained project, twelve evolving goals, blinded native checks."""
from __future__ import annotations
import hashlib
import json
import time
from pathlib import Path
from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project,main_agent_preset_version
from .real_longitudinal_runner import write_fixture
from .security import SecretScrubber
from .project_convergence_corpus import project,canonical_hash
from .project_convergence_probe import SnapshotProbe
from . import project_convergence_reference


def sha(value):
    return hashlib.sha256(value).hexdigest()


def snapshot(workspace):
    """Read only the isolated campaign workspace; never follow symlinks."""
    if workspace.is_symlink():
        raise ValueError("candidate workspace root is a symlink")
    root=workspace.resolve(strict=True)
    files={}
    for path in sorted(root.rglob("*")):
        rel=path.relative_to(root)
        if path.is_symlink():
            raise ValueError("candidate workspace contains a symlink")
        if not path.is_file() or any(part.startswith(".") or part=="__pycache__" for part in rel.parts):
            continue
        if path.suffix not in (".py",".md") and rel.name!="README":
            continue
        data=path.read_bytes()
        # This is the existing independent verifier fixture transport's
        # explicit bound, not a Runtime/filesystem or context limit.
        if len(data)>1_000_000 or len(files)>=100:
            raise ValueError("code snapshot exceeds verifier fixture transport")
        files[rel.as_posix()]=data.decode("utf-8")
    return files


def calibrate(probe, raw, hidden, stages, out, write_once):
    reference=Path(project_convergence_reference.__file__).read_text()
    # Old CI contract has three fields before turn 10; final reference adds
    # failed_steps. Validate both distinct versions, not just final output.
    old_reference=reference.replace('if __name__ == "__main__":','''_dispatch_extended = dispatch
def dispatch(argv):
    result = _dispatch_extended(argv)
    if argv[0] == "ci": result.pop("failed_steps", None)
    return result

if __name__ == "__main__":''',1)
    docs=("weather flights vehicles ci bundle version. Portable analytics CLI, standard-library only. "
          "Input source hashes and actual field semantics are documented; invalid input must fail.\n")*5
    for label,stage,code,correct in (
            ("calibrate-bad",stages[-1],"print('{}')",False),
            ("calibrate-prior-contract",stages[8],old_reference,True),
            ("calibrate-final-contract",stages[-1],reference,True)):
        result=probe.verify(label,raw|hidden|{"reportkit.py":code,"README.md":docs},stage)
        write_once(out/(label+".json"),result)
        print(json.dumps({"control":label,"native_complete":result["native_complete"],"passed":result["passed"],"target":correct}),flush=True)
        if not result["native_complete"] or result["passed"]!=correct:
            raise RuntimeError("native project control mismatch: "+label)


def run_project_convergence(args,gateway,*,root,key_env,phase_dir,write_once,task_result):
    raw,provenance,hidden,stages=project(args.public_dir)
    settings={"max_output_tokens":args.eval_max_output_tokens,"reasoning_effort":args.eval_reasoning_effort}
    out=phase_dir(args.state_dir,"c7-project-convergence",{"protocol":"nofy.c7.project-convergence/v1",
        "model":gateway.model,"preset_version":main_agent_preset_version(),"source_sha256":provenance,
        "hidden_input_sha256":{n:sha(v.encode()) for n,v in hidden.items()},
        "stages":stages,"settings":settings,"observer_seconds":args.observer_seconds,
        "restart_before":[4,8,11],"reference_sha256":sha(Path(project_convergence_reference.__file__).read_bytes()),
        "expected_score_digest":canonical_hash(stages)})
    scrub=SecretScrubber();scrub.register(gateway.token)
    probe=None;manager=None;rows=[];cleanup={};failure=None
    try:
        probe=SnapshotProbe(root,args.nofyd_bin,args.nofy_bin)
        calibrate(probe,raw,hidden,stages,out,write_once)
        manager=NofyDaemonManager(repo_root=root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
            api_key_env=key_env,scrubber=scrub,concurrency=4,keep_state=True)
        client=NofyHttpClient(manager.start(),manager.token,scrubber=scrub)
        dep=deploy_main_agent_project(client,project_id="c7-maintained-project",system_name="c7-maintained-project",
            base_url=gateway.base_url,model=gateway.model,workspace_dir=manager.omni_ws_dir,has_api_key=True,
            api_key_ref=manager.api_key_ref,settings_overrides={"max_concurrency":4,**settings})
        for filename,text in raw.items():write_fixture(manager.omni_ws_dir/filename,text)
        write_once(out/"initial-workspace.json",{"source_sha256":provenance,"release":dep["release"]})
        session=None;previous=None
        for index,stage in enumerate(stages,1):
            restart_ms=0
            if index in (4,8,11):
                start=time.monotonic()
                client=NofyHttpClient(manager.restart(hard_kill=True),manager.token,scrubber=scrub)
                restart_ms=int((time.monotonic()-start)*1000)
            prompt=("Continue maintaining the same local analytics program. Source evidence files in the workspace "
                    "are seattle-weather.csv, flights-2k.json, cars.json and build-run.json; never modify them. "
                    "The requested changes supersede only explicitly stated prior requirements. Use your own judgment "
                    "about decomposition and verification; do not use external sources or install packages. "
                    +stage["description"])
            if index>1 and previous is False:
                prompt+=" The preceding independent verifier did not accept the previous implementation. Review prior requirements and correct any defects while fulfilling this turn; no hidden test data or expected answers are available."
            prompt+=" Make actual changes to the program and report when done."
            prior_session=session
            record=task_result(client,gateway,{"id":stage["id"],"prompt":prompt,"expected":"DONE",
                                "timeout_sec":args.observer_seconds,"approval_policy":"auto_approve_effects"},
                               dep,out,scrub,session_id=session)
            session=record["session_id"]
            infra=("terminal","ledger","confirmed_usage","physical_dispatch","settled_gateway")
            source_ok=all((manager.omni_ws_dir/f).is_file() and not (manager.omni_ws_dir/f).is_symlink()
                          and sha((manager.omni_ws_dir/f).read_bytes())==digest for f,digest in provenance.items())
            same_session=prior_session is None or prior_session==session
            if not all(record["checks"].get(k,False) for k in infra) or not source_ok or not same_session:
                raise RuntimeError("incomplete model execution or source/session integrity violation")
            candidate=snapshot(manager.omni_ws_dir)
            hidden_collision=set(candidate)&(set(raw)|set(hidden))
            if hidden_collision:raise RuntimeError("candidate paths conflict with independent fixture")
            # Native read-only sandbox child receives source and invocation
            # evidence. The candidate sees no oracle answer; compare its
            # output digests outside the sandbox using the archived receipt.
            start=time.monotonic()
            verification=probe.verify("candidate-"+stage["id"],raw|hidden|candidate,stage)
            verifier_ms=int((time.monotonic()-start)*1000)
            write_once(out/(stage["id"]+".independent.json"),verification)
            row={"stage":stage["id"],"passed":verification["passed"],"checks":verification["actual"],
                 "source_unchanged":source_ok,"same_session":same_session,"restart_ms":restart_ms,
                 "native_verification_ms":verifier_ms,"model_wall_ms":record["wall_ms"],
                 "physical_attempts":record["gateway_after"]["admitted_attempts"]-record["gateway_before"]["admitted_attempts"],
                 "tokens":record["stats"]["total_confirmed_tokens"],"human_gates":record["stats"]["human_gate_events"],
                 "approval_pauses":record["stats"]["approval_events"],"tool_errors":record["stats"]["tool_errors"],
                 "snapshot_sha256":{n:sha(v.encode()) for n,v in candidate.items()},
                 # Completion prose not a required output format for a
                 # code-maintenance task. Independent behavior is decisive.
                 "completion_word_matched":record["checks"]["goal"]}
            rows.append(row);write_once(out/(stage["id"]+".project.json"),row)
            print(json.dumps(row,ensure_ascii=False),flush=True)
            if not verification["native_complete"]:raise RuntimeError("independent native probe incomplete")
            previous=row["passed"]
    except Exception as e:
        failure=scrub.scrub_text(str(e))
    finally:
        if manager is not None:cleanup["agent"]=manager.cleanup()
        if probe is not None:cleanup["verifier"]=probe.close()
    summary={"complete":failure is None and len(rows)==len(stages),"rows":rows,
             "failure":failure,"cleanup":cleanup,"gateway":gateway.summary()}
    write_once(out/"summary.json",summary)
    print(json.dumps({"complete":summary["complete"],"passed":sum(r["passed"] for r in rows),
                      "rows":len(rows),"failure":failure,"gateway":summary["gateway"]}),flush=True)
    return 0 if summary["complete"] else 1
