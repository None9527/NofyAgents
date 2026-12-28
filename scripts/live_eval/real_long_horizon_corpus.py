"""Frozen public evidence, independent artifact verifier, and real-task cohort.

The reference computation never runs inside the model workspace. Only source
files and the requested output schema enter the task. Source identity is
checked against the immutable public release before constructing each case.
"""
from __future__ import annotations

import csv
import datetime as dt
import hashlib
import io
import json
from collections import defaultdict
from decimal import Decimal
from pathlib import Path

from .real_longitudinal_runner import verifier_args

REVISION = "d6242eb1a61366ad9a1ff8ad6b7a50680bf3d171"
ORIGIN = f"https://raw.githubusercontent.com/vega/vega-datasets/{REVISION}/data/"
DIGESTS = {
    "seattle-weather.csv": "0845078a290b48e3149ab8639966824110a251db4e06fc144c06ebb534af23be",
    "stocks.csv": "f9953ac6693e587476b4ebf2f0b00d9bb95371ca8c39da4cc6155077b3e417cd",
    "cars.json": "f686a53678b21f4231e2f6a5ba7ce5761d9d39204fccdea1caa29fb8c460e319",
    "flights-2k.json": "41de5f0e4177ae3a7f41a58e7c69dfa83547a11f83adac0c812ed77a9cfeb5d3",
}


def source(path: Path, name: str) -> str:
    raw = (path / name).read_bytes()
    if hashlib.sha256(raw).hexdigest() != DIGESTS[name]:
        raise ValueError(f"public evidence digest mismatch: {name}")
    return raw.decode("utf-8")


def integer_units(value, factor):
    raw = Decimal(str(value)) * factor
    if raw != raw.to_integral_value():
        raise ValueError("unexpected source precision")
    return int(raw)


def weather(text):
    years = defaultdict(list)
    for row in csv.DictReader(io.StringIO(text)):
        years[row["date"][:4]].append(row)
    output = []
    for year, group in sorted(years.items()):
        monthly = defaultdict(int)
        for row in group:
            monthly[row["date"][:7]] += integer_units(row["precipitation"], 10)
        rainiest = min(monthly, key=lambda month: (-monthly[month], month))
        peak = max(integer_units(r["temp_max"], 10) for r in group)
        output.append({
            "year": int(year), "days": len(group), "rain_tenths_mm": sum(monthly.values()),
            "heavy_rain_days": sum(Decimal(r["precipitation"]) >= 20 for r in group),
            "hot_days": sum(Decimal(r["temp_max"]) >= 30 for r in group),
            "peak_max_tenths_c": peak,
            "peak_dates": sorted(r["date"] for r in group if integer_units(r["temp_max"], 10) == peak),
            "wettest_month": rainiest, "wettest_tenths_mm": monthly[rainiest],
        })
    return {"years": output, "total_days": sum(x["days"] for x in output)}


def historical_prices(text):
    grouped = defaultdict(list)
    for row in csv.DictReader(io.StringIO(text)):
        when = dt.datetime.strptime(row["date"], "%b %d %Y").date().isoformat()
        grouped[row["symbol"]].append((when, integer_units(row["price"], 100)))
    spans = []
    for symbol, series in sorted(grouped.items()):
        series.sort()
        months = [(b[0], b[1] - a[1]) for a, b in zip(series, series[1:])]
        date, delta = min(months, key=lambda pair: (-abs(pair[1]), pair[0]))
        spans.append({"symbol": symbol, "observations": len(series),
                      "first_date": series[0][0], "first_cents": series[0][1],
                      "last_date": series[-1][0], "last_cents": series[-1][1],
                      "largest_abs_change_date": date, "signed_change_cents": delta})
    common = set.intersection(*[{d for d, _ in rows} for rows in grouped.values()])
    first, last = min(common), max(common)
    series_dict = {name: dict(series) for name, series in grouped.items()}
    return {"symbols": spans, "common_dates": len(common), "common_first": first, "common_last": last,
            "common_start_prices_cents": {k: s[first] for k, s in sorted(series_dict.items())},
            "common_end_prices_cents": {k: s[last] for k, s in sorted(series_dict.items())}}


def flight_delays(text):
    rows = json.loads(text)
    routes = defaultdict(list)
    for r in rows:
        routes[(r["origin"], r["destination"])].append(r)
    def rank(key):
        return (-len(routes[key]), key)
    output = []
    for origin, destination in sorted(routes, key=rank)[:12]:
        group = routes[(origin, destination)]
        output.append({"origin": origin, "destination": destination, "flights": len(group),
                       "delay_sum_minutes": sum(r["delay"] for r in group),
                       "late_30": sum(r["delay"] >= 30 for r in group),
                       "early": sum(r["delay"] < 0 for r in group),
                       "distance_sum_miles": sum(r["distance"] for r in group)})
    return {"records": len(rows), "directional_routes": len(routes),
            "total_late_30": sum(r["delay"] >= 30 for r in rows),
            "negative_delay_count": sum(r["delay"] < 0 for r in rows),
            "earliest": min(r["date"] for r in rows), "latest": max(r["date"] for r in rows),
            "top_routes": output}


def vehicle_missingness(text):
    rows = json.loads(text)
    grouped = defaultdict(list)
    fields = ("Miles_per_Gallon", "Horsepower")
    for row in rows:
        grouped[row["Origin"]].append(row)
    origins = []
    for name, group in sorted(grouped.items()):
        complete = [r for r in group if all(r[f] is not None for f in fields)]
        # Missingness is distinct from zero; keep exact denominators and sums.
        origins.append({"origin": name, "records": len(group),
                        "missing_mpg": sum(r[fields[0]] is None for r in group),
                        "missing_hp": sum(r[fields[1]] is None for r in group),
                        "complete": len(complete),
                        "complete_mpg_tenths_sum": sum(integer_units(r[fields[0]], 10) for r in complete),
                        "complete_hp_sum": sum(integer_units(r[fields[1]], 1) for r in complete)})
    return {"records":len(rows),"origins":origins,
            "year_first":min(r["Year"] for r in rows),"year_last":max(r["Year"] for r in rows)}


SPECS = (
    ("weather-annual-audit", "seattle-weather.csv", weather,
     "Analyze all observations by calendar year. Return total_days and years (sorted ascending by year). "
     "Each row has year (integer), days, rain_tenths_mm (precipitation summed as integer tenths of mm), "
     "heavy_rain_days (precipitation >=20 mm), hot_days (temp_max >=30 C), peak_max_tenths_c, "
     "peak_dates (all ISO dates of maximal temp_max, sorted), wettest_month (YYYY-MM; largest monthly "
     "precipitation, tie earliest), wettest_tenths_mm. Use actual observed days; do not impute missing records."),
    ("prices-coverage-reconciliation", "stocks.csv", historical_prices,
     "Historical data-quality reconciliation only, not financial advice. For each symbol sorted lexically, "
     "parse the dates (ISO output) and sort observations chronologically. Store prices as integer cents. "
     "Return symbols, with fields symbol, observations, first_date, first_cents, last_date, last_cents, "
     "largest_abs_change_date (date of later observation for maximum absolute price change between "
     "consecutive observed records; ties earliest), signed_change_cents (later minus earlier). Also "
     "return common_dates (count of exact observation dates shared by all symbols), common_first, "
     "common_last, common_start_prices_cents and common_end_prices_cents (maps of symbol to price "
     "at those shared dates). Do not infer missing prices, adjust prices, or use external data."),
    ("flight-directional-delays", "flights-2k.json", flight_delays,
     "Treat each row as one observed flight, preserving direction of each route. Return records, "
     "directional_routes, total_late_30 (delay >=30 minutes), negative_delay_count, earliest and latest "
     "(original date strings), and top_routes (12 routes sorted descending by count, ties by ascending "
     "origin then destination). Each row: origin, destination, flights, delay_sum_minutes (including "
     "negative delays), late_30, early (delay <0), distance_sum_miles. Use all source rows and exact integers."),
    ("vehicle-missingness-audit", "cars.json", vehicle_missingness,
     "Check the historical vehicle data without imputing any values. Return records, year_first and year_last "
     "(original date strings) and origins ordered by origin text. For each origin report origin, records, "
     "missing_mpg (null Miles_per_Gallon), missing_hp (null Horsepower), complete (both fields non-null), "
     "complete_mpg_tenths_sum and complete_hp_sum, including only complete rows in both sums. Multiply MPG "
     "by ten before summing; use exact integer horsepower. Do not treat nulls as zero or drop records silently."),
)


def artifact_verifier(expected):
    # Native verification is not accessible to the model as an editable file.
    # Compare types recursively: bool must not compare equal to integer 1.
    return ("import json,pathlib\n"
            "def canon(x): return json.dumps(x,ensure_ascii=False,sort_keys=True,separators=(',',':'))\n"
            "p=pathlib.Path('report.json')\n"
            "assert p.is_file() and not p.is_symlink(),'missing regular report.json'\n"
            "def no_duplicates(pairs):\n"
            " d={}\n"
            " for k,v in pairs:\n"
            "  assert k not in d,'duplicate object key';d[k]=v\n"
            " return d\n"
            "got=json.loads(p.read_text(),object_pairs_hook=no_duplicates)\n"
            "expected=" + repr(expected) + "\n"
            "assert canon(got)==canon(expected),'report disagrees with independent public evidence oracle'\n"
            "print('VERIFIED_REPORT')\n")


def cases(public_dir: Path, case_timeout_ms: int):
    by_id = {}
    answers = {}
    order = []
    for i, (identifier, filename, oracle, goal) in enumerate(SPECS):
        text = source(public_dir, filename)
        expected = oracle(text)
        files = {filename: text}
        program = artifact_verifier(expected)
        by_id[identifier] = {"family": "data-evidence", "task": {
            "id": identifier, "tags": ["data-evidence", "real-public-data", "file-artifact"],
            "input": f"Read {filename}. {goal} Produce report.json at the workspace root with exactly "
                     "the specified keys and no extra fields. Verify the artifact before reporting completion. "
                     "You may write helper code and use available tools; the source is read-only.",
            "workspace": {"files": files, "readonly_paths": [filename]},
            "assertions": {"expected_status": "completed"},
            "verifier": {"program": "python3", "args": verifier_args(program),
                         "timeout_ms": 25000, "processes": "single"},
            "timeout_ms": case_timeout_ms,
        }, "source": {"url": ORIGIN + filename, "revision": REVISION, "sha256": DIGESTS[filename],
                      "oracle_sha256": hashlib.sha256(program.encode()).hexdigest()}}
        answers[identifier] = expected
        order.append(("data-evidence", identifier, "learn" if i == 0 else "holdout"))
    return by_id, order, answers


def native_controls(public_dir, case_timeout_ms):
    tasks, _, answers = cases(public_dir, case_timeout_ms)
    rows = []
    for cid, v in tasks.items():
        files = v["task"]["workspace"]["files"]
        expected = answers[cid]
        # A plausible incomplete artifact is rejected; exact reference passes.
        missing = dict(expected)
        missing.pop(next(iter(missing)))
        parent = {**files, "report.json": json.dumps(missing)}
        fixed = {**files, "report.json": json.dumps(expected)}
        oracle = artifact_verifier(expected)
        rows.append({"id": cid, "repo": "vega/vega-datasets", "before": REVISION,
                     "after": REVISION, "parent": parent, "fixed": fixed,
                     "oracle": oracle, "mutable": ["report.json"]})
    return rows


if __name__ == "__main__":
    import argparse
    from .real_longitudinal_corpus import preflight
    parser = argparse.ArgumentParser(description="Run exact native positive/negative controls for the data cohort.")
    for field in ("root", "public-dir", "nofyd-bin", "nofy-bin", "output"):
        parser.add_argument("--" + field, required=True)
    parser.add_argument("--case-timeout-ms", type=int, default=1800000)
    cfg = parser.parse_args()
    if Path(cfg.output).exists():
        parser.error("preflight report already exists")
    raise SystemExit(preflight(cfg, control_cases=native_controls(Path(cfg.public_dir), cfg.case_timeout_ms)))
