import unittest

from live_eval.confined_workspace_smoke import fixture_root_scope, scope_ops
from live_eval.workspace_friction_runner import ci_delta, stock_rows


class WorkspaceFrictionTests(unittest.TestCase):
    def test_root_scope_requires_exact_native_offer_and_fixture_workspace(self):
        good = {"call":{"name":"run_command"}, "scope_offer":{"scopes":["once","root"],
                "match":{"match":"confined_workspace","workspace":"/fixture",
                         "boundary_identity":"a"*64}}}
        self.assertEqual(fixture_root_scope(good, "/fixture"), "root")
        self.assertEqual(fixture_root_scope(good, "/different"), "once")
        for patch in ({"boundary_identity":"fake"}, {"match":"same_tool_and_arguments"},
                      {"workspace":"/other"}):
            offer = {**good["scope_offer"],"match":{**good["scope_offer"]["match"],**patch}}
            self.assertEqual(fixture_root_scope({**good,"scope_offer":offer}, "/fixture"),"once")
        self.assertEqual(fixture_root_scope({**good,"call":{"name":"write_file"}}, "/fixture"),"once")
        self.assertEqual(fixture_root_scope({**good,"scope_offer":{}}, "/fixture"),"once")
        self.assertEqual(fixture_root_scope({**good,"scope_offer":{**good["scope_offer"],"scopes":["once"]}}, "/fixture"),"once")
        self.assertEqual(scope_ops()[-1]["module_id"], "effect-approval")
        self.assertEqual(scope_ops()[-1]["factory"], "policy.on_tools")

    def test_stock_oracle_exact_cents_and_dates_not_order(self):
        rows = [{"symbol":"S", "date":"Dec 1 2001", "price":"0.29"},
                {"symbol":"S", "date":"Jan 1 2001", "price":"1.01"},
                {"symbol":"S", "date":"Jan 1 2000", "price":"99.00"}]
        self.assertEqual(stock_rows(rows,2001,2001,{"S"}), {"symbols":[
            {"symbol":"S","records":2,"min_cents":29,"max_cents":101,"total_cents":130,
             "first_date":"2001-01-01","last_date":"2001-12-01"}]})

    def test_ci_delta_distinguishes_cancellation_and_failure(self):
        def j(name,outcome,runner=True):
            return {"name":name,"conclusion":outcome,"runner_assigned":runner,"steps":[]}
        before={"jobs":[j("recovered","failure"),j("changed","success"),j("old","success"),
                        j("persistent","failure"),j("unknown","success")]}
        after={"jobs":[j("recovered","success"),j("changed","failure"),j("new","failure"),
                       j("persistent","failure"),j("unknown","cancelled",False)]}
        self.assertEqual(ci_delta(before,after),{"recovered":["recovered"],"new_failures":["changed"],
          "still_failed":["persistent"],"added":["new"],"removed":["old"],"unassigned_after":["unknown"]})
