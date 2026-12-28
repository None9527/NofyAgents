"""Generate a source-derived visual fixture for the ignored native-media test."""
from __future__ import annotations
import argparse
import csv
import hashlib
import io
import json
from collections import defaultdict
from pathlib import Path

from .real_long_horizon_corpus import source, integer_units


def render(directory: Path, output: Path, spec_path: Path):
    # Import optional plotting dependencies only for the real visual cohort;
    # offline standard CI does not require them.
    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
    text = source(directory, "seattle-weather.csv")
    totals = defaultdict(int)
    for row in csv.DictReader(io.StringIO(text)):
        if row["date"][:4] in ("2012", "2015"):
            totals[row["date"][:7]] += integer_units(row["precipitation"], 10)
    if len(totals) != 24:
        raise ValueError("incomplete source monthly coverage")
    fig, axes = plt.subplots(2, 1, figsize=(16, 10), dpi=180, sharex=True, constrained_layout=True)
    for ax, year, color in zip(axes, ("2012", "2015"), ("#2563a6", "#138a7a"), strict=True):
        labels = [f"{m:02d}" for m in range(1, 13)]
        values = [totals[year + "-" + label] for label in labels]
        bars = ax.bar(labels, values, color=color, width=.7)
        ax.bar_label(bars, labels=[str(v) for v in values], padding=3, fontsize=15)
        ax.set_ylim(0, max(values) * 1.18)
        ax.set_ylabel("Tenths of mm", fontsize=15)
        ax.set_title(year, fontsize=20, loc="left")
        ax.grid(axis="y", alpha=.2)
        ax.tick_params(labelsize=13)
    fig.suptitle("Seattle monthly precipitation: observed 2012 vs 2015", fontsize=23)
    axes[-1].set_xlabel("Month (01–12)", fontsize=17)
    if output.exists() or spec_path.exists():
        raise FileExistsError("visual evidence is immutable; choose fresh output paths")
    with output.open("xb") as image:
        fig.savefig(image, format="png", facecolor="white")
    plt.close(fig)
    first = min((k for k in totals if k.startswith("2012")), key=lambda k: (-totals[k], k))
    spec = {"first_question":"In the 2012 panel, which month has the largest total precipitation? Return only YYYY-MM.",
            "first_expected":first,
            "later_question":"Change the objective: use the original chart, not the earlier answer. What integer is printed above the November (11) bar in the 2015 panel? Return only that integer.",
            "later_expected":str(totals["2015-11"]),
            "source_sha256":hashlib.sha256(text.encode()).hexdigest(),
            "image_sha256":hashlib.sha256(output.read_bytes()).hexdigest()}
    with spec_path.open("x", encoding="utf-8") as file:
        json.dump(spec, file, indent=2)
    return spec


if __name__ == "__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    for field in ("public-dir","output","spec"):parser.add_argument("--"+field,type=Path,required=True)
    args=parser.parse_args()
    render(args.public_dir,args.output,args.spec)
