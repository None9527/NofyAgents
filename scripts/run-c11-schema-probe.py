#!/usr/bin/env python3
"""Isolated Linux/glibc JSON Schema version A/B; no production dependency changes."""
import argparse
import json
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = """[package]
name = "c11-schema-probe"
version = "0.1.0"
edition = "2024"
[workspace]
[dependencies]
old = { package = "jsonschema", version = "=0.30.0", default-features = false }
new = { package = "jsonschema", version = "=0.58.6", default-features = false }
serde_json = "1"
libc = "0.2"
"""
SOURCE = r"""use serde_json::{Value, json};
use std::{fs, time::Instant};
fn heap() -> usize {
    unsafe { libc::mallinfo2().uordblks }
}
fn main() {
    let mode = std::env::args().nth(1).unwrap();
    let fixture = std::env::args().nth(2).unwrap();
    let mut schemas: Vec<Value> =
        serde_json::from_str(&fs::read_to_string(fixture).unwrap()).unwrap();
    for i in 0..80 {
        schemas.push(json!({"type":"object","properties":{"value":{"type":"integer","minimum":i},"nested":{"$ref":"#/$defs/node"}},"required":["value"],"additionalProperties":false,"$defs":{"node":{"type":"object","properties":{"child":{"$ref":"#/$defs/node"},"value":{"type":"string"}},"additionalProperties":false}}}));
    }
    let inputs = vec![
        json!(null),
        json!({}),
        json!({"value":0}),
        json!({"value":100}),
        json!({"value":"wrong"}),
        json!({"value":100,"nested":{"child":{"value":"x"}}}),
        json!({"value":100,"nested":{"child":{"value":4}}}),
        json!({"value":100,"extra":true}),
        json!({"dimensions":768,"purpose":"query"}),
        json!({"dimensions":0,"purpose":"document"}),
        json!({"dimensions":768,"purpose":"invalid"}),
        json!({"stream":true,"max_output_tokens":2048,"temperature":0.3}),
        json!({"stream":"yes","max_output_tokens":2048}),
        json!({"stream":true,"max_output_tokens":-1}),
    ];
    let initial = heap();
    let begin = Instant::now();
    let mut out = Vec::new();
    for schema in &schemas {
        let row = if mode == "old" {
            match old::validator_for(schema) {
                Ok(v) => {
                    json!({"ok":true,"valid":inputs.iter().map(|x|v.is_valid(x)).collect::<Vec<_>>()})
                }
                Err(_) => json!({"ok":false}),
            }
        } else {
            match new::validator_for(schema) {
                Ok(v) => {
                    json!({"ok":true,"valid":inputs.iter().map(|x|v.is_valid(x)).collect::<Vec<_>>()})
                }
                Err(_) => json!({"ok":false}),
            }
        };
        out.push(row);
    }
    println!(
        "{}",
        json!({"version":mode,"count":schemas.len(),"initial":initial,"heap_after":heap(),"elapsed_ms":begin.elapsed().as_secs_f64()*1000.,"results":out})
    );
}
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=3)
    args = parser.parse_args()
    output = args.output.resolve()
    if args.repeats <= 0:
        parser.error("--repeats must be positive")
    output.mkdir(parents=True, exist_ok=True)
    (output / "src").mkdir(exist_ok=True)
    (output / "Cargo.toml").write_text(MANIFEST)
    (output / "src/main.rs").write_text(SOURCE)
    fixture_paths = sorted((ROOT / "modules").rglob("*.schema.json"))
    fixture = [json.loads(path.read_text()) for path in fixture_paths]
    (output / "fixture.json").write_text(json.dumps(fixture))
    subprocess.run(["cargo", "build", "--release", "--offline"], cwd=output, check=True)
    binary = output / "target/release/c11-schema-probe"
    rows = []
    for index in range(args.repeats):
        arms = {}
        for mode in ("old", "new"):
            result = subprocess.run(
                [str(binary), mode, "fixture.json"], cwd=output,
                check=True, capture_output=True, text=True,
            )
            arms[mode] = json.loads(result.stdout)
        row = {
            "repeat": index + 1, "equivalent": arms["old"]["results"] == arms["new"]["results"],
            "old": {key: value for key, value in arms["old"].items() if key != "results"},
            "new": {key: value for key, value in arms["new"].items() if key != "results"},
            "mismatches": [i for i,(a,b) in enumerate(zip(arms["old"]["results"],arms["new"]["results"])) if a != b],
        }
        rows.append(row)
        (output / f"raw-{index+1}.json").write_text(json.dumps(arms, indent=2)+"\n")
    report = {"real_module_schemas": len(fixture), "synthetic_recursive_schemas": 80, "values_per_schema": 14, "rows": rows}
    (output / "report.json").write_text(json.dumps(report, indent=2)+"\n")
    print(json.dumps(report, indent=2))
    if not all(row["equivalent"] for row in rows):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
