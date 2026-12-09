import unittest

from src.rate_limiter import TokenBucket


class TestTokenBucket(unittest.TestCase):
    def test_exact_capacity_consumption_and_cap_on_refill(self) -> None:
        bucket = TokenBucket(capacity=3, refill_per_sec=2, start_ms=1000)
        # Consuming exact full capacity must succeed
        self.assertTrue(bucket.allow(1000, cost=3))
        self.assertEqual(bucket.available_tokens(1000), 0)
        self.assertFalse(bucket.allow(1000, cost=1))

        # After 500ms at 2 tokens/sec -> +1 token
        self.assertEqual(bucket.available_tokens(1500), 1)
        self.assertTrue(bucket.allow(1500, cost=1))
        self.assertEqual(bucket.available_tokens(1500), 0)

        # After 10 seconds -> capped at capacity=3 (not 20)
        self.assertEqual(bucket.available_tokens(11_500), 3)

    def test_invalid_init_and_clock_regression_rejected(self) -> None:
        with self.assertRaises(ValueError):
            TokenBucket(capacity=0, refill_per_sec=1)
        with self.assertRaises(ValueError):
            TokenBucket(capacity=5, refill_per_sec=-1)
        with self.assertRaises(ValueError):
            TokenBucket(capacity=5, refill_per_sec=1, start_ms=-10)

        bucket = TokenBucket(capacity=2, refill_per_sec=1, start_ms=500)
        with self.assertRaises(ValueError):
            bucket.allow(400, cost=1)
        with self.assertRaises(ValueError):
            bucket.allow(600, cost=-1)


if __name__ == "__main__":
    unittest.main()
