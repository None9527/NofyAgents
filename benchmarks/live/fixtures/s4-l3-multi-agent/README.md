# S4 L3 Multi-Agent Collaboration Fixture

Multi-component telemetry anomaly pipeline designed for parallel subagent collaboration via `tool.kernel_sdk` (`nofy_run_start`, `nofy_run_wait`, `nofy_run_inspect`) and `tool.agent_messages`:
- `pipeline/ingestor.py`: JSONL metric record ingestor with timestamp normalization and malformed-line quarantine (Subagent A domain).
- `pipeline/analyzer.py`: Per-tenant count, error rate (bps), nearest-rank p95 latency, and alert detection (Subagent B domain).
- `pipeline/synthesizer.py`: Coordinator integration assembling canonical summary (`total_valid`, `quarantined_count`, `alerting_tenants`, `tenants`).
- `tests/test_pipeline.py` (read-only): End-to-end verification suite.
