import json
import tempfile
import sqlite3
import unittest
from pathlib import Path
from unittest.mock import patch
from live_eval.real_long_horizon_corpus import weather, historical_prices, flight_delays, artifact_verifier, source
from live_eval.real_long_horizon_continuity import verify_artifact
from live_eval.real_long_horizon_runner import exclude_admitted_pairs


class RealLongHorizonTests(unittest.TestCase):
    def test_weather_ties_and_integer_precision(self):
        s = "date,precipitation,temp_max,temp_min,wind,weather\n2022-02-01,20.0,30,5,1,rain\n2022-01-01,20.0,30,5,1,rain\n2022-01-02,0.0,29.9,2,1,dry\n"
        row = weather(s)["years"][0]
        self.assertEqual(row["rain_tenths_mm"], 400)
        self.assertEqual(row["wettest_month"], "2022-01")
        self.assertEqual(row["peak_dates"], ["2022-01-01", "2022-02-01"])
        self.assertEqual(row["heavy_rain_days"], 2)
        self.assertEqual(row["hot_days"], 2)

    def test_prices_intersection_not_forward_fill(self):
        s = "symbol,date,price\nA,Jan 1 2000,1.00\nA,Mar 1 2000,1.10\nA,Apr 1 2000,1.00\nB,Mar 1 2000,2.00\nB,Apr 1 2000,2.15\n"
        got = historical_prices(s)
        self.assertEqual(got["common_dates"], 2)
        self.assertEqual(got["common_first"], "2000-03-01")
        self.assertEqual(got["common_end_prices_cents"], {"A":100,"B":215})
        self.assertEqual(got["symbols"][0]["largest_abs_change_date"], "2000-03-01")

    def test_flight_direction_and_negative_delay(self):
        rows = [{"origin":"A","destination":"B","delay":30,"distance":4,"date":"2020/01/01 01:00"},
                {"origin":"B","destination":"A","delay":-1,"distance":4,"date":"2020/01/02 01:00"}]
        got = flight_delays(json.dumps(rows))
        self.assertEqual(got["directional_routes"], 2)
        self.assertEqual(got["top_routes"][1]["delay_sum_minutes"], -1)
        self.assertEqual(got["total_late_30"], 1)

    def test_digest_mismatch_fails_closed(self):
        with tempfile.TemporaryDirectory() as d:
            (Path(d)/"stocks.csv").write_text("not the source")
            with self.assertRaises(ValueError):
                source(Path(d),"stocks.csv")

    def test_continuity_artifact_preserves_exact_json_and_rejects_duplicate_key(self):
        with tempfile.TemporaryDirectory() as d:
            report=Path(d)/"report.json"
            for text,ok in (('{"x":1}',True),('{"x":true}',False),('{"x":1,"x":1}',False)):
                report.write_text(text)
                self.assertEqual(verify_artifact(report,{"x":1}),ok)

    def test_prior_unknown_pair_is_excluded_and_never_replayed(self):
        tasks={i:{"source":{"sha256":i},"task":{"id":i}} for i in ("a","b","c","d")}
        order=[("family",i,"learn" if i=="a" else "holdout") for i in tasks]
        with tempfile.TemporaryDirectory() as d:
            state=Path(d);phase=state/"c6-real-long-horizon-data"
            phase.mkdir();(state/"authority").mkdir()
            (phase/"manifest.json").write_text(json.dumps({"protocol":"nofy.c6.real-long-horizon/v1","model":"m","tasks":tasks}))
            (phase/"summary.json").write_text(json.dumps({"gateway":{"states":{"unknown":1},"admitted_attempts":1}}))
            (phase/"cold-a.intent.json").write_text("{}")
            db_path=state/"authority/dispatch.sqlite3"
            with sqlite3.connect(db_path) as db:
                db.execute("CREATE TABLE attempt (id INTEGER PRIMARY KEY,status TEXT,request_digest TEXT)")
                db.execute("INSERT INTO attempt(status,request_digest) VALUES('unknown','original')")
            prior=db_path.read_bytes()
            chosen,remaining,proofs=exclude_admitted_pairs(tasks,order,[state])
            self.assertEqual(set(chosen),{"b","c","d"})
            self.assertEqual(remaining[0],("family","b","learn"))
            self.assertEqual(proofs[0]["unknown_digests"],["original"])
            self.assertEqual(db_path.read_bytes(),prior)
            changed={**tasks,"a":{"source":{"sha256":"changed"},"task":{"id":"a"}}}
            with self.assertRaisesRegex(ValueError,"identity"):
                exclude_admitted_pairs(changed,order,[state])

    def test_artifact_type_and_duplicate_key_rejected(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d)/"report.json"
            code = artifact_verifier({"count": 1})
            with patch("pathlib.Path.cwd",return_value=Path(d)):
                import subprocess, sys
                for text,status in (('{"count":1}',0),('{"count":true}',1),('{"count":1,"count":1}',1)):
                    path.write_text(text)
                    result=subprocess.run([sys.executable,"-c",code],cwd=d,capture_output=True)
                    self.assertEqual(result.returncode,status)


if __name__ == "__main__":
    unittest.main()
