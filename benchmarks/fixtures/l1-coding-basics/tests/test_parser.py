import unittest

from src.parser import parse_ledger_csv


class TestParser(unittest.TestCase):
    def test_quoted_comma_and_comments(self) -> None:
        sample = '''
        # ledger export
        SKU-1,"Adapter, USB-C",2,1299

        SKU-2,"Cable, ""Braided""",1,599
        '''
        rows = parse_ledger_csv(sample)
        self.assertEqual(len(rows), 2)
        self.assertEqual(rows[0]["sku"], "SKU-1")
        self.assertEqual(rows[0]["description"], "Adapter, USB-C")
        self.assertEqual(rows[0]["qty"], "2")
        self.assertEqual(rows[0]["unit_cents"], "1299")
        self.assertEqual(rows[1]["description"], 'Cable, "Braided"')

    def test_empty_description_preserved(self) -> None:
        rows = parse_ledger_csv("SKU-3,,4,100\n")
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["description"], "")
        self.assertEqual(rows[0]["qty"], "4")

    def test_malformed_column_count_rejected(self) -> None:
        with self.assertRaises(ValueError):
            parse_ledger_csv("SKU-BAD,only-two-cols\n")


if __name__ == "__main__":
    unittest.main()
