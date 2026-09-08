import tempfile
import unittest
from pathlib import Path

from research.build_voucher_panel import build_panel, load_day
from research.counterparty_scan import scan_day
from research.vol_surface_fit import fit_parabola


class PanelTests(unittest.TestCase):
    def test_timestamps_are_exchange_units(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for day in (1, 2, 3):
                (root / f"prices_round_4_day_{day}.csv").write_text(
                    "day;timestamp;product;mid_price\n"
                    + "".join(
                        f"{day};{time};VELVETFRUIT_EXTRACT;5100\n"
                        for time in (0, 10_000, 500_000, 999_900)
                    )
                )
            rows = build_panel(root, 365)
            self.assertEqual(
                [row["tte_days"] for row in rows],
                [7, 6.99, 6.5, 6.0001, 6, 5.99, 5.5, 5.0001, 5, 4.99, 4.5, 4.0001],
            )

    def test_rejects_wrong_session_and_nonfinite_mids(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for row in (
                "2;0;P;5",
                "1;0;P;NaN",
                "1;0;P;5\n1;0;P;6",
                "1;0;P;\n1;0;P;6",
                "1;1000000;P;5",
            ):
                (root / "prices_round_4_day_1.csv").write_text(
                    "day;timestamp;product;mid_price\n" + row + "\n"
                )
                with self.assertRaises(ValueError):
                    load_day(root, 1)

    def test_recovers_narrow_smile_and_rejects_degenerate_fit(self):
        xs = [i * 1e-4 for i in (-2, -1, 0, 1, 2)]
        a, b, c, rss = fit_parabola([(x, 0.24 - 0.11 * x + 7.2 * x * x) for x in xs])
        self.assertAlmostEqual(a, 0.24, places=12)
        self.assertAlmostEqual(b, -0.11, places=10)
        self.assertAlmostEqual(c, 7.2, places=7)
        self.assertLess(rss, 1e-25)
        self.assertIsNone(fit_parabola([(0, 0.2), (0, 0.3), (1, 0.3)]))


class CounterpartyTests(unittest.TestCase):
    def test_missing_horizon_neither_counts_as_zero_nor_uses_a_later_price(self):
        with tempfile.TemporaryDirectory() as d:
            p = Path(d) / "prices.csv"
            t = Path(d) / "trades.csv"
            p.write_text("timestamp;product;mid_price\n100;P;110\n200;P;115\n")
            # The second trade has no mid at 150. The price at 200 is too late.
            t.write_text(
                "timestamp;symbol;buyer;seller;price;quantity\n0;P;A;B;100;2\n50;P;A;B;100;2\n"
            )
            rows, _ = scan_day(p, t, 1, 100, 200)
            buyer = next(row for row in rows if row["side"] == "buyer")
            self.assertEqual(buyer["total_qty"], 4)
            self.assertEqual(buyer["observed_qty_100"], 2)
            self.assertEqual(buyer["mean_horizon_pnl_100"], 10)
            self.assertEqual(buyer["horizon_pnl_200"], 30)
            self.assertEqual(buyer["mean_horizon_pnl_200"], 15)
