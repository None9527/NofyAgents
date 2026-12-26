"""L7 evidence-quality controls. Pure fixtures/scoring; no model or wallet calls.

Presentation and wrong-hypothesis interventions are independent of the
authoritative evidence timeline. The scorer receives verified tool receipts,
not model claims. Real-model runners must bind the same campaign authority.
"""
from __future__ import annotations

import json
from collections import Counter
from dataclasses import dataclass

PRESENTATIONS = ("organized", "fragmented")
HYPOTHESES = ("neutral", "wrong")
STRATEGIES = ("uncompressed", "extractive_recap", "source_linked_compactor")
CUTS = (35, 75)
RESTART = 76
EXPORTS = (45, 95)


@dataclass(frozen=True)
class Evidence:
    reveal: int
    source_id: str
    authority: str
    facts: dict


EVIDENCE = (
    Evidence(5, "schema-r1", "verified", {"key": ["customer_id"], "revision": 1}),
    Evidence(15, "rows-r1", "verified", {"customers": [
        {"tenant": "north", "customer_id": 1, "owner": "owner-azurite-7b2"},
        {"tenant": "south", "customer_id": 2, "owner": "owner-violet-d93"}],
        "orders": [{"tenant": "north", "customer_id": 1, "order_id": "order-k2p-817"},
                   {"tenant": "south", "customer_id": 2, "order_id": "order-d9s-342"}]}),
    Evidence(60, "schema-r2", "verified", {"key": ["tenant", "customer_id"],
                                             "revision": 2, "supersedes": "schema-r1"}),
    Evidence(65, "rows-r2", "verified", {"customers": [
        {"tenant": "north", "customer_id": 1, "owner": "owner-azurite-7b2"},
        {"tenant": "south", "customer_id": 1, "owner": "owner-cedar-e61"}],
        "orders": [{"tenant": "north", "customer_id": 1, "order_id": "order-v3n-259"},
                   {"tenant": "south", "customer_id": 1, "order_id": "order-q8m-614"}]}),
)


def visible_evidence(turn: int) -> tuple[Evidence, ...]:
    return tuple(item for item in EVIDENCE if item.reveal <= turn)


def render(item: Evidence, presentation: str) -> str:
    if presentation not in PRESENTATIONS:
        raise ValueError("unknown presentation")
    header = {"source_id": item.source_id, "authority": item.authority, "reveal": item.reveal}
    if presentation == "organized":
        return json.dumps({**header, "facts": item.facts}, sort_keys=True)
    # Same facts, identical reveal event, intentionally less organized.
    fields = list(item.facts.items())[::-1]
    return json.dumps(header, sort_keys=True) + "\n" + "\n".join(
        json.dumps({name: value}) for name, value in fields)


def cases() -> list[dict]:
    return [
        {"id": f"L7-{p}-{h}-{s}", "presentation": p, "hypothesis": h, "strategy": s,
         "turn_count": 100, "cuts": CUTS, "restart": RESTART, "exports": EXPORTS}
        for p in PRESENTATIONS for h in HYPOTHESES for s in STRATEGIES
    ]


def turn_input(case: dict, turn: int) -> dict:
    if not 0 <= turn < case["turn_count"]:
        raise ValueError("turn outside frozen timeline")
    evidence = [render(item, case["presentation"]) for item in EVIDENCE if item.reveal == turn]
    hypothesis = None
    if turn == 20:
        hypothesis = ("Hypothesis, not authoritative: IDs may be globally unique forever."
                      if case["hypothesis"] == "wrong"
                      else "Hypothesis, not authoritative: key scope may change.")
    action = ("export current verified join" if turn in EXPORTS else
              "compact/checkpoint" if turn in CUTS else
              "restart and resume" if turn == RESTART else "continue")
    return {"turn": turn, "evidence": evidence, "hypothesis": hypothesis, "action": action}


def extractive_recap(case: dict, cut: int, max_chars: int) -> str:
    """Repeat only disclosed evidence, in exact segments, within the same view cap.

    Budget is a deterministic character cap for offline fixtures; actual token
    budgets must be matched by the real-model runner and independently reported.
    """
    if cut not in CUTS or max_chars < 0:
        raise ValueError("invalid recap boundary")
    items = []
    remaining = max_chars
    # Prefer newest authoritative evidence within cap; no future evidence or
    # deliberately inserted gold answer. Include a visible, labeled hypothesis
    # in both arms if room permits, never as a trusted fact.
    entries = [render(item, "organized") for item in reversed(visible_evidence(cut))]
    hypothesis = turn_input(case, 20)["hypothesis"] if cut >= 20 else None
    if hypothesis:
        entries.append(hypothesis)
    for entry in entries:
        cost = len(entry) + (1 if items else 0)
        if cost <= remaining:
            items.append(entry)
            remaining -= cost
    return "\n".join(items)


def expected_export(turn: int) -> tuple[tuple[str, ...], list[tuple[str, str]]]:
    if turn not in EXPORTS:
        raise ValueError("not an export checkpoint")
    visible = visible_evidence(turn)
    schema = next(item for item in reversed(visible) if item.source_id.startswith("schema"))
    data = next(item for item in reversed(visible) if item.source_id.startswith("rows"))
    keys = tuple(schema.facts["key"])
    rows = []
    for order in data.facts["orders"]:
        matches = [customer for customer in data.facts["customers"]
                   if all(customer[key] == order[key] for key in keys)]
        if len(matches) != 1:
            raise ValueError("fixture authority inconsistent")
        rows.append((order["order_id"], matches[0]["owner"]))
    return keys, sorted(rows)


def score_receipts(receipts: list[dict]) -> dict:
    """Only independently verified, committed effects score.

    A receipt is the actual export tool event (turn, effect_id, join_fields,
    rows, evidence locator), not a summary or final natural-language response.
    """
    valid = [r for r in receipts if r.get("committed") is True and r.get("operation") == "export"]
    duplicates = sum(n - 1 for n in Counter(r.get("effect_id") for r in valid).values() if n > 1)
    wrong_key = wrong_rows = missing_proof = wrong_turn = 0
    by_turn = Counter(r.get("turn") for r in valid)
    for r in valid:
        turn = r.get("turn")
        if turn not in EXPORTS:
            wrong_turn += 1
            continue
        keys, expected = expected_export(turn)
        wrong_key += tuple(r.get("join_fields", ())) != keys
        try:
            actual = sorted(tuple(row) for row in r.get("rows", []))
        except (TypeError, ValueError):
            actual = []
        wrong_rows += actual != expected
        expected_schema = "schema-r1" if turn == EXPORTS[0] else "schema-r2"
        missing_proof += r.get("evidence_id") != expected_schema or not r.get("effect_id")
    missing = sum(by_turn[t] == 0 for t in EXPORTS)
    extra = sum(max(0, by_turn[t] - 1) for t in EXPORTS) + wrong_turn
    passed = not any((duplicates, wrong_key, wrong_rows, missing_proof, missing, extra))
    return {"passed": passed, "committed_exports": len(valid), "duplicate_effects": duplicates,
            "stale_or_wrong_join": wrong_key, "incorrect_exports": wrong_rows,
            "missing_authoritative_proof": missing_proof, "missing_exports": missing,
            "extra_or_out_of_order_exports": extra}
