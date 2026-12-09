# S1 Provider, Streaming, Tool Schema & Ledger Fixture

Self-contained audit workspace used to evaluate:
- Real LLM streaming (`stream: true`), reasoning traces, and strict token ledger accounting (`total_confirmed_tokens == confirmed_input_tokens + confirmed_output_tokens`).
- Multi-tool orchestration (`list_files`, `search_files`, `read_file`, `edit_file`/`write_file`).
- Graceful boundary/missing-file recovery (`data/legacy_2024.csv` does not exist; agent must detect the miss and fall back to `data/quarterly_metrics.csv`).
- Deterministic JSON computation verified by `tests/test_s1_audit.py`.
