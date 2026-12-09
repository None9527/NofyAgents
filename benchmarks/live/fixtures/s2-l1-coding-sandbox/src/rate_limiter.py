"""Deterministic integer-millisecond token bucket rate limiter."""

from __future__ import annotations


class TokenBucket:
    """Rate limiter tracking available tokens in integer milli-tokens (1 token = 1000 units)."""

    def __init__(self, capacity: int, refill_per_sec: int, start_ms: int = 0) -> None:
        # BUG: missing validation for capacity <= 0, refill_per_sec < 0, start_ms < 0
        self.capacity = capacity
        self.refill_per_sec = refill_per_sec
        self._milli_capacity = capacity * 1000
        self._milli_tokens = self._milli_capacity
        self._last_ms = start_ms

    def _refill(self, now_ms: int) -> None:
        # BUG: does not reject backwards clock (now_ms < self._last_ms)
        elapsed_ms = now_ms - self._last_ms
        if elapsed_ms > 0:
            added = elapsed_ms * self.refill_per_sec
            # BUG: fails to cap _milli_tokens at _milli_capacity
            self._milli_tokens += added
            self._last_ms = now_ms

    def available_tokens(self, now_ms: int) -> int:
        """Return whole tokens currently available at `now_ms`."""
        self._refill(now_ms)
        return self._milli_tokens // 1000

    def allow(self, now_ms: int, cost: int = 1) -> bool:
        """Consume `cost` tokens if available; return True if permitted else False."""
        # BUG: missing validation for cost < 0
        self._refill(now_ms)
        needed = cost * 1000
        # BUG: strict '>' rejects valid requests when needed == _milli_tokens
        if self._milli_tokens > needed:
            self._milli_tokens -= needed
            return True
        return False
