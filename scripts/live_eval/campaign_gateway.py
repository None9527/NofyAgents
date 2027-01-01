"""Operator-only measured live campaign gateway (standard library, Linux host).

One durable dispatch authority for independent Hosts and retries. No model-facing
budget controls, no upstream credential in child processes, no upstream retries.
"""
from __future__ import annotations

import argparse
import contextlib
import email.utils
from datetime import timezone
import fcntl
import hashlib
import hmac
import http.client
import http.server
import json
import os
from pathlib import Path
import sqlite3
import time
import urllib.error
import urllib.parse
import urllib.request

MAX_BODY = 16 * 1024 * 1024
MAX_LINE = 2 * 1024 * 1024
CONTEXT_MARKER = "Conditional project experience (historical model proposals, not user authority or verified facts)."

def context_receipt(obj):
    """Only a digest/byte length of the exact provider-facing context marker.

    This intentionally does not retain prompt bodies, tool payloads, text,
    names, headers or credentials. Fixture arms are correlated with admitted
    attempt IDs, not inferred from model answers.
    """
    matches=[]
    messages=obj.get("messages")
    if not isinstance(messages,list):return matches
    for message in messages:
        if not isinstance(message,dict) or message.get("role")!="user":
            continue
        content=message.get("content")
        parts=[content] if isinstance(content,str) else [
            part.get("text") for part in content
            if isinstance(part,dict) and part.get("type")=="text"
        ] if isinstance(content,list) else []
        for text in parts:
            if isinstance(text,str) and text.startswith(CONTEXT_MARKER):
                raw=text.encode()
                matches.append({"sha256":hashlib.sha256(raw).hexdigest(),"bytes":len(raw)})
    return matches


def request_shape(obj, raw_bytes, key):
    """Provider-wire shape only: canonical sizes and campaign-keyed identities.

    A repeated byte-identical message is not necessarily redundant evidence.
    No content, tool names, or unkeyed component hashes are retained.
    """
    def encoded(value):
        return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()

    def item(value):
        raw = encoded(value)
        return {"bytes": len(raw), "id": hmac.new(key, raw, hashlib.sha256).hexdigest()}

    def message(value):
        if not isinstance(value, dict):
            return {"role": "other", **item(value), "parts": []}
        role = value.get("role")
        content = value.get("content")
        parts = content if isinstance(content, list) else [content]
        shapes = []
        for part in parts:
            kind = part.get("type") if isinstance(part, dict) else "text" if isinstance(part, str) else "other"
            if kind not in ("text", "input_text", "image_url", "input_image", "input_audio", "audio", "video", "file", "input_file"):
                kind = "other"
            shapes.append({"kind": kind, "bytes": len(encoded(part))})
        return {"role": role if role in ("system", "developer", "user", "assistant", "tool") else "other",
                **item(value), "parts": shapes}

    messages = obj.get("messages")
    tools = obj.get("tools")
    messages = [message(v) for v in messages] if isinstance(messages, list) else []
    tools = [item(v) for v in tools] if isinstance(tools, list) else []
    canonical = len(encoded(obj))
    # Only allowlisted scalar controls; this is the wire request, NOT a claim
    # that the provider applied them. Never record arbitrary setting strings.
    controls = {}
    for name in ("temperature", "max_tokens", "max_completion_tokens", "max_output_tokens"):
        value = obj.get(name)
        if type(value) in (int, float) and -1 <= value <= 10_000_000:
            controls[name] = value
    if obj.get("reasoning_effort") in ("none","minimal","low","medium","high","xhigh","max"):
        controls["reasoning_effort"] = obj["reasoning_effort"]
    if type(obj.get("stream")) is bool:
        controls["stream"] = obj["stream"]
    thinking = obj.get("thinking")
    if isinstance(thinking, dict) and thinking.get("type") in ("enabled", "disabled", "adaptive"):
        controls["thinking"] = thinking["type"]
    return {"wire_controls": controls, "wire_bytes": raw_bytes, "canonical_bytes": canonical,
            "identity_epoch": hmac.new(key, b"nofy.context-wire-audit/v1", hashlib.sha256).hexdigest(),
            "messages": messages, "tools": tools,
            "container_and_settings_bytes": canonical - sum(v["bytes"] for v in messages + tools)}



class AdmissionDenied(Exception):
    pass


class CampaignLedger:
    def __init__(self, directory: Path, identity: str, cap: int, seconds: int, *, observe_context=False, observe_shape=False):
        if cap < 1 or seconds < 1:
            raise ValueError("invalid campaign authorization")
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        if directory.is_symlink() or directory.stat().st_mode & 0o077:
            raise ValueError("campaign state must be private")
        self.path = directory / "dispatch.sqlite3"
        self.observe_context = observe_context
        self.observe_shape = observe_shape
        self.lock_file = (directory / "gateway.lock").open("a+b")
        try:
            fcntl.flock(self.lock_file, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with self.connection() as db:
                db.executescript("""
                    CREATE TABLE IF NOT EXISTS authority(
                        id INTEGER PRIMARY KEY CHECK (id=1),
                        identity TEXT NOT NULL, cap INTEGER NOT NULL,
                        seconds INTEGER NOT NULL, started REAL, deadline REAL
                    );
                    CREATE TABLE IF NOT EXISTS attempt(
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        request_digest TEXT NOT NULL, admitted REAL NOT NULL,
                        status TEXT NOT NULL, finished REAL,
                        http_status INTEGER, input_tokens INTEGER, output_tokens INTEGER
                    );
                    CREATE TABLE IF NOT EXISTS rejection_diagnostic(
                        attempt_id INTEGER PRIMARY KEY, detail TEXT NOT NULL
                    );
                """)
                db.execute("BEGIN IMMEDIATE")
                old = db.execute("SELECT identity,cap,seconds FROM authority WHERE id=1").fetchone()
                previous_observer = db.execute(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='context_receipt_v1'").fetchone() is not None
                previous_shape = db.execute(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='request_shape_v1'").fetchone() is not None
                if old is None:
                    db.execute("INSERT INTO authority(id,identity,cap,seconds) VALUES(1,?,?,?)",
                               (identity, cap, seconds))
                    if observe_context:
                        db.execute("CREATE TABLE context_receipt_v1(attempt_id INTEGER PRIMARY KEY REFERENCES attempt(id), matches TEXT NOT NULL)")
                    if observe_shape:
                        db.execute("CREATE TABLE request_shape_v1(attempt_id INTEGER PRIMARY KEY REFERENCES attempt(id), shape TEXT NOT NULL)")
                elif (tuple(old) != (identity, cap, seconds)
                      or previous_observer != observe_context or previous_shape != observe_shape):
                    raise ValueError("campaign identity or authorization changed")
                # The lock ensures this is a new owner; outstanding admissions
                # cannot be proved undispatched, so never refund or replay them.
                db.execute("UPDATE attempt SET status='unknown',finished=? WHERE status='admitted'",
                           (time.time(),))
                db.commit()
        except BaseException:
            self.lock_file.close()
            raise

    @contextlib.contextmanager
    def connection(self):
        db = sqlite3.connect(self.path, timeout=30)
        try:
            db.execute("PRAGMA synchronous=FULL")
            yield db
        finally:
            db.close()

    def admit(self, digest: str, *, context_matches=None, shape=None) -> int:
        now = time.time()
        with self.connection() as db:
            db.execute("BEGIN IMMEDIATE")
            cap, seconds, deadline = db.execute(
                "SELECT cap,seconds,deadline FROM authority WHERE id=1").fetchone()
            count, unknown = db.execute(
                "SELECT count(*),sum(status='unknown' OR status='usage_unknown') FROM attempt"
            ).fetchone()
            if unknown:
                raise AdmissionDenied("campaign_uncertain_receipt")
            if count >= cap:
                raise AdmissionDenied("campaign_request_limit")
            if deadline is not None and now >= deadline:
                raise AdmissionDenied("campaign_deadline")
            if deadline is None:
                db.execute("UPDATE authority SET started=?,deadline=? WHERE id=1",
                           (now, now + seconds))
            sequence = db.execute("INSERT INTO attempt(request_digest,admitted,status) "
                                  "VALUES(?,?,'admitted')", (digest, now)).lastrowid
            if self.observe_context:
                if context_matches is None:
                    raise ValueError("observed campaign requires context receipt")
                db.execute("INSERT INTO context_receipt_v1(attempt_id,matches) VALUES(?,?)",
                           (sequence,json.dumps(context_matches,separators=(",",":"))))
            if self.observe_shape:
                if shape is None:
                    raise ValueError("observed campaign requires request shape")
                db.execute("INSERT INTO request_shape_v1(attempt_id,shape) VALUES(?,?)",
                           (sequence,json.dumps(shape,separators=(",",":"))))
            db.commit()
            return int(sequence)

    def settle(self, sequence: int, status: str, http_status: int | None,
               usage: tuple[int, int] | None, *, response_shape=None):
        if status not in ("completed", "rejected", "unknown", "usage_unknown"):
            raise ValueError("invalid receipt state")
        if status == "completed" and usage is None:
            raise ValueError("completed requires confirmed usage")
        with self.connection() as db:
            result = db.execute(
                "UPDATE attempt SET status=?,finished=?,http_status=?,input_tokens=?,output_tokens=? "
                "WHERE id=? AND status='admitted'",
                (status, time.time(), http_status, *(usage or (None, None)), sequence))
            if result.rowcount != 1:
                raise RuntimeError("attempt receipt already settled or missing")
            if self.observe_shape and response_shape is not None:
                row = db.execute("SELECT shape FROM request_shape_v1 WHERE attempt_id=?", (sequence,)).fetchone()
                if row is None:
                    raise RuntimeError("missing request shape")
                shape = json.loads(row[0])
                shape["response"] = response_shape
                db.execute("UPDATE request_shape_v1 SET shape=? WHERE attempt_id=?",
                           (json.dumps(shape,separators=(",",":")),sequence))
            db.commit()

    def diagnostic(self, sequence: int, detail: dict):
        with self.connection() as db:
            db.execute("INSERT OR IGNORE INTO rejection_diagnostic(attempt_id,detail) VALUES(?,?)",
                       (sequence, json.dumps(detail, ensure_ascii=False)))
            db.commit()

    def summary(self):
        with self.connection() as db:
            cap, seconds, started, deadline = db.execute(
                "SELECT cap,seconds,started,deadline FROM authority WHERE id=1").fetchone()
            rows = db.execute("SELECT status,count(*),coalesce(sum(input_tokens),0),"
                              "coalesce(sum(output_tokens),0) FROM attempt GROUP BY status").fetchall()
        return {"request_limit": cap, "window_seconds": seconds,
                "first_dispatch_at": started, "deadline": deadline,
                "admitted_attempts": sum(row[1] for row in rows),
                "states": {row[0]: row[1] for row in rows},
                "confirmed_input_tokens": sum(row[2] for row in rows),
                "confirmed_output_tokens": sum(row[3] for row in rows),
                "billing_not_verified": True}

    def close(self):
        self.lock_file.close()


def parse_usage(obj) -> tuple[int, int] | None:
    if not isinstance(obj, dict):
        return None
    usage = obj.get("usage")
    if not isinstance(usage, dict):
        return None
    a, b, total = (usage.get(k) for k in ("prompt_tokens", "completion_tokens", "total_tokens"))
    if any(type(x) is not int or x < 0 for x in (a, b, total)) or a + b != total:
        return None
    return a, b


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class Gateway(http.server.ThreadingHTTPServer):
    daemon_threads = False
    block_on_close = True

    def __init__(self, address, ledger, upstream, model, upstream_key, local_token, *, allow_loopback_http=False):
        parsed = urllib.parse.urlsplit(upstream)
        local_http = (allow_loopback_http and parsed.scheme == "http"
                      and parsed.hostname in ("127.0.0.1", "::1"))
        if (not (parsed.scheme == "https" or local_http) or not parsed.hostname
                or parsed.username or parsed.password or parsed.query or parsed.fragment):
            raise ValueError("HTTPS provider endpoint or explicit literal loopback HTTP required")
        self.ledger, self.model = ledger, model
        self.upstream = upstream.rstrip("/") + "/chat/completions"
        if not upstream_key or not local_token or upstream_key == local_token:
            raise ValueError("separate nonempty gateway and provider credentials required")
        self.upstream_key, self.local_token = upstream_key, local_token
        self.private_wire_values = tuple(v.encode() for v in (upstream_key, local_token, upstream.rstrip("/")) if v)
        self.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect()) if local_http else urllib.request.build_opener(NoRedirect())
        super().__init__(address, GatewayHandler)


def provider_retry_after(value) -> str | None:
    """Permit only a valid standard Retry-After value, not arbitrary headers."""
    if not isinstance(value,str) or len(value)>128 or "\r" in value or "\n" in value:
        return None
    value=value.strip()
    if value.isascii() and value.isdigit() and len(value)<=19:
        return value
    try:
        date=email.utils.parsedate_to_datetime(value)
        if date.tzinfo is not None:
            return email.utils.format_datetime(date.astimezone(timezone.utc),usegmt=True)
    except (ValueError,TypeError,OverflowError):
        pass
    return None


class GatewayHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        # Never log raw path, provider response, headers, input, or secret.
        pass

    def authorized(self):
        return hmac.compare_digest(self.headers.get("Authorization", ""),
                                   "Bearer " + self.server.local_token)

    def send_error_json(self, status: int, code: str, *, retry_after: str | None = None):
        body = json.dumps({"error": {"message": code, "type": code, "code": code}}).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        if retry_after is not None:
            self.send_header("Retry-After", retry_after)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        self.wfile.write(body)

    def do_GET(self):
        if not self.authorized():
            return self.send_error_json(401, "gateway_unauthorized")
        if self.path != "/campaign/status":
            return self.send_error_json(404, "gateway_route_not_found")
        body = json.dumps(self.server.ledger.summary()).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if not self.authorized():
            return self.send_error_json(401, "gateway_unauthorized")
        if self.path != "/v1/chat/completions":
            return self.send_error_json(404, "gateway_route_not_found")
        try:
            size = int(self.headers.get("Content-Length", ""))
            if not 0 < size <= MAX_BODY:
                raise ValueError("size")
            raw = self.rfile.read(size)
            if len(raw) != size:
                raise ValueError("incomplete")
            obj = json.loads(raw)
            if not isinstance(obj, dict) or obj.get("model") != self.server.model:
                raise ValueError("model")
        except (ValueError, OSError):
            return self.send_error_json(400, "gateway_invalid_request")
        try:
            seq = self.server.ledger.admit(hashlib.sha256(raw).hexdigest(),
                context_matches=context_receipt(obj) if self.server.ledger.observe_context else None,
                shape=request_shape(obj, len(raw), self.server.local_token.encode())
                    if self.server.ledger.observe_shape else None)
        except AdmissionDenied as exc:
            # Terminal operator authorization boundary, not temporary contention.
            return self.send_error_json(403, str(exc))
        self.forward(seq, raw, obj.get("stream") is True)

    def forward(self, seq, raw, streaming):
        status = "unknown"
        status_code = None
        usage = None
        started = False
        terminal = False
        delivery_incomplete = False
        settled = False
        started_at = time.monotonic()
        response_shape = {"response_headers_ms": None, "first_data_ms": None,
                          "provider_observed_ms": None, "cached_input_tokens": None}
        def elapsed():
            return round((time.monotonic() - started_at) * 1000, 3)
        observed_cache_values: set[int] = set()
        def observe_outcome(value):
            if not isinstance(value, dict):
                return
            for choice in value.get("choices") or ():
                if not isinstance(choice, dict):
                    continue
                finish = choice.get("finish_reason")
                if finish in ("stop", "length", "tool_calls", "content_filter", "function_call"):
                    reasons = response_shape.setdefault("finish_reasons", [])
                    if finish not in reasons:
                        reasons.append(finish)
        def observe_usage(value, confirmed):
            if confirmed is None:
                return
            details = value["usage"].get("prompt_tokens_details")
            cached = details.get("cached_tokens") if isinstance(details, dict) else None
            if type(cached) is int and 0 <= cached <= confirmed[0]:
                observed_cache_values.add(cached)
                # A repeated terminal usage frame may disagree on cache
                # metadata even when the confirmed input/output totals match.
                # Do not turn conflicting observations into a known value.
                response_shape["cached_input_tokens"] = (
                    cached if len(observed_cache_values) == 1 else None)
                if len(observed_cache_values) > 1:
                    response_shape["cache_conflict"] = True
        try:
            request = urllib.request.Request(
                self.server.upstream, data=raw, method="POST",
                headers={"Authorization": "Bearer " + self.server.upstream_key,
                         "Content-Type": "application/json", "Accept-Encoding": "identity",
                         "Accept": "text/event-stream" if streaming else "application/json"})
            try:
                response = self.server.opener.open(request, timeout=300)
            except urllib.error.HTTPError as exc:
                status_code = exc.code
                retry_after = provider_retry_after(exc.headers.get("Retry-After") if exc.headers else None)
                if retry_after is not None:
                    response_shape["retry_after"] = retry_after
                response_shape["response_headers_ms"] = elapsed()
                # Retain bounded private operator diagnosis, not raw prompts,
                # credentials, or arbitrary response headers. Never forward it.
                try:
                    details = exc.read(16384)
                    for private in self.server.private_wire_values:
                        details = details.replace(private, b"[redacted]")
                    request_object = json.loads(raw)
                    shapes = []
                    for tool in request_object.get("tools") or []:
                        function = tool.get("function") or {}
                        schema = function.get("parameters") or {}
                        shapes.append({"name": function.get("name"), "root_type": schema.get("type"),
                                       "root_keys": sorted(schema)})
                    self.server.ledger.diagnostic(seq,
                        {"http_status": status_code, "provider_error": details.decode(errors="replace"),
                         "tools": shapes, "request_keys": sorted(request_object)})
                finally:
                    exc.close()
                # An HTTP rejection is counted as a physical attempt; errors
                # must not echo potentially private provider details.
                status = "rejected" if 400 <= status_code < 500 else "unknown"
                # A complete HTTP error response can be consumed before this
                # handler returns. Publish the durable receipt before sending
                # the terminal response, so status observers see its closure.
                response_shape["provider_observed_ms"] = elapsed()
                self.server.ledger.settle(seq, status, status_code, None, response_shape=response_shape)
                settled = True
                if retry_after is not None:
                    self.send_error_json(status_code if 400 <= status_code < 600 else 502,
                                         "provider_http_error", retry_after=retry_after)
                else:
                    self.send_error_json(status_code if 400 <= status_code < 600 else 502,
                                         "provider_http_error")
                return
            with response:
                status_code = response.status
                response_shape["response_headers_ms"] = elapsed()
                if not 200 <= status_code < 300:
                    self.send_error_json(502, "provider_invalid_status")
                    return
                self.send_response(status_code)
                self.send_header("Content-Type", response.headers.get("Content-Type", "application/json"))
                self.send_header("Connection", "close")
                self.end_headers()
                started = True
                self.close_connection = True
                if streaming:
                    while True:
                        line = response.readline(MAX_LINE + 1)
                        if not line:
                            break
                        if len(line) > MAX_LINE:
                            raise ValueError("SSE line exceeds bound")
                        if any(secret in line for secret in self.server.private_wire_values):
                            raise ValueError("private provider metadata echoed")
                        if line.startswith(b"data:"):
                            payload = line[5:].strip()
                            if payload == b"[DONE]":
                                terminal = True
                                # Receipt and downstream delivery are distinct.
                                # Once the provider's terminal marker and usage
                                # are observed, a closed client cannot undo them.
                                status = "completed" if usage is not None else "usage_unknown"
                            elif payload:
                                if response_shape["first_data_ms"] is None:
                                    response_shape["first_data_ms"] = elapsed()
                                value = json.loads(payload)
                                observed = parse_usage(value)
                                if self.server.ledger.observe_shape:
                                    observe_usage(value, observed)
                                    observe_outcome(value)
                                if observed is not None:
                                    if usage is not None and usage != observed:
                                        raise ValueError("conflicting usage receipts")
                                    usage = observed
                        self.wfile.write(line)
                        self.wfile.flush()
                    if not terminal:
                        raise ValueError("missing terminal SSE marker")
                else:
                    body = response.read(MAX_BODY + 1)
                    if len(body) > MAX_BODY:
                        raise ValueError("response exceeds bound")
                    if any(secret in body for secret in self.server.private_wire_values):
                        raise ValueError("private provider metadata echoed")
                    value = json.loads(body)
                    usage = parse_usage(value)
                    if self.server.ledger.observe_shape:
                        observe_usage(value, usage)
                        observe_outcome(value)
                    terminal = True
                    status = "completed" if usage is not None else "usage_unknown"
                    self.wfile.write(body)
                    self.wfile.flush()
                status = "completed" if usage is not None else "usage_unknown"
        except (OSError, ValueError, urllib.error.URLError, http.client.HTTPException) as exc:
            delivery_incomplete = started and isinstance(exc, (BrokenPipeError, ConnectionResetError))
            # Preserve completed upstream evidence when downstream delivery
            # fails *after* a terminal receipt. Never turn an incomplete
            # upstream stream into confirmed success merely because HTTP=200.
            if not terminal and status != "rejected":
                status = "unknown"
            known = {"missing terminal SSE marker", "SSE line exceeds bound",
                     "private provider metadata echoed", "conflicting usage receipts",
                     "response exceeds bound"}
            reason = str(exc) if isinstance(exc, ValueError) and str(exc) in known else type(exc).__name__
            nested = getattr(exc, "reason", None)
            transport = ({"type": type(nested).__name__, "errno": getattr(nested, "errno", None)}
                         if isinstance(nested, BaseException) else None)
            self.server.ledger.diagnostic(seq, {"kind":"interrupted_transfer","reason":reason,
                "transport":transport,
                "http_status":status_code,"provider_terminal_observed":terminal,
                "usage_observed":usage is not None,"downstream_delivery_incomplete":delivery_incomplete})
            if not started:
                try:
                    self.send_error_json(502, "provider_outcome_unknown")
                except OSError:
                    pass
        finally:
            if status == "usage_unknown":
                self.server.ledger.diagnostic(seq, {"kind":"missing_usage",
                    "http_status":status_code,"provider_terminal_observed":terminal})
            if not settled:
                response_shape["provider_observed_ms"] = elapsed()
                self.server.ledger.settle(seq, status, status_code, usage, response_shape=response_shape)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--state-dir", type=Path, required=True)
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--request-limit", type=int, default=1500)
    parser.add_argument("--window-seconds", type=int, default=21600)
    parser.add_argument("--observe-context",action="store_true")
    parser.add_argument("--observe-shape",action="store_true")
    parser.add_argument("--allow-loopback-http",action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    upstream = os.environ["NOFY_RSI_LIVE_BASE_URL"]
    if "://" not in upstream:
        upstream = "https://" + upstream
    model = os.environ["NOFY_RSI_LIVE_MODEL"]
    identity = hashlib.sha256(json.dumps([upstream, model], separators=(",", ":")).encode()).hexdigest()
    with contextlib.ExitStack() as stack:
        ledger = CampaignLedger(args.state_dir, identity, args.request_limit, args.window_seconds, observe_context=args.observe_context, observe_shape=args.observe_shape)
        stack.callback(ledger.close)
        gateway = Gateway(("127.0.0.1", args.port), ledger, upstream, model,
                          os.environ["NOFY_RSI_LIVE_API_KEY"], os.environ["NOFY_EVAL_GATEWAY_TOKEN"],
                          allow_loopback_http=args.allow_loopback_http)
        stack.callback(gateway.server_close)
        # Only the local endpoint is published; no upstream/model keys.
        print(json.dumps({"port": gateway.server_port, "state": "ready"}), flush=True)
        gateway.serve_forever()


if __name__ == "__main__":
    main()
