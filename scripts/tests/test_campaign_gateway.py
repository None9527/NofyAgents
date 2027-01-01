import concurrent.futures
import http.client
import io
import json
from pathlib import Path
import sys
import tempfile
import threading
import time
import unittest
import urllib.error

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from live_eval.campaign_gateway import AdmissionDenied, CampaignLedger, Gateway, GatewayHandler, parse_usage, provider_retry_after


class EndpointPolicyTest(unittest.TestCase):
    def test_explicit_loopback_http_only(self):
        with tempfile.TemporaryDirectory() as d:
            ledger=CampaignLedger(Path(d),"endpoint-test",2,3600)
            try:
                for url,allowed in (("http://127.0.0.1:30000/v1",False),
                    ("http://192.168.31.55:30000/v1",True),
                    ("http://localhost:30000/v1",True),
                    ("http://127.0.0.1:30000/v1?x=y",True)):
                    with self.assertRaisesRegex(ValueError,"loopback"):
                        Gateway(("127.0.0.1",0),ledger,url,"m","provider","local",allow_loopback_http=allowed)
                gateway=Gateway(("127.0.0.1",0),ledger,"http://127.0.0.1:30000/v1","m","provider","local",
                                allow_loopback_http=True)
                self.assertEqual(gateway.upstream,"http://127.0.0.1:30000/v1/chat/completions")
                gateway.server_close()
            finally:
                ledger.close()


class LedgerTest(unittest.TestCase):
    def test_concurrent_shared_limit_and_restart(self):
        with tempfile.TemporaryDirectory() as d:
            directory = Path(d)
            ledger = CampaignLedger(directory, "identity", 7, 3600)
            try:
                def attempt(i):
                    try:
                        rid = ledger.admit(str(i))
                    except AdmissionDenied:
                        return False
                    ledger.settle(rid, "completed", 200, (1, 2))
                    return True
                with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
                    self.assertEqual(sum(pool.map(attempt, range(40))), 7)
                s = ledger.summary()
                self.assertEqual(s["admitted_attempts"], 7)
                self.assertEqual(s["confirmed_input_tokens"], 7)
                self.assertEqual(s["confirmed_output_tokens"], 14)
                with self.assertRaises(BlockingIOError):
                    CampaignLedger(directory, "identity", 7, 3600)
            finally:
                ledger.close()
            reopened = CampaignLedger(directory, "identity", 7, 3600)
            try:
                self.assertEqual(reopened.summary(), s)
                with self.assertRaisesRegex(AdmissionDenied, "campaign_request_limit"):
                    reopened.admit("eighth")
            finally:
                reopened.close()
            with self.assertRaisesRegex(ValueError, "authorization changed"):
                CampaignLedger(directory, "identity", 8, 3600)

    def test_uncertain_admission_on_restart_never_refunded(self):
        with tempfile.TemporaryDirectory() as d:
            directory = Path(d)
            ledger = CampaignLedger(directory, "identity", 10, 3600)
            ledger.admit("pending")
            ledger.close()
            reopened = CampaignLedger(directory, "identity", 10, 3600)
            try:
                s = reopened.summary()
                self.assertEqual(s["admitted_attempts"], 1)
                self.assertEqual(s["states"], {"unknown": 1})
                with self.assertRaisesRegex(AdmissionDenied, "campaign_uncertain"):
                    reopened.admit("new")
            finally:
                reopened.close()

    def test_deadline_starts_only_at_first_admission_and_survives_restart(self):
        with tempfile.TemporaryDirectory() as d:
            directory = Path(d)
            ledger = CampaignLedger(directory, "identity", 5, 1)
            self.assertIsNone(ledger.summary()["deadline"])
            rid = ledger.admit("one")
            ledger.settle(rid, "completed", 200, (0, 1))
            deadline = ledger.summary()["deadline"]
            ledger.close()
            reopened = CampaignLedger(directory, "identity", 5, 1)
            try:
                self.assertEqual(reopened.summary()["deadline"], deadline)
                time.sleep(max(0, deadline - time.time()) + .03)
                with self.assertRaisesRegex(AdmissionDenied, "campaign_deadline"):
                    reopened.admit("late")
            finally:
                reopened.close()


class FakeResponse(io.BytesIO):
    status = 200
    headers = {"Content-Type": "text/event-stream"}

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()


class FakeOpener:
    def __init__(self, payload):
        self.payload = payload
        self.calls = []

    def open(self, req, timeout):
        self.calls.append((req.full_url, req.get_header("Authorization"), req.data))
        return FakeResponse(self.payload)


class GatewayTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.ledger = CampaignLedger(Path(self.temp.name), "identity", 3, 3600)
        self.gateway = Gateway(("127.0.0.1", 0), self.ledger,
                               "https://provider.invalid/v1", "model", "upstream-test-secret", "loopback-test-token")
        self.serve = threading.Thread(target=self.gateway.serve_forever, daemon=True)
        self.serve.start()

    def tearDown(self):
        self.gateway.shutdown()
        self.gateway.server_close()
        self.serve.join()
        self.ledger.close()
        self.temp.cleanup()

    def request(self, *, token="loopback-test-token", model="model", stream=True,
                path="/v1/chat/completions"):
        conn = http.client.HTTPConnection("127.0.0.1", self.gateway.server_port, timeout=5)
        try:
            body = json.dumps({"model": model, "stream": stream, "messages": []})
            conn.request("POST", path, body, {"Authorization": "Bearer " + token,
                                             "Content-Type": "application/json"})
            response = conn.getresponse()
            return response.status, response.read()
        finally:
            conn.close()

    def test_valid_stream_usage_and_rejected_invalid_requests(self):
        payload = (b'data: {"choices":[{"delta":{"content":"ok"}}]}\n\n'
                   b'data: {"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}\n\n'
                   b'data: [DONE]\n\n')
        opener = FakeOpener(payload)
        self.gateway.opener = opener
        self.assertEqual(self.request(token="incorrect")[0], 401)
        self.assertEqual(self.request(model="other")[0], 400)
        self.assertEqual(self.request(path="/other")[0], 404)
        self.assertEqual(self.ledger.summary()["admitted_attempts"], 0)
        for _ in range(3):
            self.assertEqual(self.request(), (200, payload))
        self.assertEqual(self.request()[0], 403)
        self.assertEqual(len(opener.calls), 3)
        self.assertTrue(all(c[1] == "Bearer upstream-test-secret" for c in opener.calls))
        self.assertEqual(self.ledger.summary()["confirmed_input_tokens"], 9)
        self.assertEqual(self.ledger.summary()["confirmed_output_tokens"], 6)

    def test_complete_stream_without_usage_stops(self):
        self.gateway.opener = FakeOpener(b'data: [DONE]\n\n')
        self.assertEqual(self.request()[0], 200)
        self.assertEqual(self.ledger.summary()["states"], {"usage_unknown": 1})
        self.assertEqual(self.request()[0], 403)

    def test_incomplete_stream_is_uncertain_even_if_usage_seen(self):
        self.gateway.opener = FakeOpener(
            b'data: {"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}\n\n')
        self.assertEqual(self.request()[0], 200)
        self.assertEqual(self.ledger.summary()["states"], {"unknown": 1})
        self.assertEqual(self.request()[0], 403)

    def test_client_disconnect_after_terminal_marker_preserves_provider_receipt(self):
        payload=(b'data: {"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}\n\n'
                 b'data: [DONE]\n\n')
        self.gateway.opener = FakeOpener(payload)
        class ClosedAtTerminal:
            def write(self, line):
                if b"[DONE]" in line:
                    raise BrokenPipeError("client disconnected")
            def flush(self):
                pass
        handler=GatewayHandler.__new__(GatewayHandler)
        handler.server=self.gateway
        handler.wfile=ClosedAtTerminal()
        handler.send_response=lambda status:None
        handler.send_header=lambda name,value:None
        handler.end_headers=lambda:None
        raw=b'{"model":"model","stream":true}'
        seq=self.ledger.admit("terminal-client-disconnect")
        handler.forward(seq,raw,True)
        summary=self.ledger.summary()
        self.assertEqual(summary["states"],{"completed":1})
        self.assertEqual(summary["confirmed_input_tokens"],3)
        self.assertEqual(summary["confirmed_output_tokens"],2)
        with self.ledger.connection() as db:
            details=json.loads(db.execute("SELECT detail FROM rejection_diagnostic WHERE attempt_id=?",(seq,)).fetchone()[0])
        self.assertTrue(details["provider_terminal_observed"])
        self.assertTrue(details["downstream_delivery_incomplete"])

    def test_known_rejection_diagnostic_is_private_and_counted(self):
        class Reject:
            def open(self, req, timeout):
                raise urllib.error.HTTPError(req.full_url, 400, "bad request", {},
                    io.BytesIO(b'{"error":"invalid upstream-test-secret"}'))
        self.gateway.opener = Reject()
        http, body = self.request()
        self.assertEqual(http, 400)
        self.assertNotIn(b"upstream-test-secret", body)
        self.assertEqual(self.ledger.summary()["states"], {"rejected": 1})
        with self.ledger.connection() as db:
            detail = db.execute("SELECT detail FROM rejection_diagnostic").fetchone()[0]
        self.assertNotIn("upstream-test-secret", detail)
        self.assertIn("[redacted]", detail)
        self.assertIn("invalid", detail)

    def test_retry_after_retained_without_arbitrary_headers(self):
        class Reject:
            def open(self,req,timeout):
                raise urllib.error.HTTPError(req.full_url,429,"rate limited",
                    {"Retry-After":"2","X-Private":"should-not-leak"},io.BytesIO(b"rate limited"))
        self.gateway.opener=Reject()
        conn=http.client.HTTPConnection("127.0.0.1",self.gateway.server_port,timeout=5)
        try:
            conn.request("POST","/v1/chat/completions",b'{"model":"model","stream":true}',
                         {"Authorization":"Bearer loopback-test-token"})
            resp=conn.getresponse()
            self.assertEqual(resp.status,429)
            self.assertEqual(resp.getheader("Retry-After"),"2")
            self.assertIsNone(resp.getheader("X-Private"))
            resp.read()
        finally:
            conn.close()
        self.assertEqual(self.ledger.summary()["states"],{"rejected":1})
        self.assertIsNone(provider_retry_after("2\r\nX-Malicious: x"))
        self.assertEqual(provider_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),"Wed, 21 Oct 2015 07:28:00 GMT")

    def test_rejection_is_settled_before_terminal_delivery(self):
        class Reject:
            def open(self, req, timeout):
                raise urllib.error.HTTPError(req.full_url, 400, "bad request", {},
                    io.BytesIO(b'{"error":"invalid"}'))
        self.gateway.opener = Reject()
        handler = GatewayHandler.__new__(GatewayHandler)
        handler.server = self.gateway
        seen = []
        def before_delivery(status, message):
            seen.append((status, self.ledger.summary()["states"]))
        handler.send_error_json = before_delivery
        seq = self.ledger.admit("confirmed-rejection-before-delivery")
        handler.forward(seq, b'{"model":"model","stream":true}', True)
        self.assertEqual(seen, [(400, {"rejected": 1})])
        self.assertEqual(self.ledger.summary()["states"], {"rejected": 1})

    def test_usage_requires_valid_total(self):
        self.assertIsNone(parse_usage({"usage": {"prompt_tokens": 1, "completion_tokens": 2,
                                                "total_tokens": 4}}))
        self.assertEqual(parse_usage({"usage": {"prompt_tokens": 1, "completion_tokens": 2,
                                                 "total_tokens": 3}}), (1, 2))


if __name__ == "__main__":
    unittest.main()
