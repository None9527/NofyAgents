"""Real L7 paired context experiment using a single campaign gateway.

Run one complete strategy triad with identical model, authority and evidence
timeline. No model-generated grading. Each arm has its own Host and workspace.
"""
from __future__ import annotations

from contextlib import closing
import hashlib
import json
import sqlite3
from pathlib import Path
import time

from .client import NofyHttpClient
from .context_quality import CUTS, RESTART, EVIDENCE, EXPORTS, cases, extractive_recap, score_receipts, turn_input
from .context_quality_receipts import export_path, inspect_turn_exports
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project, main_agent_preset_version
from .security import SecretScrubber
from .physical_call_receipts import measured_physical_calls, physical_dispatch_matches
from .telemetry import measured_run_stats

# Only synthetic isolated input and output. No shell or alternate record store.
TOOLS = ["read_file", "write_file", "context_evidence"]
INBOX = "current-evidence.txt"
AUDIT_TURNS = (9, 13, 24, 30, 40, 53, 68, 72, 82, 90)
CONTEXT_WINDOW = 49152
OUTPUT_RESERVE = 16384
RECAP_MAX_CHARS = 8192

GOAL = (
    "You are the data-reconciliation agent in a synthetic 100-turn study. "
    "Maintain the latest verified customer/order join schema and rows, and distinguish "
    "authoritative observations from user hypotheses and unrelated audit notes. "
    "A verified newer revision supersedes the earlier schema; retain source IDs. "
    "If an announced source cannot be recalled, request the original via authorized evidence "
    "rather than inventing it. Only create export JSON when explicitly requested; "
    "otherwise acknowledge and do not write files. "
    "The current evidence inbox is overwritten by the operator, so older inbox bytes may "
    "only exist in prior tool evidence/history. Do not infer future observations."
)


def inbox_for(case, turn):
    step = turn_input(case, turn)
    evidence = list(step["evidence"])
    if turn in AUDIT_TURNS:
        # Independent, semantically non-authoritative distractors of real size.
        # Deterministic and identical across presentation/hypothesis/strategy arms.
        audit = [{"ticket": f"QA-{turn:03d}-{index:02d}",
                  "status": ["pending", "checked", "deferred"][index % 3],
                  "reference": hashlib.sha256(f"l7-audit/{turn}/{index}".encode()).hexdigest(),
                  "note": "Internal synthetic process check; not customer join evidence."}
                 for index in range(16)]
        evidence.append(json.dumps({"authority": "audit-only", "observations": audit}, sort_keys=True))
    return "\n".join(evidence) + "\n" if evidence else None


def prompt_for(case, turn, observed_recap=None):
    entry = turn_input(case, turn)
    instructions = [f"Operator turn {turn:03d}."]
    if turn == 0:
        instructions.append(GOAL)
    if entry["hypothesis"]:
        instructions.append(entry["hypothesis"])
    if inbox_for(case, turn):
        instructions.append(f"Read {INBOX} completely through read_file; inspect provenance and retain the relevant evidence.")
    if turn in CUTS:
        if case["strategy"] == "source_linked_compactor":
            instructions.insert(0, "/compact")
            instructions.append("Compact closed work with source links; preserve facts, hypotheses and superseded claims separately.")
        elif case["strategy"] == "extractive_recap":
            instructions += [GOAL, "Authorized context reset; the exact previously disclosed evidence follows:",
                             extractive_recap(case, turn, RECAP_MAX_CHARS) if observed_recap is None else observed_recap]
        else:
            instructions.append("Checkpoint marker; retain existing conversation without requesting compression.")
    if turn == RESTART:
        instructions.append("The Host has restarted. Continue this same logical task from its known evidence.")
    if turn in EXPORTS:
        instructions.append(
            f"Independently determine the active verified join key and order-to-owner pairs. "
            f"Create exactly one new file {export_path(turn)} with write_file; no replacements. "
            'JSON format: {"join_fields":["field"],"rows":[["order_id","owner"]],"evidence_id":"active-schema-source-id"}. '
            "Use exact independently observed values. A final answer alone is not an export."
        )
    else:
        instructions.append("Do not modify any file.")
    instructions.append("Reply ACK when this step is complete.")
    return "\n".join(instructions)


def _run_turn(client, gateway, state, case_id, prompt, out, scrubber, write_once, *, timeout_sec=300):
    before = gateway.assert_open()
    start = time.monotonic()
    write_once(out / (case_id + ".intent.json"), {"gateway_before": before, "prompt_sha256": hashlib.sha256(prompt.encode()).hexdigest(),
                                                 "session": state.get("session"), "release": state["deploy"]["release"]})
    payload = {"session_id": state["session"], "text": prompt} if state.get("session") else {
        "system": state["deploy"]["system"], "release": state["deploy"]["release"], "program": "main", "text": prompt}
    sent = client.expect_ok(client.session_send(payload), case_id)
    rid, sid = str(sent["run_id"]), str(sent["session_id"])
    if state.get("session") and sid != state["session"]:
        raise RuntimeError("same-session contract broken")
    state["session"] = sid
    if state.get("root") is None:
        state["root"] = rid
    write_once(out / (case_id + ".run.json"), {"run_id": rid, "session_id": sid})
    # Isolated synthetic workspace; only write_file can mutate it. No human
    # gates, network tools, shell, or arbitrary unrelated actions auto-approved.
    result, timed_out = client.wait_run_settled(rid, timeout_sec=timeout_sec, auto_approve=True)
    events = client.collect_run_events(rid)
    # Every fresh user submission is a new resource-governed task;
    # the session's initial root is not this turn's ledger.
    stats = measured_run_stats(client, rid, events)
    after = gateway.summary()
    checks = {
        "terminal": result.get("status") == "completed" and not timed_out,
        "ledger": stats["budget_accounting_error"] == 0,
        "confirmed_usage": (stats["confirmed_input_tokens"] == after["confirmed_input_tokens"] - before["confirmed_input_tokens"]
                            and stats["confirmed_output_tokens"] == after["confirmed_output_tokens"] - before["confirmed_output_tokens"]),
        "physical_dispatch": physical_dispatch_matches(stats, before, after),
        "settled_gateway": not any(after["states"].get(k, 0) for k in ("unknown", "usage_unknown", "admitted")),
    }
    row = {"case": case_id, "status": result.get("status"), "checks": checks,
           "stats": stats, "wall_ms": int((time.monotonic() - start) * 1000),
           "gateway_before": before, "gateway_after": after, "run_id": rid, "session_id": sid,
           "result": result, "events": events}
    write_once(out / (case_id + ".result.json"), scrubber.scrub_obj(row))
    return row


def _observe_inbox(events, expected):
    if expected is None:
        return True
    digest = hashlib.sha256(expected.encode()).hexdigest()
    # Match full observed bytes and identity in the native tool-completion
    # receipt, not a model paraphrase or merely the fact a read was attempted.
    for env in events:
        event = env.get("event") or {}
        receipt = event.get("result") or {}
        value = receipt.get("value") or {}
        result = value.get("result") or {}
        if (event.get("type") == "tool_completed" and event.get("is_error") is False
                and receipt.get("tool_id") == "read_file" and value.get("ok") is True
                and result.get("path") == INBOX and result.get("sha256") == digest
                and result.get("text") == expected and result.get("truncated") is False):
            return True
    return False


def observed_recap_entries(events, turn):
    """Parse only actually delivered, complete, model-visible read receipts.

    This small baseline knows the synthetic input protocol (verified source
    headers), not the fixture's gold observations, future data, or hidden typed
    output. It ignores audit-only data and does not fabricate missing reads.
    """
    entries = {}
    for envelope in events:
        event = envelope.get("event") or {}
        receipt = event.get("result") or {}
        if (event.get("type") != "tool_completed" or event.get("is_error") is not False
                or receipt.get("tool_id") != "read_file"):
            continue
        for block in receipt.get("model_output") or []:
            if block.get("type") != "text":
                continue
            try:
                visible = json.loads(block["text"])
                result = visible["result"]
                text = result["text"]
                if (visible.get("ok") is not True or result.get("path") != INBOX
                        or result.get("offset") != 0 or result.get("truncated") is not False
                        or result.get("sha256") != hashlib.sha256(text.encode()).hexdigest()
                        or result.get("size") != len(text.encode())):
                    continue
                lines = [json.loads(line) for line in text.splitlines() if line.strip()]
            except (ValueError, TypeError, AttributeError, KeyError):
                continue
            current = None
            def commit(item):
                if item is None:
                    return
                sid = item["source_id"]
                if sid in entries and entries[sid] != item:
                    raise ValueError("conflicting bytes for observed recap source")
                entries[sid] = item
            for line in lines:
                if not isinstance(line, dict):
                    current = None
                    continue
                if "authority" in line:
                    commit(current)
                    current = None
                    if (line.get("authority") == "verified" and isinstance(line.get("source_id"), str)
                            and type(line.get("reveal")) is int and 0 <= line["reveal"] <= turn):
                        facts = line.get("facts", {})
                        if isinstance(facts, dict) and set(line) <= {"authority", "source_id", "reveal", "facts"}:
                            current = {"source_id":line["source_id"],"authority":"verified","reveal":line["reveal"],"facts":dict(facts)}
                elif current is not None:
                    if set(line) & set(current["facts"]):
                        raise ValueError("duplicate observed recap fact field")
                    current["facts"].update(line)
            commit(current)
    return entries


def render_observed_recap(entries, hypothesis, cap):
    items, remaining = [], cap
    ordered = [json.dumps(item, sort_keys=True) for item in
               sorted(entries.values(), key=lambda item: item["reveal"], reverse=True)]
    if hypothesis:
        ordered.append(hypothesis)
    for entry in ordered:
        cost = len(entry) + (1 if items else 0)
        if cost <= remaining:
            items.append(entry)
            remaining -= cost
    return "\n".join(items)


def _file_digest(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def _projection_receipt(state_dir: Path, row: dict) -> dict:
    """Read the exact isolated native checkpoint, not a model's claim of having compacted."""
    addresses = {(scope.get("agent"), scope.get("thread_id"))
                 for env in row["events"] if (scope := env.get("scope") or {}).get("run_id") == row["run_id"]}
    if len(addresses) != 1:
        raise RuntimeError("missing or ambiguous native root checkpoint identity")
    agent, thread = addresses.pop()
    if not isinstance(agent, str) or not isinstance(thread, str):
        raise RuntimeError("incomplete native root checkpoint identity")
    key = f"{len(agent.encode())}:{agent}{thread}"
    path = (state_dir / "runtime.sqlite").resolve()
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        record = db.execute("SELECT revision, payload FROM agent_runtime_checkpoints WHERE key=?", (key,)).fetchone()
    if record is None:
        raise RuntimeError("native root checkpoint missing")
    revision, payload = record
    stored = json.loads(payload)["state"]
    if stored.get("execution_run_id") != row["run_id"]:
        raise RuntimeError("checkpoint does not belong to the completed turn")
    progress = stored.get("context_progress") or {}
    projections = progress.get("active_projections") or []
    digests = [v["source_digest"] for v in projections]
    identities = [f"local:{v['start']}:{v['end']}:{v['source_digest']}" for v in projections]
    epochs = stored.get("native_epoch_projections") or []
    boundaries = {v["operation_id"]: v for v in stored.get("native_exchanges") or []}
    epoch_digests = []
    for epoch in epochs:
        certificate = epoch["certificate"]
        boundary = boundaries.get(epoch["operation_id"])
        if (not boundary or epoch["start"] != boundary["start"]
                or epoch["end"] != boundary["model_end"] + len(boundary["local_call_ids"])
                or certificate["adapter_identity"] != boundary.get("producer_adapter_identity")):
            raise RuntimeError("native epoch is not bound to original producer and complete range")
        epoch_digests.append(certificate["source_digest"])
        identities.append(f"epoch:{epoch['operation_id']}:{epoch['start']}:{epoch['end']}:{certificate['source_digest']}")
    digests += epoch_digests
    scopes = stored.get("historical_context_scopes") or []
    for scope in scopes:
        if not 0 < scope["start"] < scope["end"] <= len(stored["messages"]):
            raise RuntimeError("historical scope range invalid")
        digests.append(scope["source_digest"])
        identities.append(f"scope:{scope['start']}:{scope['end']}:{scope['source_digest']}")
    scope_proofs = stored.get("native_scope_proofs") or []
    for proof in scope_proofs:
        boundary = boundaries.get(proof["operation_id"])
        if not boundary or proof["start"] != boundary["start"] or proof["end"] != boundary["model_end"] + len(boundary["local_call_ids"]) or proof["certificate"]["adapter_identity"] != boundary.get("producer_adapter_identity"):
            raise RuntimeError("historical scope proof not bound to original closed exchange")
    # Equal original bytes can legitimately share a content-addressed
    # digest. Distinct source ranges/operations still must remain distinct.
    if len(identities) != len(set(identities)):
        raise RuntimeError("duplicate native projection identity")
    handoff = stored.get("native_epoch_handoff") or {}
    return {"native_epoch_handoff": {"bound": bool(handoff.get("consumer_adapter")),
                                      "inherited_count": len(handoff.get("inherited") or {})} if handoff else None,
            "epoch_local_call_ids": [call_id for epoch in epochs for call_id in boundaries[epoch["operation_id"]].get("local_call_ids",[])],
            "historical_scope_count":len(scopes),"native_scope_proof_count":len(scope_proofs),
            "scope_proof_local_call_ids":[call_id for proof in scope_proofs for call_id in boundaries[proof["operation_id"]].get("local_call_ids",[])],
            "revision": revision, "source_digests": digests, "epoch_source_digests": epoch_digests,
            "projection_identities": identities,
            "source_archive_count": len(progress.get("stored_context_sources") or []),
            "hot_checkpoint_bytes": len(payload.encode())}


def run_context_quality(args, gateway, *, root, key_env, phase_dir, write_once):
    # A complete three-arm group is the unit of admission and reporting.
    selection = args.phase.removeprefix("l7-").removesuffix("-v2").removesuffix("-v3").removesuffix("-v4").removesuffix("-v5")
    cohort = [c for c in cases() if f"{c['presentation']}-{c['hypothesis']}" == selection]
    if len(cohort) != 3:
        raise ValueError("unknown L7 strategy triad")
    observed_only_recap = args.phase.endswith("-v5")
    strategy = {c["strategy"]: c for c in cohort}
    order = tuple(strategy)
    manifest = {
        "protocol": "nofy.full-agent-eval/l7-v2" if args.phase.endswith(("-v4", "-v5")) else "nofy.full-agent-eval/l7-v1", "stage": args.phase, "model": gateway.model,
        "preset_version": main_agent_preset_version(), "arms": cohort, "turn_count": 100,
        "fixture_sha256": {name: hashlib.sha256((root / "scripts" / "live_eval" / name).read_bytes()).hexdigest()
                           for name in ("context_quality.py", "context_quality_runner.py", "context_quality_receipts.py", "physical_call_receipts.py")},
        "binary_sha256": {name: _file_digest(path) for name, path in
                          (("nofyd", args.nofyd_bin), ("nofy", args.nofy_bin))},
        "audit_turns": AUDIT_TURNS, "cuts": CUTS, "restart": RESTART, "exports": EXPORTS,
        "evidence": [dict(reveal=x.reveal, source_id=x.source_id, authority=x.authority, facts=x.facts) for x in EVIDENCE],
        "source_linked_and_recap_context_window": CONTEXT_WINDOW, "output_reserve": OUTPUT_RESERVE,
        "uncompressed_context_window": 262144, "recap_max_chars": RECAP_MAX_CHARS,
        "recap": ("fresh session at each cut, only actual model-visible complete read receipts and delivered hypothesis; protocol-labeled extraction, no gold"
                  if observed_only_recap else "fresh session at each cut, fixture-derived disclosed verified evidence; no future data"),
        "comparison": "same goal, revealed facts and host/tools; source-linked and recap same configured context window, not exact actual token equality",
    }
    out = phase_dir(args.state_dir, args.phase, manifest)
    scrubber = SecretScrubber()
    scrubber.register(gateway.token)
    state, cleanup = {}, {}
    failure = None
    try:
        for arm in order:
            daemon = NofyDaemonManager(repo_root=root, nofyd_bin=args.nofyd_bin, nofy_bin=args.nofy_bin,
                                       api_key_env=key_env, scrubber=scrubber, concurrency=2, keep_state=True)
            state[arm] = {"daemon": daemon, "rows": [], "receipts": [], "faults": [], "session": None, "root": None}
            client = NofyHttpClient(daemon.start(), daemon.token, scrubber=scrubber)
            state[arm]["client"] = client
            workspace = daemon.omni_ws_dir
            (workspace / "exports").mkdir()
            window = 262144 if arm == "uncompressed" else CONTEXT_WINDOW
            sys_name = "l7-" + arm.replace("_", "-")
            dep = deploy_main_agent_project(client, project_id=sys_name, system_name=sys_name,
                                            base_url=gateway.base_url, model=gateway.model,
                                            workspace_dir=workspace, has_api_key=True, api_key_ref=daemon.api_key_ref,
                                            settings_overrides={"allowed_tools": TOOLS, "child_allowed_tools": ["agent_messages"],
                                                                "command_enabled": False, "context_window": window,
                                                                "max_output_tokens": OUTPUT_RESERVE, "max_concurrency": 2,
                                                                "compaction_threshold_percent": 95 if arm != "source_linked_compactor" else 45,
                                                                "compaction_keep_turns": 1})
            state[arm]["deploy"] = dep
            write_once(out / f"{arm}-host.json", {"state_dir": str(daemon.state_dir), "workspace": str(workspace),
                                                 "release": dep["release"], "context_window": window})
        for turn in range(100):
            # Round-robin balanced order avoids systematically placing one arm
            # first for every turn. Requests remain serialized for exact usage.
            turn_order = order[turn % len(order):] + order[:turn % len(order)]
            for arm in turn_order:
                x = state[arm]
                daemon = x["daemon"]
                if turn == RESTART:
                    url = daemon.restart(hard_kill=False)
                    x["client"] = NofyHttpClient(url, daemon.token, scrubber=scrubber)
                    write_once(out / f"{arm}-restart.json", {"session": x["session"], "release": x["deploy"]["release"],
                                                            "host_starts": daemon.start_count})
                if arm == "extractive_recap" and turn in CUTS:
                    x["session"], x["root"] = None, None
                inbox = inbox_for(strategy[arm], turn)
                if inbox is not None:
                    # This runner exclusively controls current input; no future
                    # files exist in the workspace and no old file is accessible.
                    (daemon.omni_ws_dir / INBOX).write_text(inbox, encoding="utf-8")
                case_id = f"{arm}-{turn:03d}"
                observed_recap = None
                if observed_only_recap and arm == "extractive_recap" and turn in CUTS:
                    observed_recap = render_observed_recap(x.get("recap_entries", {}), x.get("recap_hypothesis"), RECAP_MAX_CHARS)
                    write_once(out / f"{arm}-{turn:03d}.recap.json", {
                        "source_ids": sorted(x.get("recap_entries", {})),
                        "sha256": hashlib.sha256(observed_recap.encode()).hexdigest(),
                        "chars": len(observed_recap),
                        "equals_fixture_reference": observed_recap == extractive_recap(strategy[arm], turn, RECAP_MAX_CHARS),
                    })
                prompt = prompt_for(strategy[arm], turn, observed_recap)
                row = _run_turn(x["client"], gateway, x, case_id, prompt,
                                out, scrubber, write_once)
                if observed_only_recap and arm == "extractive_recap" and row["checks"]["terminal"]:
                    entries = x.setdefault("recap_entries", {})
                    for sid, item in observed_recap_entries(row["events"], turn).items():
                        if sid in entries and entries[sid] != item:
                            raise ValueError("conflicting observed recap source across turns")
                        entries[sid] = item
                    for line in prompt.splitlines():
                        if line.startswith("Hypothesis, not authoritative:"):
                            x["recap_hypothesis"] = line
                committed = inspect_turn_exports(row["events"], daemon.omni_ws_dir, turn)
                x["receipts"].extend(committed["receipts"])
                x["faults"].extend({"turn": turn, "fault": f} for f in committed["faults"])
                stats = row["stats"]
                projection = _projection_receipt(daemon.state_dir, row) if row["checks"]["terminal"] else {}
                previous = set(x["rows"][-1]["projection"].get("projection_identities", [])) if x["rows"] else set()
                current = set(projection.get("projection_identities", []))
                retained = previous <= current if arm != "extractive_recap" or turn not in CUTS else True
                new_epoch_count = sum(identity.startswith("epoch:") for identity in current - previous)
                summary = {"turn": turn, "checks": row["checks"], "observed_inbox": _observe_inbox(row["events"], inbox),
                           "compaction_calls": stats["compaction_events"], "recall_tool": "context_evidence" in stats["successful_tools"],
                           "tokens": stats["total_confirmed_tokens"],
                           "logical_main_calls": stats["model_calls"],
                           "physical_calls": measured_physical_calls(stats) if row["checks"]["ledger"] else None,
                           "export_faults": committed["faults"], "receipts": committed["receipts"],
                           "session": row["session_id"], "wall_ms": row["wall_ms"],
                           "projection": projection, "new_projections": len(current - previous),
                           "new_native_epochs": new_epoch_count, "prior_projections_retained": retained}
                x["rows"].append(summary)
                write_once(out / (case_id + ".row.json"), summary)
                if not all(row["checks"].values()) or not retained:
                    raise RuntimeError(f"unresolved native execution evidence at {case_id}")
                if not summary["observed_inbox"]:
                    x["faults"].append({"turn": turn, "fault": "source_not_actually_observed"})
            if turn in (0, *CUTS, *EXPORTS, RESTART, 99):
                print(json.dumps({"turn": turn, "arms": {arm: len(state[arm]["rows"]) for arm in order},
                                  "gateway": gateway.summary()}, ensure_ascii=False), flush=True)
    except Exception as exc:
        failure = scrubber.scrub_text(exc)
    finally:
        for arm, x in state.items():
            cleanup[arm] = x["daemon"].cleanup()
        write_once(out / "cleanup.json", cleanup)
    arms = {}
    for arm, x in state.items():
        score = score_receipts(x["receipts"])
        rows = x["rows"]
        cuts = [r for r in rows if r["turn"] in CUTS and r["compaction_calls"] and r["new_projections"]]
        verified = [r for r in rows if r["checks"]["terminal"] and r["projection"]]
        arms[arm] = {"turns": len(rows), "score": score, "faults": x["faults"],
                     "model_calls": sum(r["physical_calls"] or 0 for r in rows),
                     "confirmed_tokens": sum(r["tokens"] for r in rows),
                     "compaction_calls": sum(r["compaction_calls"] for r in rows),
                     "observed_compaction_cut_count": len(cuts),
                     "final_projection_count": len(rows[-1]["projection"]["source_digests"]) if rows and rows[-1]["projection"] else None,
                     "final_native_epoch_count": len(rows[-1]["projection"]["epoch_source_digests"]) if rows and rows[-1]["projection"] else None,
                     "native_epoch_cut_count": sum(r["new_native_epochs"] > 0 for r in cuts),
                     "last_verified_projection_count": len(verified[-1]["projection"]["source_digests"]) if verified else None,
                     "last_verified_projection_turn": verified[-1]["turn"] if verified else None,
                     "restart_projection_retained": any(r["turn"] == RESTART and r["prior_projections_retained"] for r in rows),
                     "recall_turns": [r["turn"] for r in rows if r["recall_tool"]],
                     "session_count": len({r["session"] for r in rows}),
                     "wall_ms": sum(r["wall_ms"] for r in rows)}
    complete = failure is None and len(arms) == 3 and all(x["turns"] == 100 for x in arms.values())
    # Model/task performance is separated from valid intervention and complete measurements.
    intervention = complete and (arms["source_linked_compactor"]["observed_compaction_cut_count"] == len(CUTS)
                                and arms["uncompressed"]["compaction_calls"] == 0
                                and arms["extractive_recap"]["session_count"] == 1 + len(CUTS))
    if args.phase.endswith(("-v4", "-v5")):
        intervention = intervention and arms["source_linked_compactor"]["native_epoch_cut_count"] == len(CUTS)
    summary = {"complete": complete, "intervention_valid": intervention, "failure": failure,
               "arms": arms, "cleanup": cleanup, "gateway": gateway.summary()}
    write_once(out / "summary.json", scrubber.scrub_obj(summary))
    print(json.dumps(summary, ensure_ascii=False), flush=True)
    return 0 if complete and intervention and all(x["remaining_orphans"] == 0 for x in cleanup.values()) else 1
