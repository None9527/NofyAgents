"""Continue the already-admitted C4 session after a harness pause.

The original campaign and result/intent records stay immutable. No original
goal is submitted again. The existing physical gateway authority and pending
run ID are reopened; only previously unadmitted follow-up goals may be sent.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import runpy
import time

from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .real_corpus import continuity_cases
from .security import SecretScrubber


def read(path):
    return json.loads(path.read_text())


def reopen(args, source, arm, scrub, key_env):
    original=read(source/f"{arm}-host.json")
    state=Path(original["state_dir"]).resolve(strict=True)
    work=state.parent
    if (state.name!="state" or work.parent!=Path("/tmp") or not work.name.startswith("nofy-live-eval-")
            or work.stat().st_mode & 0o077 or not (state/"runtime.sqlite").is_file()):
        raise ValueError("not an isolated retained C4 authority")
    manager=NofyDaemonManager(repo_root=args.root,nofyd_bin=args.nofyd_bin,nofy_bin=args.nofy_bin,
        api_key_env=key_env,scrubber=scrub,concurrency=4,keep_state=True)
    manager.work_dir,manager.state_dir=work,state
    manager.daemon_tmp_dir=work/"daemon_tmp"
    manager.omni_ws_dir=manager.eval_ws_dir=work/"omni_ws"
    manager.omni_ws_sentinel=manager.omni_ws_dir/".omni_host_ws_sentinel"
    manager.xdg_config_home=work/"xdg"
    manager.access_file=work/"access.json"
    manager.empty_cli_config=work/"empty-cli.toml"
    manager.start_count=max(int(f.stem.rsplit("-",1)[1]) for f in work.glob("nofyd-start-*.log"))
    for path in (manager.daemon_tmp_dir,manager.omni_ws_dir,manager.access_file,manager.empty_cli_config):
        if not path.exists(): raise ValueError("retained host incomplete")
    try:
        client=NofyHttpClient(manager.start(),manager.token,scrubber=scrub)
        deploy={"system":"autonomy-"+arm,"release":original["release"]}
        client.expect_ok(client.release_inspect(deploy["release"]), "verify retained release")
        return manager,client,deploy
    except BaseException:
        manager.cleanup()
        raise


def continue_corpus(args):
    r=runpy.run_path(str(args.root/"scripts/run-full-agent-eval.py"))
    GatewaySession,phase_dir,write_once=r["GatewaySession"],r["phase_dir"],r["write_once"]
    task_result,finish=r["task_result"],r["finish_task_result"]
    original=args.state_dir/"real-corpus"
    interrupted=read(original/"direct-continuity-original-audit.result.json")
    first=read(original/"direct-continuity-original-audit.run.json")
    original_summary=read(original/"summary.json")
    if (original_summary["complete"] or original_summary["executed"]!=8 or
        interrupted["result"]["status"]!="paused" or interrupted["result"]["run_id"]!=first["run_id"]
        or interrupted["session_id"]!=first["session_id"] or interrupted["stats"]["approval_events"]<1):
        raise RuntimeError("original paused experiment does not match recovery contract")
    files,cases=continuity_cases(args.codec_profile,args.segmented_profile)
    with GatewaySession(args.state_dir,request_limit=600,port=args.gateway_port) as gateway:
        before=gateway.assert_open()
        for key in ("admitted_attempts","confirmed_input_tokens","confirmed_output_tokens","states"):
            if before[key]!=interrupted["gateway_after"][key]:
                raise RuntimeError("original gateway changed; do not retry")
        out=phase_dir(args.state_dir,"real-corpus-continuation",{
            "protocol":"nofy.full-agent-eval/v1","original_phase":"real-corpus","original_run":first,
            "original_result_immutable":True,"approval_policy":"auto_approve_effects",
            "model":gateway.model,"cases":cases,"gateway_before":before})
        scrub=SecretScrubber();scrub.register(gateway.token)
        records=[];cleanup={};failure=None
        for arm in ("direct","main"):
            manager=None
            try:
                manager,client,dep=reopen(args,original,arm,scrub,r["LOCAL_KEY_ENV"])
                for filename,content in files.items():
                    path=manager.omni_ws_dir/filename
                    if path.exists():
                        if read(path)!=json.loads(content):raise ValueError("retained fixture changed")
                    else:write_once(path,json.loads(content))
                spec=dict(cases[0],id=f"{arm}-{cases[0]['id']}",approval_policy="auto_approve_effects")
                if arm=="direct":
                    rid=first["run_id"]
                    observed=client.expect_ok(client.run_inspect(rid,view="result"),"read original run")
                    if observed.get("status")!="paused":
                        raise RuntimeError("original run no longer paused")
                    write_once(out/"direct-original-resume.intent.json",{"run_id":rid,"same_session":True,
                        "gateway_before":before,"original_gateway_before":interrupted["gateway_before"]})
                    initial=finish(client,gateway,spec,dep,out,scrub,rid=rid,session_id=first["session_id"],
                                   before=interrupted["gateway_before"],t0=time.monotonic(),
                                   wall_prefix_ms=interrupted["wall_ms"])
                else:
                    initial=task_result(client,gateway,spec,dep,out,scrub)
                records.append({"arm":arm,"turn":1,"resumed_existing":arm=="direct",
                     "passed":initial["passed"],"checks":initial["checks"],"model_calls":initial["stats"]["model_calls"],
                     "malformed_tool_calls":initial["stats"]["malformed_tool_calls"],"approval_events":initial["stats"]["approval_events"],
                     "wall_ms":initial["wall_ms"],"hard_restart_before":False})
                if not all(initial["checks"].get(k,False) for k in ("terminal","ledger","confirmed_usage","physical_dispatch","settled_gateway")):
                    raise RuntimeError("first goal lacks complete evidence; do not submit follow-up")
                client=NofyHttpClient(manager.restart(hard_kill=True),manager.token,scrubber=scrub)
                follow=task_result(client,gateway,dict(cases[1],id=f"{arm}-{cases[1]['id']}",approval_policy="auto_approve_effects"),
                    dep,out,scrub,session_id=initial["session_id"])
                records.append({"arm":arm,"turn":2,"resumed_existing":False,"passed":follow["passed"],"checks":follow["checks"],
                    "model_calls":follow["stats"]["model_calls"],"malformed_tool_calls":follow["stats"]["malformed_tool_calls"],
                    "approval_events":follow["stats"]["approval_events"],"wall_ms":follow["wall_ms"],"hard_restart_before":True})
                if not all(follow["checks"].get(k,False) for k in ("terminal","ledger","confirmed_usage","physical_dispatch","settled_gateway")):
                    raise RuntimeError("follow-up lacks complete evidence")
            except Exception as error:
                failure=scrub.scrub_text(str(error))
                break
            finally:
                if manager is not None:cleanup[arm]=manager.cleanup()
        report={"complete":failure is None and len(records)==4,"records":records,"gateway":gateway.summary(),
            "failure":failure,"cleanup":cleanup}
        write_once(out/"summary.json",scrub.scrub_obj(report))
        print(json.dumps({"complete":report["complete"],"records":records,"gateway":report["gateway"],"failure":failure},ensure_ascii=False),flush=True)
        return 0 if report["complete"] else 1


if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    for k in ("root","state-dir","nofyd-bin","nofy-bin","codec-profile","segmented-profile"):
        p.add_argument("--"+k,type=Path,required=True)
    p.add_argument("--gateway-port",type=int,required=True)
    raise SystemExit(continue_corpus(p.parse_args()))
