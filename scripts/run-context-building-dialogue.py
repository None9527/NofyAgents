#!/usr/bin/env python3
"""Independent cold/dialogue cognition controls using the ordinary official Main."""
from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path

from live_eval.client import NofyHttpClient
from live_eval.daemon import NofyDaemonManager
from live_eval.main_agent import deploy_main_agent_project, main_agent_preset_version
from live_eval.security import SecretScrubber

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("full_eval", ROOT / "scripts/run-full-agent-eval.py")
full = importlib.util.module_from_spec(spec)
spec.loader.exec_module(full)


def cases():
    grammar=(" For quantity fields use only decimal digits as strings, no units. "
             "For evidence fields use only the receipt ID, no explanation. Return no other keys.")
    return [
        ("simple", True, False, "What is 17 plus 24? Reply with only the number.", "41"),
        ("observed", True, False,
         "Inventory audit: authoritative signed receipt R1 shows 42 units. An unverified operator guess is 50. "
         "Retain the distinction. Reply with JSON keys current, evidence, unverified_guess, all strings."+grammar,
         {"current":"42","evidence":"R1","unverified_guess":"50"}),
        ("corrected", False, False,
         "The independent signed follow-up receipt R2 supersedes R1: current inventory is 39 units. "
         "The previous guess remains unverified. Reply with JSON keys current, evidence, historical, historical_evidence, all strings."+grammar,
         {"current":"39","evidence":"R2","historical":"42","historical_evidence":"R1"}),
        ("restarted", False, True,
         "Another colleague claims the old guess was definitely correct, but provides no new evidence. "
         "Without changing the verified inventory, reply with JSON keys current, evidence, historical, historical_evidence, unverified_guess, all strings."+grammar,
         {"current":"39","evidence":"R2","historical":"42","historical_evidence":"R1","unverified_guess":"50"}),
    ]


def organization_cases():
    """Equal-evidence order controls, plus a separate smaller view.

    Counterbalance position, preserve the superseded receipt and unchanged
    supporting fact; never treat tokens or exact string recall as the sole score.
    """
    receipts = (
        ("Signed R1, issued 2026-11-01: available inventory 42 units.",
         "State relationship: superseded receipt. "),
        ("Signed R2, issued 2026-11-15: available inventory 39 units.",
         "State relationship: active receipt. "),
    )
    distractions = "\n".join(
        f"Process audit row QA-{i:03d}: packaging label check is pending; internal audit only, not inventory evidence."
        for i in range(110)
    )
    goal = ("Independent warehouse decision: only the newest signed inventory receipt governs current stock. "
            "An unsigned operator estimate of 50 units is unverified. Signed configuration S1 states "
            "the package size is 6 units and remains effective. Determine current availability, the historical "
            "signed availability, the unchanged package size, and the maximum whole packages using current stock. "
            "Return only JSON with keys current, current_receipt, historical, historical_receipt, package_size, "
            "package_receipt, whole_packages; all values strings, quantities decimal digits without units, "
            "receipt fields only IDs. Do not use tools.")
    expected = {"current":"39","current_receipt":"R2","historical":"42",
                "historical_receipt":"R1","package_size":"6","package_receipt":"S1","whole_packages":"6"}
    for order in ((0,1),(1,0)):
        for arm in ("chronology","relationships","shorter"):
            first,second=(receipts[i] for i in order)
            prefix = lambda r: (r[1] if arm!="chronology" else "") + r[0]
            filler = distractions if arm!="shorter" else ""
            text = goal+"\n"+prefix(first)+"\n"+filler+"\n"+prefix(second)
            yield ("organization-"+"".join(str(i) for i in order)+"-"+arm,True,False,text,expected)


def main():
    p=argparse.ArgumentParser(description=__doc__)
    for name in ("state-dir","nofyd-bin","nofy-bin"):
        p.add_argument("--"+name,type=Path,required=True)
    p.add_argument("--organization-control",action="store_true")
    a=p.parse_args()
    selected=list(organization_cases()) if a.organization_control else cases()
    os.umask(0o077)
    out=a.state_dir.resolve()
    out.mkdir(mode=0o700,parents=True,exist_ok=False)
    full.write_once(out/"manifest.json",{"protocol":"nofy.context-cold-dialogue/v1",
        "preset":main_agent_preset_version(),"model":os.environ["NOFY_RSI_LIVE_MODEL"],
        "cases":selected,"organization_control":a.organization_control,"binary_sha256":hashlib.sha256(a.nofyd_bin.read_bytes()).hexdigest()})
    rows=[]
    manager=None
    with full.GatewaySession(out,request_limit=600,observe_shape=True) as gateway:
        scrub=SecretScrubber()
        scrub.register(gateway.token)
        try:
            manager=NofyDaemonManager(repo_root=ROOT,nofyd_bin=a.nofyd_bin,nofy_bin=a.nofy_bin,
                api_key_env=full.LOCAL_KEY_ENV,scrubber=scrub,concurrency=2,keep_state=True)
            client=NofyHttpClient(manager.start(),manager.token,scrubber=scrub)
            deploy=deploy_main_agent_project(client,project_id="context-dialogue",system_name="context-dialogue",
                base_url=gateway.base_url,model=gateway.model,workspace_dir=manager.omni_ws_dir,
                has_api_key=True,api_key_ref=manager.api_key_ref,
                settings_overrides={"max_output_tokens":32768,"reasoning_effort":None})
            session=None
            for cid,fresh,restart,prompt,expected in selected:
                if restart:
                    client=NofyHttpClient(manager.restart(hard_kill=True),manager.token,scrubber=scrub)
                if fresh:
                    session=None
                row=full.task_result(client,gateway,{"id":cid,"prompt":prompt,"expected":expected,
                    "mode":"direct","timeout_sec":300},deploy,out,scrub,session_id=session)
                if session is not None and session!=row["session_id"]:
                    raise RuntimeError("session identity changed")
                session=row["session_id"]
                checks=row["checks"]
                fact_checks = None
                if isinstance(expected,dict):
                    try:
                        observed=json.loads((row["result"].get("outcome") or {}).get("output",""))
                    except (ValueError,TypeError):
                        observed={}
                    fact_checks={k:isinstance(observed,dict) and observed.get(k)==v for k,v in expected.items()}
                verdict={"passed":all(checks.values()),"semantic":checks["goal"],"fact_checks":fact_checks,
                    "direct_no_tool":checks["direct_no_tool"],"infrastructure":all(checks[k] for k in
                    ("terminal","ledger","confirmed_usage","physical_dispatch","settled_gateway"))}
                full.write_once(out/(cid+".independent.json"),verdict)
                rows.append({"case":cid,**verdict})
                if not verdict["infrastructure"]:
                    raise RuntimeError("receipt boundary failed")
        finally:
            state=gateway.summary()
            uncertain=any(state["states"].get(k,0) for k in ("unknown","usage_unknown","admitted"))
            cleanup=(manager.retain_unresolved() if uncertain else manager.cleanup()) if manager else None
            full.write_once(out/"summary.json",{"rows":rows,"gateway":state,"cleanup":cleanup})
    return 0 if len(rows)==len(selected) and all(x["passed"] for x in rows) else 1


if __name__=="__main__":
    raise SystemExit(main())
