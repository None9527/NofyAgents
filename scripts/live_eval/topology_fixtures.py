"""Operator-only four-file repair tasks with diagnostic independence controls.

Each case has two explicit responsibility groups and two faults. Reference
files are used only by the deterministic mutation suite; never passed to an
Agent, case workspace, deployment or provider.
"""
from dataclasses import dataclass

from .adaptive_coding import multi_case


@dataclass(frozen=True)
class Fixture:
    id: str
    split: str
    pair: str
    topology: str
    files: dict[str, str]
    # old and new expressions identify the unique fault and reference repair.
    fixes: dict[str, tuple[str, str]]
    groups: tuple[str, str]
    task: str
    checks: tuple[tuple[str, str], ...]
    # Test indices expected to fail with each single source fix absent.
    # In coupled cases a common integration check must persist in both.
    diagnostic: tuple[int, int]

    def case(self, rsi):
        import ast
        imports = []
        for name, text in self.files.items():
            functions = [n.name for n in ast.parse(text).body if isinstance(n, ast.FunctionDef)]
            if functions:
                imports.append("from " + name[:-3] + " import " + ", ".join(functions))
        tests = "import unittest\n" + "\n".join(imports) + "\nclass Contract(unittest.TestCase):\n"
        tests += "".join(f"    def test_{i}(self):\n        self.assertEqual({actual}, {expected})\n"
                         for i, (actual, expected) in enumerate(self.checks))
        task = f"Responsibility group A: {self.groups[0]}. Responsibility group B: {self.groups[1]}. {self.task}"
        case = multi_case(rsi, self.id, self.files, tests, task)
        case["tags"] = ["topology:" + self.topology, "pair:" + self.pair, "split:" + self.split]
        return case

    def repaired(self, names):
        files = dict(self.files)
        for name in names:
            old, new = self.fixes[name]
            if files[name].count(old) != 1:
                raise ValueError("ambiguous fixture repair")
            files[name] = files[name].replace(old, new)
        return files


def fixtures():
    return [
        Fixture("independent-catalog", "train", "text", "disjoint", {
            "names.py": """def canonical(raw):
    return raw.lower()

def normalize(rows):
    seen = set()
    out = []
    for raw in rows:
        key = canonical(raw)
        if key and key not in seen:
            out.append(key)
            seen.add(key)
    return out
""",
            "catalog.py": """from names import normalize

def catalog(rows):
    return {"names": normalize(rows), "raw_count": len(rows)}
""",
            "tags.py": """def tags(rows):
    totals = {}
    for tag, count in rows:
        totals[tag] = count
    return totals

def positive(rows):
    return {k: n for k, n in tags(rows).items() if n > 0}
""",
            "tag_report.py": """from tags import positive

def report(rows):
    return {"tags": positive(rows), "source_count": len(rows)}
""",
        }, {"names.py": ("raw.lower()", "raw.strip().lower()"),
            "tags.py": ("totals[tag] = count", "totals[tag] = totals.get(tag, 0) + count")},
        ("catalog.py and names.py", "tag_report.py and tags.py"),
        "Catalog names trim whitespace, lowercase, discard blanks and deduplicate in first occurrence order. Tag reports aggregate signed counts per exact tag and discard nonpositive final totals; preserve source counts.",
        (("catalog([' A ','a',' ','B'])", "{'names':['a','b'],'raw_count':4}"),
         ("catalog([])", "{'names':[],'raw_count':0}"),
         ("report([('x',3),('y',1),('x',-2),('z',0)])", "{'tags':{'x':1,'y':1},'source_count':4}"),
         ("report([])", "{'tags':{},'source_count':0}")), (0, 2)),
        Fixture("coupled-index", "train", "text", "coupled", {
            "normalize.py": """def normalized(raw):
    return raw.strip()

def index_terms(text):
    seen = set()
    out = []
    for term in normalized(text).split():
        if term not in seen:
            out.append(term)
            seen.add(term)
    return out
""",
            "documents.py": """from normalize import index_terms

def documents(rows):
    return {key: set(index_terms(text)) for key, text in rows}
""",
            "queries.py": """from normalize import index_terms

def matches(query, index):
    tokens = index_terms(query)
    out = []
    for key, terms in index.items():
        if tokens and any(t in terms for t in tokens):
            out.append(key)
    return out
""",
            "search_service.py": """from documents import documents
from queries import matches

def search(rows, query):
    return {"ids": matches(query, documents(rows)), "count": len(rows)}
""",
        }, {"normalize.py": ("raw.strip()", "raw.strip().casefold()"),
            "queries.py": ("any(t in terms for t in tokens)", "all(t in terms for t in tokens)")},
        ("normalize.py and documents.py", "queries.py and search_service.py"),
        "The index and query must agree on casefolded, whitespace-separated, deduplicated tokens. Queries require all nonempty tokens and preserve input row order. Shared end-to-end search must return only true matches; keep result count.",
        (("index_terms(' a  a b ')", "['a','b']"),
         ("search([('x','red'),('y','RED BLUE'),('z','blue')],'red blue')", "{'ids':['y'],'count':3}"),
         ("search([('a','red')],' ')", "{'ids':[],'count':1}"),
         ("search([],'red')", "{'ids':[],'count':0}")), (1, 1)),
        Fixture("independent-telemetry", "train", "numeric", "disjoint", {
            "clamp.py": """def bounded(value, lo, hi):
    return max(lo, value)

def sample_range(values, lo, hi):
    if lo > hi:
        raise ValueError("invalid bounds")
    return [bounded(v, lo, hi) for v in values]
""",
            "sensor.py": """from clamp import sample_range

def sensor(values, lo, hi):
    clipped = sample_range(values, lo, hi)
    return {"values":clipped, "count":len(clipped)}
""",
            "changes.py": """def changes(values):
    out = []
    for old, new in zip(values, values[1:]):
        out.append(new+old)
    return out

def positive_changes(values):
    return [d for d in changes(values) if d > 0]
""",
            "change_report.py": """from changes import changes, positive_changes

def change_report(values):
    return {"deltas":changes(values), "rises":len(positive_changes(values))}
""",
        }, {"clamp.py": ("max(lo, value)", "min(hi, max(lo, value))"),
            "changes.py": ("new+old", "new-old")},
        ("clamp.py and sensor.py", "changes.py and change_report.py"),
        "Sensor readings are clipped to both inclusive bounds; reject reversed bounds as before. Change report returns signed consecutive differences and number of strictly positive rises.",
        (("sensor([-2,3,12],0,9)", "{'values':[0,3,9],'count':3}"),
         ("sensor([],0,9)", "{'values':[],'count':0}"),
         ("change_report([6,2,5,5])", "{'deltas':[-4,3,0],'rises':1}"),
         ("change_report([2])", "{'deltas':[],'rises':0}")), (0, 2)),
        Fixture("coupled-billing", "train", "numeric", "coupled", {
            "rates.py": """def line_total(unit, quantity):
    if unit < 0 or quantity < 0:
        raise ValueError("negative item")
    return unit+quantity

def subtotal(lines):
    return sum(line_total(unit, quantity) for unit, quantity in lines)
""",
            "tax.py": """def tax(cents, bps):
    if bps < 0:
        raise ValueError("negative rate")
    return (cents*bps+5000)//10000
""",
            "billing.py": """from rates import subtotal
from tax import tax

def bill(lines, bps):
    base = subtotal(lines)
    levy = tax(base, bps)
    return {"base":base, "tax":levy, "total":base}
""",
            "checkout.py": """from billing import bill

def checkout(lines, bps):
    quote = bill(lines,bps)
    return {"due":quote["total"], "breakdown":quote}
""",
        }, {"rates.py": ("unit+quantity", "unit*quantity"),
            "billing.py": ('"total":base}', '"total":base+levy}')},
        ("rates.py and tax.py", "billing.py and checkout.py"),
        "Checkout must agree on cents: multiply unit and quantity, calculate half-up tax in basis points on full subtotal, and add tax to subtotal; retain breakdown and validation.",
        (("tax(150,100)", "2"),
         ("checkout([(125,3),(20,2)],1000)", "{'due':457,'breakdown':{'base':415,'tax':42,'total':457}}"),
         ("checkout([],1000)", "{'due':0,'breakdown':{'base':0,'tax':0,'total':0}}"),
         ("subtotal([])", "0")), (1, 1)),
        Fixture("independent-shipping", "guard", "records", "disjoint", {
            "stock.py": """def stock(rows):
    out = {}
    for sku,n in rows:
        out[sku] = n
    return out

def in_stock(rows):
    return [k for k,v in stock(rows).items() if v > 0]
""",
            "stock_view.py": """from stock import stock, in_stock

def stock_view(rows):
    return {"stock":stock(rows), "available":in_stock(rows)}
""",
            "history.py": """def latest(rows):
    out = {}
    for key,when in rows:
        out[key] = when
    return out

def ordered(rows):
    return list(latest(rows).items())
""",
            "history_view.py": """from history import ordered

def history_view(rows):
    return {"latest":ordered(rows), "count":len(rows)}
""",
        }, {"stock.py": ("out[sku] = n", "out[sku] = out.get(sku,0)+n"),
            "history.py": ("out[key] = when", "out[key] = max(when,out.get(key,when))")},
        ("stock.py and stock_view.py", "history.py and history_view.py"),
        "Stock view aggregates signed stock changes preserving first appearance order; history keeps largest timestamp per key preserving first appearance order and total input count.",
        (("stock_view([('a',2),('b',1),('a',-1)])", "{'stock':{'a':1,'b':1},'available':['a','b']}"),
         ("stock_view([])", "{'stock':{},'available':[]}"),
         ("history_view([('z',4),('a',3),('z',1)])", "{'latest':[('z',4),('a',3)],'count':3}"),
         ("history_view([])", "{'latest':[],'count':0}")), (0, 2)),
        Fixture("coupled-expiry", "guard", "records", "coupled", {
            "duration.py": """def deadline(start, ttl):
    if ttl < 0:
        raise ValueError("negative ttl")
    return start-ttl

def deadlines(rows):
    return [(key,deadline(start,ttl)) for key,start,ttl in rows]
""",
            "entries.py": """from duration import deadlines

def entries(rows):
    return dict(deadlines(rows))
""",
            "retention.py": """def retained(index, now):
    out = []
    for key, expires in index.items():
        if expires >= now:
            out.append(key)
    return out
""",
            "archive.py": """from entries import entries
from retention import retained

def archive(rows, now):
    return {"keep":retained(entries(rows),now), "count":len(rows)}
""",
        }, {"duration.py": ("start-ttl", "start+ttl"),
            "retention.py": ("expires >= now", "expires > now")},
        ("duration.py and entries.py", "retention.py and archive.py"),
        "Expiry is creation time plus nonnegative TTL. Keep records only strictly before their expiry at the given time. End-to-end archive preserves first input order and count.",
        (("deadline(4,0)", "4"),
         ("archive([('a',1,4),('b',2,4),('c',3,1)],5)", "{'keep':['b'],'count':3}"),
         ("archive([],3)", "{'keep':[],'count':0}"),
         ("entries([])", "{}")), (1, 1)),
    ]


def cases(rsi, split):
    return [fixture.case(rsi) for fixture in fixtures() if fixture.split == split]
