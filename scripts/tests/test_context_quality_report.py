import unittest

from scripts.live_eval.context_quality_report import usage_categories


class ContextQualityReport(unittest.TestCase):
    def example(self):
        def usage(i, o, provider):
            return {"event": {"type": "model_usage", "input_tokens": i, "output_tokens": o,
                              "info": {"provider":provider}}}
        return {"checks":{"confirmed_usage":True,"ledger":True,"settled_gateway":True},
                "stats":{"confirmed_input_tokens":150,"confirmed_output_tokens":15,
                         "ledger_used":{"model_calls":2}},
                "events":[usage(100,10,{"native":{"usage":{"prompt_tokens_details":{"cached_tokens":80}}}}),
                          usage(50,5,{"purpose":"context_compaction"})],
                "gateway_before":{"admitted_attempts":6},"gateway_after":{"admitted_attempts":8}}

    def test_reported_cache_and_unknown_maintenance_are_distinct(self):
        totals = usage_categories(self.example())
        self.assertEqual(totals["reported_cached"],80)
        self.assertEqual(totals["reported_uncached"],20)
        self.assertEqual(totals["cache_unknown_input"],50)
        self.assertEqual(totals["maintenance_tokens"],55)
        self.assertEqual(totals["physical_calls"],2)

    def test_invalid_receipt_does_not_get_credited(self):
        data = self.example()
        data["stats"]["confirmed_input_tokens"] = 151
        with self.assertRaises(ValueError):
            usage_categories(data)
        data = self.example()
        data["gateway_after"]["admitted_attempts"] = 9
        with self.assertRaises(ValueError):
            usage_categories(data)

    def test_out_of_range_cache_is_unknown_not_clamped(self):
        data = self.example()
        data["events"][0]["event"]["info"]["provider"]["native"]["usage"]["prompt_tokens_details"]["cached_tokens"] = 999
        totals = usage_categories(data)
        self.assertEqual(totals["cache_unknown_input"],150)
        self.assertEqual(totals["reported_cached"],0)
        self.assertEqual(totals["cache_observations"],0)


if __name__ == "__main__":
    unittest.main()
