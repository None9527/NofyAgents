import unittest

from src.csv_loader import load_transactions_csv


class TestCsvLoader(unittest.TestCase):
    def test_quoted_commas_escaped_quotes_and_comments(self) -> None:
        sample = '''
        # daily settlement export
        TX-10,eur,500,SETTLED,"Invoice #10, Europe"

        TX-11,USD,1000,settled,"Refund ""partial"", adjusted"
        '''
        rows = load_transactions_csv(sample)
        self.assertEqual(len(rows), 2)
        self.assertEqual(rows[0]["tx_id"], "TX-10")
        self.assertEqual(rows[0]["currency"], "EUR")
        self.assertEqual(rows[0]["amount_cents"], 500)
        self.assertEqual(rows[0]["status"], "settled")
        self.assertEqual(rows[0]["memo"], "Invoice #10, Europe")
        self.assertEqual(rows[1]["memo"], 'Refund "partial", adjusted')

    def test_invalid_column_count_rejected(self) -> None:
        with self.assertRaises(ValueError):
            load_transactions_csv("TX-BAD,USD,100\n")


if __name__ == "__main__":
    unittest.main()
