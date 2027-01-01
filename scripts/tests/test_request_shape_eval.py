import contextlib
import json
import http.client
import threading
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from live_eval.campaign_gateway import CampaignLedger, Gateway, request_shape
from test_campaign_gateway import FakeOpener
from live_eval.request_shape_report import compare, report, usage_categories


class ShapeTest(unittest.TestCase):
    def test_metadata_only_and_size_reconciliation(self):
        obj = {"model":"test-private-model", "messages":[{"role":"system","content":"secret instruction"},
               {"role":"user","content":[{"type":"text","text":"你好"},
               {"type":"image_url","image_url":{"url":"data:image/png;base64,SECRET_IMAGE"}}]},
               {"role":"tool","content":"secret result","tool_call_id":"secret call"}],
               "tools":[{"type":"function","function":{"name":"secret_tool","parameters":{"type":"object"}}}]}
        encoded = json.dumps(obj,ensure_ascii=False,sort_keys=True,separators=(",",":")).encode()
        shape = request_shape(obj,len(encoded),b"key-A")
        view = json.dumps(shape)
        for private in ("secret instruction", "SECRET_IMAGE", "secret_tool", "secret result", "你好", "test-private-model"):
            self.assertNotIn(private,view)
        self.assertEqual(shape["canonical_bytes"],len(encoded))
        self.assertEqual(sum(v["bytes"] for v in shape["messages"]+shape["tools"])+shape["container_and_settings_bytes"],len(encoded))
        self.assertEqual([x["kind"] for x in shape["messages"][1]["parts"]],["text","image_url"])
        self.assertNotEqual(shape["tools"],request_shape(obj,len(encoded),b"key-B")["tools"])
        self.assertEqual(shape,request_shape(obj,len(encoded),b"key-A"))

    def test_repetition_is_multiset_not_position(self):
        a,b = {"id":"a","bytes":10},{"id":"b","bytes":20}
        self.assertEqual(compare([a,a,b],[a,b]),{"repeat_bytes":30,"new_bytes":10,"stable_prefix_bytes":10})
        self.assertEqual(compare([b,a],[a,b]),{"repeat_bytes":30,"new_bytes":0,"stable_prefix_bytes":0})

    def test_gateway_preserves_wire_and_conflicting_cache_stays_unknown(self):
        with tempfile.TemporaryDirectory() as d:
            ledger=CampaignLedger(Path(d),"identity",3,30,observe_shape=True)
            with Gateway(("127.0.0.1",0),ledger,"https://provider.invalid/v1",
                         "model","upstream-key","operator-token") as gateway:
                payload=(b'data: {"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}\n\n'
                         b'data: {"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5,"prompt_tokens_details":{"cached_tokens":1}}}\n\n'
                         b'data: {"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5,"prompt_tokens_details":{"cached_tokens":2}}}\n\n'
                         b'data: [DONE]\n\n')
                gateway.opener=FakeOpener(payload)
                server=threading.Thread(target=gateway.serve_forever,daemon=True)
                server.start()
                try:
                    body=b'{"model":"model","stream":true,"temperature":0,"max_tokens":32768,"messages":[{"role":"user","content":"sample"}]}'
                    conn=http.client.HTTPConnection("127.0.0.1",gateway.server_port,timeout=5)
                    try:
                        conn.request("POST","/v1/chat/completions",body,{"Authorization":"Bearer operator-token"})
                        response=conn.getresponse()
                        self.assertEqual((response.status,response.read()),(200,payload))
                    finally:
                        conn.close()
                finally:
                    gateway.shutdown()
                    server.join()
            with ledger.connection() as db:
                row=db.execute("SELECT a.status,a.input_tokens,a.output_tokens,s.shape FROM attempt a JOIN request_shape_v1 s ON a.id=s.attempt_id").fetchone()
            self.assertEqual(row[:3],("completed",3,2))
            shape=json.loads(row[3])
            self.assertEqual(shape["wire_bytes"],len(body))
            self.assertEqual(shape["wire_controls"],{"stream":True,"temperature":0,"max_tokens":32768})
            self.assertEqual(shape["response"]["finish_reasons"],["length"])
            self.assertEqual(gateway.opener.calls[0][2],body)
            self.assertIsNone(shape["response"]["cached_input_tokens"])
            self.assertTrue(shape["response"]["cache_conflict"])
            self.assertGreaterEqual(shape["response"]["first_data_ms"],shape["response"]["response_headers_ms"])
            ledger.close()

    def test_atomic_shape_and_receipt_coverage(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            authority = root/"authority"
            ledger=CampaignLedger(authority,"identity",3,30,observe_shape=True)
            shape=request_shape({"messages":[{"role":"user","content":"test"}],"tools":[]},100,b"k")
            with self.assertRaisesRegex(ValueError,"requires request shape"):
                ledger.admit("missing")
            self.assertEqual(ledger.summary()["admitted_attempts"],0)
            before=ledger.summary()
            rid=ledger.admit("digest",shape=shape)
            self.assertEqual(rid,1)
            ledger.settle(rid,"completed",200,(11,3),response_shape={
                "response_headers_ms":4,"first_data_ms":6,"provider_observed_ms":9,"cached_input_tokens":4})
            after=ledger.summary()
            ledger.close()
            with self.assertRaisesRegex(ValueError,"authorization changed"):
                CampaignLedger(authority,"identity",3,30)
            (root/"turn.result.json").write_text(json.dumps({
                "case":"turn","session_id":"session","gateway_before":before,"gateway_after":after,
                "checks":{"terminal":True,"ledger":True,"physical_dispatch":True,"confirmed_usage":True,"settled_gateway":True},
                "stats":{"budget_accounting_error":0,"ledger_used":{"model_calls":1},
                         "confirmed_input_tokens":11,"confirmed_output_tokens":3},"wall_ms":10}))
            (root/"turn.independent.json").write_text('{"passed":false}')
            result=report(root)
            self.assertEqual(result["uncovered_attempts"],[])
            row=result["turns"][0]
            self.assertFalse(row["independent_goal_passed"])
            self.assertEqual(row["totals"]["reported_cached_input_tokens"],4)
            self.assertEqual(row["totals"]["reported_uncached_input_tokens"],7)
            self.assertTrue(row["requests"][0]["first_session_request"])
            with contextlib.closing(sqlite3.connect(authority/"dispatch.sqlite3")) as db:
                with db:
                    db.execute("DELETE FROM request_shape_v1")
            with self.assertRaisesRegex(ValueError,"missing terminal provider shape"):
                report(root)

    def test_usage_categories_reconciles_events_and_fails_closed(self):
        result = {
            "checks": {"confirmed_usage": True, "ledger": True, "settled_gateway": True},
            "gateway_before": {"admitted_attempts": 2},
            "gateway_after": {"admitted_attempts": 4},
            "stats": {
                "confirmed_input_tokens": 30,
                "confirmed_output_tokens": 9,
                "ledger_used": {"model_calls": 2},
            },
            "events": [
                {"event": {"type": "model_usage", "input_tokens": 20, "output_tokens": 5,
                           "info": {"provider": {"native": {"usage": {"prompt_tokens_details": {"cached_tokens": 8}}}}}}},
                {"event": {"type": "model_usage", "input_tokens": 10, "output_tokens": 4,
                           "info": {"provider": {"purpose": "context_compaction"}}}},
            ],
        }
        totals = usage_categories(result)
        self.assertEqual(totals["input"], 30)
        self.assertEqual(totals["output"], 9)
        self.assertEqual(totals["usage_events"], 2)
        self.assertEqual(totals["physical_calls"], 2)
        self.assertEqual(totals["maintenance_usage_events"], 1)
        self.assertEqual(totals["maintenance_tokens"], 14)
        self.assertEqual(totals["reported_cached"], 8)
        self.assertEqual(totals["reported_uncached"], 12)
        self.assertEqual(totals["cache_unknown_input"], 10)
        bad = dict(result, stats={**result["stats"], "confirmed_output_tokens": 8})
        with self.assertRaisesRegex(ValueError, "event usage and confirmed ledger differ"):
            usage_categories(bad)


if __name__ == "__main__":
    unittest.main()
