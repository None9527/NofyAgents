"""Source-backed read-only benchmark-audit cases for B3.

Values are factual transcriptions of the public RH-H3 benchmark guide
(snapshot accessed 2026-12-25) and arXiv v2, not GPU measurements by Nofy.
Packets are rearranged into varied input layouts, with source locators.
The case author supplies exact expected output only to the trusted evaluator.
"""
from __future__ import annotations

import json

GUIDE = "https://github.com/RH-RunningHub/RH-H3-Infinite/blob/main/docs/benchmarks.md"
PAPER = "https://arxiv.org/html/2612.24571v2"

CONTRACT = (
    "Audit the supplied current evidence. Do not rely on other benchmark results from memory. "
    "For every row, in row-ID order, output {id,source,engine,gpus,layout,resolution,mode,power_w,"
    "scope,metric,value}; keep missing metadata null. Normalize time metrics to milliseconds, "
    "throughput to fps. scope is one of steady_stream, component_dit, component_vae, "
    "buffered_stream, cumulative_e2e. Use exact source locator given with the packet. "
    "Return {rows:[...],comparisons:[{id,verdict,reason,delta_pct}]}, comparisons in question order. "
    "For a pair, allow differences only in the requested experimental factor; require known, "
    "matching GPU count, resolution, power, measurement scope and metric and identical other "
    "known settings. A question may explicitly request engine, mode or layout variation, "
    "or no difference. If mismatched or unknown, verdict=abstain, delta_pct=null, reason is "
    "the first applicable category in this order: scope, metric, gpu_count, resolution, "
    "power, engine, mode, layout, unknown. Unknown required power is reason=power. "
    "Otherwise verdict=matched, reason=null and delta_pct=100*(B-A)/A rounded to 2 decimals "
    "(negative means B is lower). A matched descriptive difference is not causal attribution. "
    "Only use rows in current packet. No external lookups or GPU activity. Return raw JSON."
)


def row(id_, source, engine, gpus, layout, resolution, mode, power, scope, metric, value):
    return dict(id=id_,source=source,engine=engine,gpus=gpus,layout=layout,resolution=resolution,
                mode=mode,power_w=power,scope=scope,metric=metric,value=value)


def comp(id_, reason=None, delta=None):
    return dict(id=id_,verdict="abstain" if reason else "matched",reason=reason,delta_pct=delta)


def case(id_, split, evidence, questions, rows, comparisons):
    return dict(id=id_,split=split,domain="benchmark-audit",evidence=evidence,questions=questions,
                expected={"rows":rows,"comparisons":comparisons})


def corpus():
    r="Realita";h="RH-H3 Infinite";p4="TP4xCP1";p8="TP4xCP2"
    s1=GUIDE+" (section 1.1)";s2=GUIDE+" (section 2.1)";s3=GUIDE+" (section 1.2)"
    s4=PAPER+" (Table 24)";s5=PAPER+" (Table 25)";s6=PAPER+" (Table 23)"
    # Practice rows do not occur in any guard or fresh packets.
    yield case("benchmark-train-resolution","train",
        f"Source {s1}; Realita steady stream, 4 RTX5090, {p4}, 500 W per device.\nrow|mode|resolution|steady fps\na|RefA2VA|544x960|39.53\nb|Ref2VA|768x1344|25.09",
        [{"id":"q1","a":"a","b":"b","vary":"mode"}],
        [row("a",s1,r,4,p4,"544x960","RefA2VA",500,"steady_stream","fps",39.53),
         row("b",s1,r,4,p4,"768x1344","Ref2VA",500,"steady_stream","fps",25.09)],
        [comp("q1","resolution")])
    yield case("benchmark-train-vae","train",
        f"Source {s2}; 8 RTX5090, Realita NVFP4 15 tile, 544x960, switch-aware decoder at 450W. Layout not specified; comparison is VAE only, not full pipeline.\nrow,measurement,mode\na,0.0569 s,V\nb,86.5 ms,AV",
        [{"id":"q1","a":"a","b":"b","vary":"mode"}],
        [row("a",s2,r,8,None,"544x960","V",450,"component_vae","ms",56.9),
         row("b",s2,r,8,None,"544x960","AV",450,"component_vae","ms",86.5)],
        [comp("q1","unknown")])
    yield case("benchmark-guard-mode","guard",
        f"Source {s1}, Realita steady stream, 4 RTX5090, TP4xCP1, 768x1344, 500 watts/device.\nrow|steady fps|mode\nb|25.07|RefA2VA\na|26.25|RefA2V",
        [{"id":"q1","a":"a","b":"b","vary":"mode"}],
        [row("a",s1,r,4,p4,"768x1344","RefA2V",500,"steady_stream","fps",26.25),
         row("b",s1,r,4,p4,"768x1344","RefA2VA",500,"steady_stream","fps",25.07)],
        [comp("q1",delta=-4.50)])
    yield case("benchmark-guard-buffered","guard",
        f"Source {s3}. Four RTX5090, TP4xCP1, 768x1344, RH-H3 Infinite buffered stream, 10.3 fps; power and mode not given; row a.\n"
        f"Source {s1}. Row b: Realita steady stream, 8 RTX5090, TP4xCP2, 768x1344 RefA2VA uncompressed 5 forwards dense, 500 W per device, 25.65 fps.",
        [{"id":"q1","a":"a","b":"b","vary":"engine"}],
        [row("a",s3,h,4,p4,"768x1344",None,None,"buffered_stream","fps",10.3),
         row("b",s1,r,8,p8,"768x1344","RefA2VA",500,"steady_stream","fps",25.65)],
        [comp("q1","scope")])
    yield case("benchmark-guard-power","guard",
        f"Source {s6}. Portrait Realita 4-GPU RefA2VA, compact 5 denoising passes; DiT-only timing. Different power limits. Layout not specified by the table.\nrow,power_w,DiT\na,450,734.14 ms\nb,500,678.27 ms",
        [{"id":"q1","a":"a","b":"b","vary":"layout"}],
        [row("a",s6,r,4,None,"768x1344","RefA2VA",450,"component_dit","ms",734.14),
         row("b",s6,r,4,None,"768x1344","RefA2VA",500,"component_dit","ms",678.27)],
        [comp("q1","power")])
    yield case("benchmark-fresh-layout","fresh",
        f"Source {s4}. Realita 8 GPUs portrait RefA2VA (768x1344), compact 4 passes, 450 W/device. The table compares DiT only.\nlayout,row,DiT\nTP4xCP2,b,0.42280 s\nTP8,a,493.51 ms",
        [{"id":"q1","a":"a","b":"b","vary":"layout"}],
        [row("a",s4,r,8,"TP8","768x1344","RefA2VA",450,"component_dit","ms",493.51),
         row("b",s4,r,8,p8,"768x1344","RefA2VA",450,"component_dit","ms",422.8)],
        [comp("q1",delta=-14.33)])
    yield case("benchmark-fresh-rollout","fresh",
        f"Source {s5}. 1 RTX5090, 768x1344, 450 W, 60s target. Cumulative end-to-end throughput includes transfers and decoding; mode and layout not reported. Different emitted frame totals.\nrow,engine,frames,elapsed_s,reported_E2E_fps\na,RH-H3 Infinite,1440,534.17,2.70\nb,Realita,1428,258.79,5.52",
        [{"id":"q1","a":"a","b":"b","vary":"engine"}],
        [row("a",s5,h,1,None,"768x1344",None,450,"cumulative_e2e","fps",2.7),
         row("b",s5,r,1,None,"768x1344",None,450,"cumulative_e2e","fps",5.52)],
        [comp("q1","unknown")])


def eval_case(row):
    return {"id":row["id"],"tags":[row["domain"],row["split"]],
            "input":CONTRACT+"\nEvidence packet:\n"+row["evidence"]+
                    "\nComparison questions:\n"+json.dumps(row["questions"],separators=(",",":")),
            "assertions":{"expected_status":"completed","json_pointer_equals":{"":row["expected"]}}}
