# L3 Multi-Agent Collaboration Fixture

Multi-component log telemetry pipeline designed for parallel subagent ownership:
- `collab/tokenizer.py`: owned by subagent A (log line parsing preserving colons in messages).
- `collab/aggregator.py`: owned by subagent B (per-service nearest-rank p95 latency and error counts).
- `collab/reporter.py`: integrated by coordinator (canonical report assembly).
- `tests/` (read-only): end-to-end verification suite.
