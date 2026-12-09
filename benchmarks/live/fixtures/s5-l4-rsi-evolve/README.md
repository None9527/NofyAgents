# S5 L4 RSI Self-Evolution & Auto-Rollback Fixture

Target workspace used for the Level 4 Recursive Self-Improvement (RSI) live closed loop:
`EvalDiagnosis (<= 8 KiB) -> project.patch -> release.deploy(publish) -> paired A/B eval.run -> gate.promote (Accepted) -> injected regression (RolledBack with zero in-flight session interruption)`:
- `app/policy_ranker.py`: Release candidate health ranker with composite scoring, ascending ID tie-breaking, and strict bounds validation.
- `tests/test_ranker.py` (read-only): Primary A/B evaluation verifier.
- `tests/test_guard_check.py` (read-only): Post-promotion `GuardCheck` verifier checking both code contract and regression-free agent output marker.
