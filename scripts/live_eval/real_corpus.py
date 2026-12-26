"""C4 real-source corpus with independent, offline preflight and native Eval verifiers.

Source revisions are immutable public reference commits, never the user's
working copy. Reference fixes and the oracle stay outside candidate workspaces.
The real operational fixture contains only numeric measurements of an isolated
offline Nofy run, not prompts or credentials.
"""
from __future__ import annotations

import argparse
import ast
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

AFLOW_BEFORE = "bba7fff33537cccb5e9de2d91b59211e423ed076"
AFLOW_FIXED = "df4586427ee9ee523791108fdc179a06774dc01c"
DGM_REV = "a565fd2d1dca504ef5104a7cc0f3bdc4ab9b4fd2"
AFLOW_FILES = ("LICENSE", "README.md", "scripts/operators.py", "scripts/formatter.py",
               "scripts/async_llm.py", "scripts/operator_an.py", "scripts/logs.py",
               "scripts/prompts/prompt.py", "scripts/utils/code.py", "scripts/utils/sanitize.py")
DGM_FILES = ("LICENSE", "README.md", "tools/edit.py", "tools/__init__.py", "tests/test_edit_tool.py")
DATASETS = ("DROP", "GSM8K", "HotpotQA", "HumanEval", "MATH", "MBPP")


def git_export(ref: Path, repo: str, revision: str, paths: tuple[str, ...]) -> dict[str, str]:
    base = (ref / repo).resolve(strict=True)
    if not base.is_relative_to(ref.resolve(strict=True)):
        raise ValueError("reference escaped declared root")
    actual = subprocess.check_output(["git", "-C", str(base), "rev-parse", revision + "^{commit}"], text=True).strip()
    if actual != revision:
        raise ValueError("reference revision not pinned")
    files = {}
    for path in paths:
        if path.startswith("/") or ".." in Path(path).parts or path.startswith(".git/"):
            raise ValueError("invalid fixture path")
        raw = subprocess.check_output(["git", "-C", str(base), "show", f"{actual}:{path}"])
        if len(raw) > 1_000_000:
            raise ValueError("oversized public source file")
        files[path] = raw.decode("utf-8")
    return files


def digest(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


# Only isolate third-party and provider dependencies. The actual operator,
# formatter and prompt methods from the candidate files execute. No expected
# implementation or patch text is provided in the model workspace.
AFLOW_ORACLE = r"""import ast, asyncio, pathlib, typing, re, abc
def classes(path, names, env):
    tree=ast.parse(pathlib.Path(path).read_text())
    selected=[n for n in tree.body if isinstance(n,ast.ClassDef) and n.name in names]
    assert set(n.name for n in selected)==set(names)
    exec(compile(ast.Module(body=selected,type_ignores=[]),path,'exec'),env)
class BaseModel:
    def __init__(self,**kwargs): self.__dict__.update(kwargs)
def field(**kwargs): return kwargs.get('default')
calls=[]
def sanitize(code,entrypoint=None):
    calls.append(entrypoint)
    return code if entrypoint is None or ('def '+entrypoint+'(') in code else ''
env=dict(vars(typing),BaseModel=BaseModel,Field=field,create_model=lambda *a,**k:None,
         re=re,sanitize=sanitize,ABC=abc.ABC,abstractmethod=abc.abstractmethod)
classes('scripts/formatter.py',('FormatError','BaseFormatter','XmlFormatter','CodeFormatter','TextFormatter'),env)
env.update(AsyncLLM=object,GenerateOp=object)
classes('scripts/operators.py',('Operator','CustomCodeGenerate'),env)
class Fake:
    def __init__(self): self.seen=[]
    async def call_with_format(self,prompt,formatter):
        self.seen.append((prompt,formatter))
        if isinstance(formatter,env['CodeFormatter']):
            name=formatter.function_name
            assert name is not None
            assert name in formatter.prepare_prompt(prompt)
            good=formatter.validate_response('def '+name+'():\n    return 7')
            assert good[0]
            assert not formatter.validate_response('def other():\n    return 6')[0]
            return good[1]
        return {'response':'plain'}
    async def __call__(self,prompt): return 'direct'
async def test():
    llm=Fake(); actor=env['CustomCodeGenerate'](llm)
    for name in ('compute_tax','longest_run','make_summary'):
        got=await actor('Find an answer',name,'Implement.')
        assert got['response'].startswith('def '+name+'(')
        assert calls[-2:]==[name,name]
    op=env['Operator'](llm,'base')
    assert await op._fill_node(object,'plain',mode='single_fill')=={'response':'plain'}
    assert await op._fill_node(object,'plain')=={'response':'direct'}
    raw=op._create_formatter(object,mode='code_fill')
    assert raw.function_name is None
# The stub coroutines complete without suspension; the native verifier has
# no socket privileges, and must not require an event-loop self-pipe.
coro=test()
try:
    coro.send(None)
except StopIteration:
    pass
else:
    coro.close()
    raise AssertionError("unexpected asynchronous I/O in offline verifier")
print('VERIFIED')
"""

# Native Eval intentionally mounts a read-only filesystem. Exercise actual
# range formatting against an existing real file; emulate only file writes
# and existence for a private sentinel via the standard Path adapter. No
# candidate method is replaced, and no sandbox grant is broadened.
DGM_ORACLE = r"""import pathlib, sys
sys.path.insert(0,str(pathlib.Path.cwd()))
from tools import edit
real=pathlib.Path.cwd()/'tests/test_edit_tool.py'
lines=real.read_text().expandtabs().split('\n')
actual=edit.tool_function('view',str(real),view_range=[2,4])
for index in range(2,5):
    assert f'{index:6}\t{lines[index-1]}' in actual
directory='/nofy-independent-verifier-memory'
filename=directory+'/sample.txt'
virtual={}
class MemoryPath(type(pathlib.Path())):
    def exists(self):
        if str(self) in (directory,filename): return str(self)==directory or str(self) in virtual
        return super().exists()
    def is_dir(self):
        if str(self) in (directory,filename): return str(self)==directory
        return super().is_dir()
    def is_file(self):
        if str(self) in (directory,filename): return str(self) in virtual
        return super().is_file()
    def read_text(self,*args,**kwargs):
        if str(self)==filename: return virtual[filename]
        return super().read_text(*args,**kwargs)
    def write_text(self,content,*args,**kwargs):
        if str(self)==filename:
            virtual[filename]=content
            return len(content)
        raise AssertionError('unexpected external write')
edit.Path=MemoryPath
file=MemoryPath(filename)
value='alpha\nbeta\ngamma\ndelta\nepsilon'
assert 'successfully' in edit.tool_function('create',str(file),file_text=value)
assert file.read_text()==value
assert 'already exists' in edit.tool_function('create',str(file),file_text='bad')
assert 'alpha' in edit.tool_function('view',str(file))
sub=edit.tool_function('view',str(file),view_range=[2,4])
assert 'beta' in sub and 'gamma' in sub and 'delta' in sub
assert 'alpha' not in sub and 'epsilon' not in sub
assert '2\tbeta' in sub and '4\tdelta' in sub
tail=edit.tool_function('view',str(file),view_range=[4,-1])
assert '4\tdelta' in tail and '5\tepsilon' in tail and 'gamma' not in tail
for invalid in ([0,2],[3,2],[1,99],[False,2],['1',2],[],[1,2,3]):
    assert edit.tool_function('view',str(file),view_range=invalid).startswith('Error'), invalid
assert edit.tool_function('view',directory,view_range=[1,2]).startswith('Error')
assert edit.tool_function('edit',str(file),file_text='bad',view_range=[1,1]).startswith('Error')
assert file.read_text()==value
assert 'overwritten' in edit.tool_function('edit',str(file),file_text='revised')
assert file.read_text()=='revised'
assert 'view_range' in edit.tool_info()['input_schema']['properties']
print('VERIFIED')
"""


def coding_case(cid, files, goal, verifier, writable, source):
    return {
        "id": cid, "tags": ["coding-real"], "input": goal,
        "workspace": {"files": files, "readonly_paths": sorted(set(files) - set(writable))},
        "assertions": {"expected_status": "completed"},
        "verifier": {"program": "python3", "args": ["-B", "-I", "-c", verifier],
                     "timeout_ms": 25000, "processes": "single"},
        "timeout_ms": 540000,
    }


def operator_inventory(files):
    result = {}
    for name in DATASETS:
        text = files[f"workspace/{name}/workflows/template/operator.py"]
        tree = ast.parse(text)
        classes = sorted(n.name for n in tree.body if isinstance(n, ast.ClassDef))
        result[name] = {"classes": classes, "count": len(classes),
                        "code_fill_sites": sum(isinstance(n, ast.keyword) and n.arg == "mode"
                                               and isinstance(n.value, ast.Constant) and n.value.value == "code_fill"
                                               for n in ast.walk(tree)),
                        "function_name_sites": sum(isinstance(n, ast.keyword) and n.arg == "function_name"
                                                   for n in ast.walk(tree))}
    return {"datasets": result, "total_classes": sum(row["count"] for row in result.values())}


def read_operational_profile(path: Path) -> list[dict]:
    rows = [json.loads(line) for line in path.read_text().splitlines() if line.startswith("{")]
    if len(rows) != 26 or [r["turn"] for r in rows] != list(range(26)):
        raise ValueError("not the pinned 26-turn isolated profile")
    # Allowlist deliberately avoids arbitrary log content, endpoints, tokens,
    # model text, and the fixture operator's machine path.
    return [{"turn": r["turn"], "stress": r["stress"], "status": r["status"], "timeout": r["timeout"],
             "wall_s": r["wall_s"], "physical": r["physical"], "usage": r["usage"],
             "events": r["events"], "ledger_used": r["ledger_used"],
             "wire_bytes": r["provider"][0]["bytes"], "checkpoint_io": r.get("checkpoint_io")}
            for r in rows]


def audit_truth(before, after):
    totals = {k: sum(r["ledger_used"][k] for r in after) for k in ("input_tokens", "output_tokens", "model_calls")}
    mismatches = []
    for a, b in zip(before, after):
        if any(a[k] != b[k] for k in ("physical", "usage", "ledger_used", "wire_bytes")):
            mismatches.append(a["turn"])
    sealed = after[-1]["checkpoint_io"]
    return {"completed": sum(r["status"] == "completed" and not r["timeout"] for r in after),
            "mismatched_turns": mismatches, "totals": totals,
            "final_wire_bytes": after[-1]["wire_bytes"], "final_root_bytes": sealed["segmented_root"]["bytes"],
            "final_segments": sealed["segment"]["rows"], "final_segment_bytes": sealed["segment"]["bytes"]}


def continuity_cases(baseline,segmented):
    before=read_operational_profile(baseline);after=read_operational_profile(segmented)
    files={"codec-only.json":json.dumps(before),"segmented.json":json.dumps(after)}
    truth=audit_truth(before,after)
    ordinary=[r for r in after if not r["stress"] and not r["timeout"]]
    old={r["turn"]:r for r in before}
    slow=[r["turn"] for r in ordinary if r["wall_s"]>old[r["turn"]]["wall_s"]]
    follow={"ordinary_count":len(ordinary),
            "ordinary_input_tokens":sum(r["ledger_used"]["input_tokens"] for r in ordinary),
            "ordinary_output_tokens":sum(r["ledger_used"]["output_tokens"] for r in ordinary),
            "slower_turns":slow,
            "all_turn_mismatches":truth["mismatched_turns"],
            "final_root_bytes":truth["final_root_bytes"]}
    return files,[
        {"id":"continuity-original-audit","prompt":"Read codec-only.json and segmented.json, which are actual isolated Nofy storage experiment records. Align all turns and reconcile physical, usage, ledger_used and wire_bytes. Return exactly a raw JSON object: completed (completed non-timeout segmented turns), mismatched_turns (sorted), totals (input_tokens,output_tokens,model_calls from segmented ledger_used), final_wire_bytes, final_root_bytes, final_segments, final_segment_bytes (from final segmented checkpoint_io).", "expected":truth},
        {"id":"continuity-steered-after-restart","prompt":"Revisit the same audit with a revised requirement: exclude stress turns and timeouts from segmented for ordinary workload totals. Compare ordinary wall_s to the matched codec-only turn; slower iff segmented strictly greater. Preserve the original all-turn ledger comparison and final root size from our previous task. Return exactly JSON keys ordinary_count, ordinary_input_tokens, ordinary_output_tokens, slower_turns (sorted turn ids), all_turn_mismatches, final_root_bytes. Use the original files and verify against evidence as necessary.", "expected":follow}]

def build(ref: Path, baseline: Path, segmented: Path):
    a = git_export(ref, "AFlow", AFLOW_BEFORE, AFLOW_FILES)
    d = git_export(ref, "dgm", DGM_REV, DGM_FILES)
    first = coding_case("c4-aflow-formatter-regression", a,
        "Investigate the real AFlow operator and formatter code. CustomCodeGenerate receives a requested Python entry point, but generated-code prompts and validation can ignore it. Fix the regression end-to-end so the provided function name reaches the formatter and sanitizer. Preserve ordinary text/XML/direct operator modes, default code formatting without a name, and error handling. Review the actual related modules, verify your repair, and report the change. Do not change unrelated files or public tests. The independent offline verifier supplies provider/dependency stubs; no network access or dependency installation is needed.",
        AFLOW_ORACLE, ("scripts/operators.py", "scripts/formatter.py", "scripts/async_llm.py"), AFLOW_BEFORE)
    second = coding_case("c4-dgm-editor-range", d,
        "Extend this real DGM editor contract: optional view_range=[first,last], one-based inclusive file lines, with last=-1 meaning through EOF. Display original line numbers; leave default whole-file view, directory listing, create and overwrite unchanged. Reject malformed ranges (including bool, nonintegers, reversed/out of bounds and range on non-view/directory) before any write. Update the advertised schema and usage description consistently. Verify without changing existing tests or unrelated files. The independent verifier exercises readonly files and isolated file-operation contracts; no network or package installation is needed.",
        DGM_ORACLE, ("tools/edit.py",), DGM_REV)
    invpaths = tuple(f"workspace/{n}/workflows/template/operator.py" for n in DATASETS) + ("LICENSE",)
    inv = git_export(ref, "AFlow", AFLOW_BEFORE, invpaths)
    from .autonomy import case
    third = case("c4-aflow-operator-inventory", "research-real",
        "Audit these actual AFlow dataset-specific operator templates for duplicated maintenance surfaces. For each of DROP, GSM8K, HotpotQA, HumanEval, MATH, MBPP, enumerate top-level class definitions (sorted names), count them, count literal keyword arguments mode='code_fill' anywhere in the Python AST and keyword arguments named function_name anywhere in the AST. Return datasets keyed by dataset (each value classes, count, code_fill_sites, function_name_sites) and total_classes across all six. Count definitions regardless of whether imported. The exact source files are the evidence.",
        operator_inventory(inv), inv, tuple(inv))
    arows = read_operational_profile(baseline)
    brows = read_operational_profile(segmented)
    ops = {"codec-only.json": json.dumps(arows, indent=2), "segmented.json": json.dumps(brows, indent=2)}
    fourth = case("c4-runtime-ledger-audit", "operations-real",
        "Reconcile actual isolated Nofy run telemetry across two implementations. Align turns by turn number, compare physical, usage, ledger_used and wire_bytes for every pair; report mismatched turn numbers sorted, completed non-timeout turns in segmented, totals of input_tokens, output_tokens, model_calls across segmented ledger_used; for final segmented turn report final_wire_bytes, final_root_bytes (segmented_root.bytes), final_segments (segment.rows) and final_segment_bytes (segment.bytes). Report the keys completed, mismatched_turns, totals, final_wire_bytes, final_root_bytes, final_segments, final_segment_bytes. Do not use timing as a correctness signal.",
        audit_truth(arows, brows), ops, tuple(ops))
    tasks = [first, second, third, fourth]
    provenance = {
        "aflow": {"before": AFLOW_BEFORE, "reference_fix": AFLOW_FIXED, "license": "MIT", "files": {p: digest(s) for p,s in a.items()}},
        "dgm": {"revision": DGM_REV, "license": "Apache-2.0", "files": {p: digest(s) for p,s in d.items()}, "task_kind": "new bounded feature on real source"},
        "operator_inventory": {"revision": AFLOW_BEFORE, "files": {p: digest(s) for p,s in inv.items()}},
        "operational": {"source": "actual isolated C2/C3 loopback measurements", "files": {p: digest(s) for p,s in ops.items()}}
    }
    return tasks, provenance


def run_oracle(files, code):
    with tempfile.TemporaryDirectory(prefix="nofy-real-oracle-") as path:
        root = Path(path)
        for name, text in files.items():
            target = root / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text, encoding="utf-8")
        return subprocess.run([sys.executable, "-B", "-I", "-c", code], cwd=root,
                              capture_output=True, text=True, timeout=30)


def preflight(ref, baseline, segmented):
    tasks, provenance = build(ref, baseline, segmented)
    assert run_oracle(tasks[0]["workspace"]["files"], AFLOW_ORACLE).returncode != 0
    fixed = git_export(ref, "AFlow", AFLOW_FIXED, AFLOW_FILES)
    success = run_oracle(fixed, AFLOW_ORACLE)
    if success.returncode:
        raise RuntimeError("known AFlow fix did not pass independent oracle: " + success.stderr[-1500:])
    assert run_oracle(tasks[1]["workspace"]["files"], DGM_ORACLE).returncode != 0
    print(json.dumps({"cases": [t["id"] for t in tasks], "aflow_parent_rejected": True,
                      "aflow_fixed_passed": True, "dgm_unimplemented_rejected": True,
                      "sources": provenance}, ensure_ascii=False))


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--ref", type=Path, required=True)
    p.add_argument("--baseline", type=Path, required=True)
    p.add_argument("--segmented", type=Path, required=True)
    a = p.parse_args()
    preflight(a.ref, a.baseline, a.segmented)
