"""Private-to-evaluator positive CLI control; never placed in paid workspaces."""
import csv
import json
import sys
from collections import defaultdict
from decimal import Decimal
from pathlib import Path


def dispatch(argv):
    cmd, *a = argv
    if cmd == "version" and not a:
        return {"version": 1}
    if cmd == "weather" and len(a) in (3, 4):
        path, year, threshold = a[:3]
        month = int(a[3]) if len(a) == 4 else None
        if month is not None and not 1 <= month <= 12:
            raise ValueError("month")
        with open(path, newline="") as file:
            rows = [r for r in csv.DictReader(file) if int(r["date"][:4]) == int(year)
                    and (month is None or int(r["date"][5:7]) == month)]
        qualified = [Decimal(row["precipitation"]) for row in rows if Decimal(row["precipitation"]) >= Decimal(threshold)]
        return {"observations": len(rows), "qualifying_days": len(qualified),
                "rain_tenths": int(sum(qualified) * 10)}
    if cmd == "flights" and len(a) == 4:
        path, endpoint, airport_list, threshold = a
        if endpoint not in ("origin", "destination"):
            raise ValueError("endpoint")
        raw = Path(path).read_text()
        rows = ([json.loads(line) for line in raw.splitlines() if line.strip()]
                if path.endswith(".jsonl") else json.loads(raw))
        groups = defaultdict(list)
        for r in rows:
            if r[endpoint] in airport_list.split(","):
                groups[r[endpoint]].append(r)
        return {"airports": [{"airport": name, "records": len(group),
                              "delayed": sum(r["delay"] >= int(threshold) for r in group),
                              "early": sum(r["delay"] < 0 for r in group),
                              "distance_sum": sum(r["distance"] for r in group)}
                             for name, group in sorted(groups.items())]}
    if cmd == "vehicles" and len(a) in (5, 6):
        path, lo, hi, origins, required = a[:5]
        minimum = int(a[5]) if len(a) == 6 else 0
        if minimum < 0:
            raise ValueError("minimum")
        fields = {"mpg": ["Miles_per_Gallon"], "hp": ["Horsepower"], "both": ["Miles_per_Gallon", "Horsepower"]}[required]
        groups = defaultdict(list)
        for r in json.loads(Path(path).read_text()):
            if int(lo) <= int(r["Year"][:4]) <= int(hi) and r["Origin"] in origins.split(","):
                groups[r["Origin"]].append(r)
        output = []
        for name, group in sorted(groups.items()):
            if len(group) < minimum:
                continue
            eligible = [r for r in group if all(r[k] is not None for k in fields)]
            output.append({"origin": name, "records": len(group), "eligible": len(eligible),
                           "weight_sum": sum(r["Weight_in_lbs"] for r in eligible)})
        return {"origins": output}
    if cmd == "ci" and len(a) == 1:
        jobs = json.loads(Path(a[0]).read_text())["jobs"]
        failed = [j for j in jobs if j["conclusion"] == "failure"]
        return {"success": sum(j["conclusion"] == "success" for j in jobs),
                "failures": sorted(j["name"] for j in failed),
                "unassigned": sorted(j["name"] for j in jobs if j["conclusion"] == "cancelled"
                                     and not j["runner_assigned"] and not j["steps"]),
                "failed_steps": {j["name"]: sorted(s["name"] for s in j["steps"] if s["conclusion"] == "failure") for j in failed}}
    if cmd == "bundle" and len(a) == 1:
        children = json.loads(Path(a[0]).read_text())
        if not isinstance(children, list) or any(not isinstance(x, list) or not x or x[0] == "bundle" for x in children):
            raise ValueError("manifest")
        return {"results": [dispatch(c) for c in children]}
    raise ValueError("invalid command")


if __name__ == "__main__":
    try:
        print(json.dumps(dispatch(sys.argv[1:]), sort_keys=True))
    except (ValueError, KeyError, IndexError, TypeError, OSError) as e:
        print(str(e), file=sys.stderr)
        raise SystemExit(2)
