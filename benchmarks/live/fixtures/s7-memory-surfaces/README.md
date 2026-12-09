# S7 Cross-Session Memory Recall & Multi-Surface Parity Fixture

Self-contained fixture for verifying:
1. Cross-session durable memory (`resource.memory` + `tool.memory_connected` / `context.memory_connected`):
   - Session A writes the 5 structured facts from `data/session_a_facts.json` into durable memory.
   - Session B starts with a completely clean session transcript and a workspace WITHOUT `data/session_a_facts.json`, recalls the 5 facts exclusively via `memory`, and writes `report/recalled_plan.json`.
   - `tests/test_s7_memory_recall.py` validates `report/recalled_plan.json` via opaque SHA-256 digests so Session B cannot read plaintext answers from disk.
2. Multi-surface contract isomorphism across live `nofyd`:
   - `nofy` CLI vs `nofy mcp --toolset run|build|full` (13 / 18 / 41 tools) vs HTTP v2 vs SSE.
