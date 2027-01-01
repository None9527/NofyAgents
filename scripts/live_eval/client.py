"""HTTP, SSE stream, CLI, and MCP stdio clients for driving real nofyd instances."""
from __future__ import annotations

from dataclasses import dataclass
import http.client
import json
import os
from pathlib import Path
import select
import subprocess
import time
from typing import Any, Callable
import urllib.error
import urllib.parse
import urllib.request

from .security import SecretScrubber


class LiveHttpError(RuntimeError):
    """Sanitized transport error raised when an HTTP request fails."""


@dataclass
class HttpResponse:
    status: int
    raw: bytes
    body: dict[str, Any]
    elapsed_ms: int


@dataclass
class CliResult:
    returncode: int
    json_body: dict[str, Any] | None
    stdout: str
    stderr: str
    elapsed_ms: int


class NofyHttpClient:
    """Typed client for Nofy `nofy.kernel` HTTP API and SSE streams."""

    def __init__(
        self,
        endpoint: str,
        token: str,
        *,
        scrubber: SecretScrubber | None = None,
        default_timeout: float = 30.0,
    ) -> None:
        self.endpoint = endpoint.rstrip("/")
        self._token = token
        self.scrubber = scrubber or SecretScrubber([token])
        self.scrubber.register(token)
        self.default_timeout = default_timeout

    def request(
        self,
        method: str,
        path: str,
        *,
        payload: dict[str, Any] | list[Any] | None = None,
        query: dict[str, Any] | None = None,
        timeout: float | None = None,
    ) -> HttpResponse:
        url = f"{self.endpoint}{path}"
        if query:
            filtered = {
                k: ("true" if v is True else "false" if v is False else str(v))
                for k, v in query.items()
                if v is not None
            }
            if filtered:
                sep = "&" if "?" in url else "?"
                url = f"{url}{sep}{urllib.parse.urlencode(filtered)}"

        data = json.dumps(payload).encode("utf-8") if payload is not None else None
        headers = {
            "Authorization": f"Bearer {self._token}",
            "Accept": "application/json",
        }
        if data is not None:
            headers["Content-Type"] = "application/json"

        req = urllib.request.Request(url, data=data, headers=headers, method=method.upper())
        t0 = time.monotonic()
        try:
            with urllib.request.urlopen(req, timeout=timeout or self.default_timeout) as resp:
                raw = resp.read()
                elapsed_ms = int((time.monotonic() - t0) * 1000)
                body = self._decode_json_body(raw)
                return HttpResponse(status=resp.status, raw=raw, body=body, elapsed_ms=elapsed_ms)
        except urllib.error.HTTPError as exc:
            try:
                raw = exc.read()
            finally:
                exc.close()
            elapsed_ms = int((time.monotonic() - t0) * 1000)
            body = self._decode_json_body(raw)
            return HttpResponse(status=exc.code, raw=raw, body=body, elapsed_ms=elapsed_ms)
        except (urllib.error.URLError, TimeoutError, OSError, http.client.HTTPException) as exc:
            reason = getattr(exc, "reason", exc)
            raise LiveHttpError(
                self.scrubber.scrub_text(f"HTTP {method.upper()} {url} transport error: {reason}")
            ) from None

    def _decode_json_body(self, raw: bytes) -> dict[str, Any]:
        if not raw:
            return {}
        try:
            parsed = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, ValueError):
            return {
                "raw": self.scrubber.scrub_text(raw.decode("utf-8", errors="replace"))
            }
        if isinstance(parsed, dict):
            return self.scrubber.scrub_obj(parsed)
        return {"value": self.scrubber.scrub_obj(parsed)}

    def expect_ok(self, resp: HttpResponse, context: str) -> dict[str, Any]:
        if 200 <= resp.status < 300:
            return resp.body
        raise RuntimeError(
            self.scrubber.scrub_text(
                f"{context} failed with HTTP {resp.status}: {json.dumps(resp.body, ensure_ascii=False)[:1000]}"
            )
        )

    # -- Meta --
    def describe(self, *, include_details: bool = False) -> HttpResponse:
        return self.request(
            "GET",
            "/api/v1/protocol",
            query={"include_details": True} if include_details else None,
        )

    def schema(self, payload: dict[str, Any]) -> HttpResponse:
        return self.request("POST", "/api/v1/schema", payload=payload)

    # -- Projects & Releases --
    def project_list(self) -> HttpResponse:
        return self.request("GET", "/api/v1/projects")

    def project_create(
        self,
        project_id: str,
        *,
        preset: str | None = None,
        source: dict[str, Any] | None = None,
        extra: dict[str, Any] | None = None,
    ) -> HttpResponse:
        body: dict[str, Any] = {"project_id": project_id}
        if preset is not None:
            body["preset"] = preset
        if source is not None:
            body["source"] = source
        if extra:
            body.update(extra)
        return self.request("POST", "/api/v1/projects", payload=body)

    def project_inspect(self, project_id: str) -> HttpResponse:
        return self.request("GET", f"/api/v1/projects/{urllib.parse.quote(project_id, safe='')}")

    def project_patch(
        self,
        project_id: str,
        ops: list[dict[str, Any]],
        *,
        expected_revision: str | int | None = None,
    ) -> HttpResponse:
        body: dict[str, Any] = {"ops": ops}
        if expected_revision is not None:
            body["expected_revision"] = str(expected_revision)
        return self.request(
            "POST",
            f"/api/v1/projects/{urllib.parse.quote(project_id, safe='')}/patch",
            payload=body,
        )

    def release_check(
        self,
        source: dict[str, Any],
        *,
        mode: str = "validate",
        system: str | None = None,
    ) -> HttpResponse:
        body: dict[str, Any] = {"mode": mode, "source": source}
        if system is not None:
            body["system"] = system
        return self.request("POST", "/api/v1/releases/check", payload=body, timeout=60.0)

    def release_deploy(
        self,
        source: dict[str, Any],
        *,
        mode: str = "activate",
        expected_revision: str | int | None = None,
        rollback: bool = False,
        idempotency_key: str | None = None,
    ) -> HttpResponse:
        body: dict[str, Any] = {"mode": mode, "source": source}
        if expected_revision is not None:
            body["expected_revision"] = str(expected_revision)
        if rollback:
            body["rollback"] = True
        if idempotency_key is not None:
            body["idempotency_key"] = idempotency_key
        return self.request("POST", "/api/v1/releases/deploy", payload=body, timeout=60.0)

    def release_list(self, *, view: str | None = None, system: str | None = None) -> HttpResponse:
        return self.request(
            "GET",
            "/api/v1/releases",
            query={"view": view, "system": system},
        )

    def release_inspect(self, release: str, *, view: str | None = None) -> HttpResponse:
        return self.request(
            "GET",
            f"/api/v1/releases/{urllib.parse.quote(release, safe='')}",
            query={"view": view},
        )

    # -- Sessions & Runs --
    def session_send(self, payload: dict[str, Any]) -> HttpResponse:
        return self.request("POST", "/api/v1/sessions/send", payload=payload, timeout=60.0)

    def session_list(self, *, include_archived: bool = False) -> HttpResponse:
        return self.request(
            "GET",
            "/api/v1/sessions",
            query={"include_archived": include_archived} if include_archived else None,
        )

    def session_inspect(
        self,
        session_id: str,
        *,
        view: str | None = None,
        after: str | None = None,
        limit: int | None = None,
    ) -> HttpResponse:
        return self.request(
            "GET",
            f"/api/v1/sessions/{urllib.parse.quote(session_id, safe='')}",
            query={"view": view, "after": after, "limit": limit},
        )

    def session_branch(self, payload: dict[str, Any]) -> HttpResponse:
        return self.request("POST", "/api/v1/sessions/branch", payload=payload, timeout=60.0)

    def session_mutate(self, session_id: str, payload: dict[str, Any]) -> HttpResponse:
        return self.request(
            "POST",
            f"/api/v1/sessions/{urllib.parse.quote(session_id, safe='')}/mutate",
            payload=payload,
        )

    def run_start(self, payload: dict[str, Any]) -> HttpResponse:
        return self.request("POST", "/api/v1/runs", payload=payload, timeout=60.0)

    def run_list(
        self,
        *,
        run_id: str | None = None,
        session_id: str | None = None,
        targets: bool | None = None,
        limit: int | None = None,
    ) -> HttpResponse:
        return self.request(
            "GET",
            "/api/v1/runs",
            query={
                "run_id": run_id,
                "session_id": session_id,
                "targets": targets,
                "limit": limit,
            },
        )

    def run_inspect(
        self,
        run_id: str,
        *,
        view: str = "status",
        work_id: str | None = None,
    ) -> HttpResponse:
        return self.request(
            "GET",
            f"/api/v1/runs/{urllib.parse.quote(run_id, safe='')}",
            query={"view": view, "work_id": work_id},
        )

    def run_wait(
        self,
        run_id: str,
        *,
        mode: str = "settled",
        timeout_ms: int = 15000,
        after: str | int | None = None,
        limit: int | None = None,
    ) -> HttpResponse:
        return self.request(
            "GET",
            f"/api/v1/runs/{urllib.parse.quote(run_id, safe='')}/wait",
            query={
                "mode": mode,
                "timeout_ms": min(timeout_ms, 30000),
                "after": str(after) if after is not None else None,
                "limit": limit,
            },
            timeout=max(35.0, (timeout_ms / 1000.0) + 15.0),
        )

    def run_input(self, run_id: str, payload: dict[str, Any]) -> HttpResponse:
        return self.request(
            "POST",
            f"/api/v1/runs/{urllib.parse.quote(run_id, safe='')}/inputs",
            payload=payload,
        )

    def run_control(self, run_id: str, payload: dict[str, Any]) -> HttpResponse:
        return self.request(
            "POST",
            f"/api/v1/runs/{urllib.parse.quote(run_id, safe='')}/control",
            payload=payload,
        )

    # -- Evals & Gates --
    def eval_run(self, payload: dict[str, Any]) -> HttpResponse:
        return self.request("POST", "/api/v1/evals", payload=payload, timeout=60.0)

    def eval_inspect(self, eval_id: str, *, wait_ms: int = 15000) -> HttpResponse:
        return self.request(
            "GET",
            f"/api/v1/evals/{urllib.parse.quote(eval_id, safe='')}",
            query={"wait_ms": min(wait_ms, 30000)},
            timeout=max(35.0, (wait_ms / 1000.0) + 15.0),
        )

    def eval_poll_until_terminal(
        self,
        eval_id: str,
        *,
        timeout_sec: float = 300.0,
        wait_ms: int = 15000,
    ) -> tuple[HttpResponse, bool]:
        deadline = time.monotonic() + timeout_sec
        last_resp = self.eval_inspect(eval_id, wait_ms=min(wait_ms, 15000))
        while True:
            if last_resp.status != 200:
                return last_resp, False
            verdict = str(last_resp.body.get("verdict", ""))
            if verdict and verdict != "running":
                return last_resp, False
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return last_resp, True
            step_ms = min(wait_ms, max(500, int(remaining * 1000)))
            last_resp = self.eval_inspect(eval_id, wait_ms=step_ms)

    def eval_case_results(self, eval_id: str, *, gate_id: str | None = None,
                          case_arm: str | None = None) -> dict[str, dict]:
        if case_arm is not None and (gate_id is not None or case_arm not in ("candidate", "baseline")):
            raise ValueError("case_arm must select a training candidate or baseline")
        resource, identifier = ("gates", gate_id) if gate_id is not None else ("evals", eval_id)
        query = {"include_cases": "true"}
        if case_arm is not None:
            query["case_arm"] = case_arm
        reply = self.request("GET", f"/api/v1/{resource}/{urllib.parse.quote(identifier, safe='')}",
                             query=query)
        body = self.expect_ok(reply, "inspect persisted eval cases")
        expected_eval_id = f"guard-{gate_id}" if gate_id is not None else eval_id
        if body.get("eval_id") != expected_eval_id or not isinstance(body.get("cases"), list):
            raise ValueError("invalid eval case result projection")
        if case_arm is not None:
            if body.get("case_arm") != case_arm or body.get("evidence_source") != "archived":
                raise ValueError("requested arm does not have a fresh evaluation archive")
            if body.get("verdict") not in ("passed", "rejected", "aborted", "error"):
                raise ValueError("requested arm is not terminal")
            if case_arm == "baseline" and (body.get("baseline_cache_hit") is not False or not body.get("baseline_release")):
                raise ValueError("baseline archive provenance is not a fresh comparator")
        rows = {}
        for row in body["cases"]:
            cid = row["case_id"]
            if cid in rows or not isinstance(cid, str) or not row.get("run_id") or type(row.get("passed")) is not bool:
                raise ValueError("duplicate or incomplete eval case result")
            rows[cid] = row
        return rows

    def budget_ledger(self, root_run_id: str) -> dict | None:
        cursor = None
        seen = set()
        matches = []
        while True:
            payload = {"kind": "budgets", "limit": 64}
            if cursor:
                payload["after"] = cursor
            page = self.expect_ok(self.resource_inspect(payload), "inspect budget ledgers")
            matches.extend(row for row in page["ledgers"]
                           if row["spec"]["scope"]["root_run_id"] == root_run_id)
            cursor = page.get("next")
            if cursor is None:
                break
            if not isinstance(cursor, str) or not cursor or cursor in seen:
                raise ValueError("invalid budget ledger pagination")
            seen.add(cursor)
        if len(matches) > 1:
            raise ValueError(f"ambiguous budget ledger for {root_run_id}")
        if not matches:
            return None
        scope = matches[0]["spec"]["scope"]
        for _ in range(3):
            cursor, snapshot, operations = "", None, {}
            while True:
                request = {"kind": "budgets", "action": "operations", "params": scope, "limit": 64}
                if cursor:
                    request["after"] = cursor
                page = self.expect_ok(self.resource_inspect(request), "inspect budget operations")
                current = page["summary"]
                if (page["protocol"] != "nofy.budget-operations/v1" or current["spec"]["scope"] != scope
                        or not isinstance(page["operations"], list)):
                    raise ValueError("invalid budget operation snapshot")
                if snapshot is not None and current != snapshot:
                    break
                snapshot = current
                last = cursor
                for op in page["operations"]:
                    key = op["id"]
                    if not isinstance(key, str) or key <= last:
                        raise ValueError("invalid or duplicate budget operation")
                    operations[key] = op
                    last = key
                if page["next"] is None:
                    if len(operations) != snapshot["operation_count"]:
                        raise ValueError("incomplete budget operation snapshot")
                    return {**snapshot, "operations": operations}
                if last == cursor or page["next"] != last:
                    raise ValueError("invalid budget operation cursor")
                cursor = last
        raise ValueError("budget ledger changed during every paged read")

    def gate_promote(self, payload: dict[str, Any]) -> HttpResponse:
        return self.request("POST", "/api/v1/gates", payload=payload, timeout=60.0)

    def gate_status(self, gate_id: str, *, wait_ms: int = 15000) -> HttpResponse:
        return self.request(
            "GET",
            f"/api/v1/gates/{urllib.parse.quote(gate_id, safe='')}",
            query={"wait_ms": min(wait_ms, 30000)},
            timeout=max(35.0, (wait_ms / 1000.0) + 15.0),
        )

    def gate_abort(self, gate_id: str, *, reason: str | None = None) -> HttpResponse:
        payload = {"reason": reason} if reason is not None else {}
        return self.request(
            "POST",
            f"/api/v1/gates/{urllib.parse.quote(gate_id, safe='')}/abort",
            payload=payload,
        )

    def gate_poll_until_terminal(
        self,
        gate_id: str,
        *,
        timeout_sec: float = 300.0,
        wait_ms: int = 15000,
    ) -> tuple[HttpResponse, bool]:
        terminal = {"rejected", "accepted", "rolled_back", "superseded", "aborted"}
        deadline = time.monotonic() + timeout_sec
        last_resp = self.gate_status(gate_id, wait_ms=min(wait_ms, 15000))
        while True:
            if last_resp.status != 200:
                return last_resp, False
            state = str(last_resp.body.get("state", ""))
            if state in terminal:
                return last_resp, False
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return last_resp, True
            step_ms = min(wait_ms, max(500, int(remaining * 1000)))
            last_resp = self.gate_status(gate_id, wait_ms=step_ms)

    # -- Ops: Terminal / Resources / Policy --
    def terminal_op(self, payload: dict[str, Any]) -> HttpResponse:
        return self.request("POST", "/api/v1/terminal", payload=payload, timeout=60.0)

    def resource_inspect(self, payload: dict[str, Any]) -> HttpResponse:
        return self.request("POST", "/api/v1/resources/inspect", payload=payload)

    def resource_apply(self, payload: dict[str, Any]) -> HttpResponse:
        return self.request("POST", "/api/v1/resources/apply", payload=payload)

    def policy_inspect(self, payload: dict[str, Any]) -> HttpResponse:
        return self.request("POST", "/api/v1/policy/inspect", payload=payload)

    def policy_revoke(self, grant_id: str, expected_revision: str | int) -> HttpResponse:
        return self.request(
            "POST",
            f"/api/v1/policy/grants/{urllib.parse.quote(grant_id, safe='')}/revoke",
            payload={"expected_revision": str(expected_revision)},
        )

    # -- Higher-level polling, event collection, and SSE streaming --
    def wait_run_settled(
        self,
        run_id: str,
        *,
        timeout_sec: float = 180.0,
        auto_approve: bool = False,
        on_paused: Callable[[dict[str, Any]], bool] | None = None,
        approval_scope: Callable[[dict[str, Any]], str] | None = None,
        watch_running_approvals: bool = False,
    ) -> tuple[dict[str, Any], bool]:
        """Poll `run.wait(mode=settled)` until terminal. Returns (result_body, timed_out)."""
        deadline = time.monotonic() + timeout_sec
        approved_ids: set[str] = set()
        accepted_at: dict[str, float] = {}
        accepted_requests: dict[str, str] = {}
        max_auto_approvals = 64
        resume_window_sec = 15.0

        def approval_identity(request: Any) -> str | None:
            if not isinstance(request, dict):
                return None
            if not all(isinstance(request.get(k), str) and request[k]
                       for k in ("run_id", "thread_id")):
                return None
            policy_id = request.get("policy_id")
            if policy_id is not None and not isinstance(policy_id, str):
                return None
            call = request.get("call")
            if (type(request.get("step")) is not int or request["step"] < 0
                    or not isinstance(call, dict)
                    or not isinstance(call.get("id"), str) or not call["id"]
                    or not isinstance(call.get("name"), str) or not call["name"]
                    or "arguments" not in call):
                return None
            # Option<String> is omitted in the canonical paused request
            # but rendered as null in the Host recovery projection.
            identity = {**{k: request[k] for k in ("run_id", "thread_id", "step", "call")},
                        "policy_id": policy_id}
            # Python object equality treats True == 1 and 1 == 1.0;
            # canonical JSON retains the exact request types.
            try:
                return json.dumps(identity, sort_keys=True, separators=(",", ":"), allow_nan=False)
            except (TypeError, ValueError):
                return None

        def accepted_paused_receipts(result: dict[str, Any], recovery: dict[str, Any]) -> set[str]:
            # Only a successful original approval submission can explain a
            # stale pause. An unrelated new gate (including an unapproved
            # sibling) or another kind of pause must not become a wait.
            approvals = recovery.get("approvals")
            human_gates = recovery.get("human_gates")
            if (not isinstance(approvals, list) or not isinstance(human_gates, list)
                    or human_gates or any(not isinstance(apr, dict)
                                          or apr.get("approval_id") not in approved_ids
                                          for apr in approvals)):
                return set()
            reason = (result.get("outcome") or {}).get("reason")
            for _ in range(64):
                if not isinstance(reason, dict) or reason.get("kind") != "child_paused":
                    break
                reason = reason.get("reason")
            if not isinstance(reason, dict) or reason.get("kind") != "approval":
                return set()
            request = approval_identity(reason.get("request"))
            if request is None:
                return set()
            now = time.monotonic()
            return {aid for aid, accepted_request in accepted_requests.items()
                    if accepted_request == request and now < accepted_at[aid] + resume_window_sec}

        def approve_pending(recovery: dict[str, Any]) -> set[str]:
            approved_now = set()
            # Explicit isolated operator policy only; never approve a human
            # answer or manufacture an approval from model-provided IDs.
            if recovery.get("human_gates"):
                return approved_now
            for apr in recovery.get("approvals") or []:
                aid = str(apr.get("approval_id") or "")
                if not aid.startswith("apr_") or aid in approved_ids:
                    continue
                if len(approved_ids) >= max_auto_approvals:
                    break
                scope = approval_scope(apr) if approval_scope is not None else "once"
                if scope not in ("once", "root"):
                    raise ValueError("invalid isolated evaluation approval scope")
                ctl = self.run_control(run_id, {
                    "action": "approve", "approval_id": aid, "allow": True,
                    "continue_run": True, "scope": scope, "idempotency_key": f"live-apr-{aid}",
                })
                if 200 <= ctl.status < 300:
                    approved_ids.add(aid)
                    accepted_at[aid] = time.monotonic()
                    if (identity := approval_identity(apr)) is not None:
                        accepted_requests[aid] = identity
                    approved_now.add(aid)
            return approved_now

        watch = watch_running_approvals and auto_approve and on_paused is None
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                res = self.run_inspect(run_id, view="result")
                return res.body, True
            wait_ms = min(1000 if watch else 15000, max(1, int(remaining * 1000)))
            resp = self.run_wait(run_id, mode="settled", timeout_ms=wait_ms)
            if resp.status != 200:
                raise RuntimeError(
                    self.scrubber.scrub_text(
                        f"run.wait({run_id}) returned HTTP {resp.status}: {resp.body}"
                    )
                )
            if watch and not resp.body.get("settled"):
                recovery = self.run_inspect(run_id, view="recovery")
                if recovery.status == 200:
                    approve_pending(recovery.body)
            if resp.body.get("settled"):
                res = self.run_inspect(run_id, view="result")
                status = str(res.body.get("status") or "")
                if status == "paused":
                    recovery_response = self.run_inspect(run_id, view="recovery")
                    recovery = recovery_response.body
                    handled = False
                    approved_now: set[str] = set()
                    if on_paused is not None:
                        handled = bool(on_paused(recovery))
                    elif auto_approve:
                        if recovery.get("human_gates"):
                            return res.body, False
                        approved_now = approve_pending(recovery)
                        if watch and recovery_response.status == 200:
                            # A running-watch poll may already have issued the
                            # approval. Do not stop on its exact stale paused
                            # view simply because the pending list emptied.
                            approved_now |= accepted_paused_receipts(res.body, recovery)
                        handled = bool(approved_now)
                    if handled:
                        # Avoid race where run.wait(settled) reads stale paused snapshot before worker resumes:
                        # after `approve` writes the decision, `recovery.approvals` immediately empties while
                        # `execution.status` is still "paused" and `run.status` is still "waiting" until the
                        # supervisor worker picks up `_continue_root`. Only break when the run leaves paused/waiting
                        # OR a *new* non-empty pending approval_id has already appeared.
                        # Re-observing the same accepted receipt cannot
                        # renew its original bounded resume window.
                        resume_deadline = min(
                            deadline,
                            max((accepted_at[aid] + resume_window_sec for aid in approved_now),
                                default=time.monotonic() + resume_window_sec),
                        )
                        while time.monotonic() < resume_deadline:
                            st_check = self.run_inspect(run_id, view="status").body
                            exec_st = str((st_check.get("execution") or {}).get("status") or st_check.get("status") or "")
                            job_st = str((st_check.get("run") or {}).get("status") or "")
                            if exec_st not in ("paused", "") or job_st not in ("waiting", "paused", ""):
                                break
                            if approved_now:
                                rec_check = self.run_inspect(run_id, view="recovery").body
                                cur_ids = {
                                    str(a.get("approval_id") or "")
                                    for a in (rec_check.get("approvals") or [])
                                    if isinstance(a, dict) and a.get("approval_id")
                                }
                                if cur_ids and not (cur_ids & approved_now):
                                    break
                            time.sleep(0.05)
                        continue
                return res.body, False

    def collect_run_events(self, run_id: str, *, max_pages: int = 200) -> list[dict[str, Any]]:
        """Paginate `run.wait?mode=events` to exhaustion and return all committed runtime events."""
        events: list[dict[str, Any]] = []
        after = 0
        for _ in range(max_pages):
            resp = self.run_wait(
                run_id,
                mode="events",
                after=after,
                limit=1000,
                timeout_ms=100,
            )
            page = self.expect_ok(resp, "collect run events").get("events")
            if not isinstance(page, list):
                raise ValueError("missing run event page")
            for event in page:
                cursor = event.get("cursor")
                if type(cursor) is not int or cursor <= after:
                    raise ValueError("non-increasing run event cursor")
                after = cursor
            events.extend(page)
            if len(page) < 1000:
                return events
        raise ValueError("run event pagination did not finish")

    def stream_run_sse(
        self,
        run_id: str,
        *,
        after: int = 0,
        timeout_sec: float = 120.0,
        stop_on_terminal: bool = True,
    ) -> dict[str, Any]:
        """Connect directly to `GET /api/v1/runs/{id}/stream` and capture ordered SSE frames."""
        parsed = urllib.parse.urlparse(self.endpoint)
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or (443 if parsed.scheme == "https" else 80)
        conn_cls = (
            http.client.HTTPSConnection
            if parsed.scheme == "https"
            else http.client.HTTPConnection
        )
        path = f"/api/v1/runs/{urllib.parse.quote(run_id, safe='')}/stream"
        if after > 0:
            path = f"{path}?after={after}"

        t0 = time.monotonic()
        frames: list[dict[str, Any]] = []
        cursors: list[int] = []
        first_event_ms: int | None = None
        first_delta_ms: int | None = None
        terminal_seen = False
        http_status = 0
        error: str | None = None

        conn = conn_cls(host, port, timeout=timeout_sec)
        try:
            conn.request(
                "GET",
                path,
                headers={
                    "Authorization": f"Bearer {self._token}",
                    "Accept": "text/event-stream",
                },
            )
            resp = conn.getresponse()
            http_status = resp.status
            if http_status != 200:
                raw = resp.read()
                error = self.scrubber.scrub_text(
                    f"SSE HTTP {http_status}: {raw.decode('utf-8', errors='replace')[:500]}"
                )
            else:
                cur_event: str | None = None
                cur_id: str | None = None
                cur_data: list[str] = []
                deadline = time.monotonic() + timeout_sec
                while time.monotonic() < deadline:
                    raw_line = resp.fp.readline()
                    if not raw_line:
                        break
                    line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
                    if line.startswith(":"):
                        continue
                    if line == "":
                        if cur_data:
                            data_str = "\n".join(cur_data)
                            elapsed_ms = int((time.monotonic() - t0) * 1000)
                            if first_event_ms is None:
                                first_event_ms = elapsed_ms
                            try:
                                data_obj = self.scrubber.scrub_obj(json.loads(data_str))
                            except ValueError:
                                data_obj = {"raw": self.scrubber.scrub_text(data_str)}
                            frame = {
                                "event": cur_event or "message",
                                "id": cur_id,
                                "received_ms": elapsed_ms,
                                "data": data_obj,
                            }
                            frames.append(frame)
                            if isinstance(data_obj, dict):
                                c = data_obj.get("cursor")
                                if isinstance(c, int):
                                    cursors.append(c)
                                ev = data_obj.get("event")
                                if isinstance(ev, dict):
                                    ev_type = ev.get("type")
                                    delta = ev.get("delta")
                                    if (ev_type == "model_delta" and first_delta_ms is None
                                            and isinstance(delta, dict) and delta.get("kind") != "status"):
                                        first_delta_ms = elapsed_ms
                                    if ev_type == "terminated":
                                        terminal_seen = True
                                        if stop_on_terminal:
                                            break
                        cur_event = None
                        cur_id = None
                        cur_data = []
                        continue
                    if line.startswith("event:"):
                        cur_event = line[6:].strip()
                    elif line.startswith("id:"):
                        cur_id = line[3:].strip()
                    elif line.startswith("data:"):
                        cur_data.append(line[5:].lstrip(" "))
        except (TimeoutError, OSError, http.client.HTTPException) as exc:
            error = self.scrubber.scrub_text(f"SSE stream error: {exc}")
        finally:
            try:
                conn.close()
            except Exception:
                pass

        monotonic_ok = all(cursors[i] < cursors[i + 1] for i in range(len(cursors) - 1))
        return {
            "http_status": http_status,
            "frames_count": len(frames),
            "cursors": cursors,
            "monotonic_cursors": monotonic_ok,
            "first_event_ms": first_event_ms,
            "first_delta_ms": first_delta_ms,
            "terminal_seen": terminal_seen,
            "total_ms": int((time.monotonic() - t0) * 1000),
            "error": error,
            "frames": frames,
        }


class NofyCliClient:
    """Subprocess wrapper around the real `nofy` CLI binary."""

    def __init__(
        self,
        nofy_bin: Path,
        endpoint: str,
        token: str,
        empty_config: Path,
        *,
        scrubber: SecretScrubber | None = None,
    ) -> None:
        self.nofy_bin = nofy_bin.resolve()
        self.endpoint = endpoint.rstrip("/")
        self._token = token
        self.empty_config = empty_config.resolve()
        self.scrubber = scrubber or SecretScrubber([token])
        self.scrubber.register(token)

    def run(
        self,
        args: list[str],
        *,
        toolset: str = "full",
        timeout_sec: float = 60.0,
    ) -> CliResult:
        cmd = [
            str(self.nofy_bin),
            "--toolset",
            toolset,
            "--endpoint",
            self.endpoint,
            "--config",
            str(self.empty_config),
            *args,
        ]
        env = os.environ.copy()
        env["NOFY_ACCESS_TOKEN"] = self._token
        xdg_dir = self.empty_config.parent / "xdg"
        xdg_dir.mkdir(mode=0o700, exist_ok=True)
        env["XDG_CONFIG_HOME"] = str(xdg_dir)
        env.pop("NOFY_CONFIG", None)
        t0 = time.monotonic()
        proc = subprocess.run(
            cmd,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout_sec,
            check=False,
        )
        elapsed_ms = int((time.monotonic() - t0) * 1000)
        stdout = self.scrubber.scrub_text(proc.stdout)
        stderr = self.scrubber.scrub_text(proc.stderr)
        parsed: dict[str, Any] | None = None
        if stdout.strip():
            try:
                val = json.loads(stdout)
                if isinstance(val, dict):
                    parsed = self.scrubber.scrub_obj(val)
            except ValueError:
                parsed = None
        return CliResult(
            returncode=proc.returncode,
            json_body=parsed,
            stdout=stdout,
            stderr=stderr,
            elapsed_ms=elapsed_ms,
        )


class NofyMcpClient:
    """Real JSON-RPC 2.0 stdio client driving `nofy --toolset <mask> mcp`."""

    def __init__(
        self,
        nofy_bin: Path,
        endpoint: str,
        token: str,
        empty_config: Path,
        *,
        toolset: str = "run",
        scrubber: SecretScrubber | None = None,
    ) -> None:
        self.nofy_bin = nofy_bin.resolve()
        self.endpoint = endpoint.rstrip("/")
        self._token = token
        self.empty_config = empty_config.resolve()
        self.toolset = toolset
        self.scrubber = scrubber or SecretScrubber([token])
        self.scrubber.register(token)
        self._proc: subprocess.Popen[bytes] | None = None
        self._next_id = 1

    def start(self) -> None:
        if self._proc is not None and self._proc.poll() is None:
            return
        cmd = [
            str(self.nofy_bin),
            "--toolset",
            self.toolset,
            "--endpoint",
            self.endpoint,
            "--config",
            str(self.empty_config),
            "mcp",
            "serve",
            "--transport",
            "stdio",
        ]
        env = os.environ.copy()
        env["NOFY_ACCESS_TOKEN"] = self._token
        xdg_dir = self.empty_config.parent / "xdg"
        xdg_dir.mkdir(mode=0o700, exist_ok=True)
        env["XDG_CONFIG_HOME"] = str(xdg_dir)
        env.pop("NOFY_CONFIG", None)
        self._proc = subprocess.Popen(
            cmd,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

    def _send_json(self, msg: dict[str, Any]) -> None:
        if self._proc is None or self._proc.stdin is None:
            raise RuntimeError("MCP stdio process not started")
        line = (json.dumps(msg, separators=(",", ":")) + "\n").encode("utf-8")
        self._proc.stdin.write(line)
        self._proc.stdin.flush()

    def _read_response(self, expected_id: int, timeout_sec: float = 30.0) -> dict[str, Any]:
        if self._proc is None or self._proc.stdout is None:
            raise RuntimeError("MCP stdio process not started")
        fd = self._proc.stdout.fileno()
        deadline = time.monotonic() + timeout_sec
        buf = b""
        while time.monotonic() < deadline:
            remaining = max(0.05, deadline - time.monotonic())
            ready, _, _ = select.select([fd], [], [], min(0.5, remaining))
            if not ready:
                if self._proc.poll() is not None:
                    stderr_bytes = self._proc.stderr.read() if self._proc.stderr else b""
                    raise RuntimeError(
                        self.scrubber.scrub_text(
                            f"nofy mcp ({self.toolset}) exited ({self._proc.returncode}): "
                            f"{stderr_bytes.decode('utf-8', errors='replace')[:800]}"
                        )
                    )
                continue
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            buf += chunk
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                text = line.decode("utf-8", errors="replace").strip()
                if not text:
                    continue
                try:
                    obj = json.loads(text)
                except ValueError:
                    continue
                if isinstance(obj, dict) and obj.get("id") == expected_id:
                    return self.scrubber.scrub_obj(obj)
        raise TimeoutError(f"timed out waiting for MCP JSON-RPC response id={expected_id}")

    def request(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        timeout_sec: float = 30.0,
    ) -> dict[str, Any]:
        self.start()
        req_id = self._next_id
        self._next_id += 1
        msg: dict[str, Any] = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            msg["params"] = params
        self._send_json(msg)
        return self._read_response(req_id, timeout_sec=timeout_sec)

    def notify(self, method: str, params: dict[str, Any] | None = None) -> None:
        self.start()
        msg: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self._send_json(msg)

    def initialize(self) -> dict[str, Any]:
        resp = self.request(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "nofy-live-eval", "version": "1.0.0"},
            },
        )
        self.notify("notifications/initialized")
        return resp

    def list_tools(self) -> dict[str, Any]:
        return self.request("tools/list", {})

    def list_resources(self) -> dict[str, Any]:
        return self.request("resources/list", {})

    def read_resource(self, uri: str) -> dict[str, Any]:
        return self.request("resources/read", {"uri": uri})

    def call_tool(
        self,
        name: str,
        arguments: dict[str, Any] | None = None,
        *,
        timeout_sec: float = 60.0,
    ) -> dict[str, Any]:
        return self.request(
            "tools/call",
            {"name": name, "arguments": arguments or {}},
            timeout_sec=timeout_sec,
        )

    def close(self) -> None:
        proc = self._proc
        self._proc = None
        if proc is None:
            return
        try:
            if proc.stdin is not None:
                proc.stdin.close()
        except OSError:
            pass
        if proc.poll() is None:
            try:
                proc.terminate()
                proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                try:
                    proc.kill()
                    proc.wait(timeout=2.0)
                except (ProcessLookupError, subprocess.TimeoutExpired):
                    pass
        for stream in (proc.stdout, proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass

    def __enter__(self) -> NofyMcpClient:
        self.start()
        self.initialize()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()
