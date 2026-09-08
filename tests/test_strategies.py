import json
import math
import sys
import unittest
from collections import namedtuple
from types import SimpleNamespace
from unittest.mock import patch

from strategies.round3 import first_bid_ev, second_bid_payoff

Order = namedtuple("Order", "symbol price quantity")
with patch.dict(
    sys.modules, datamodel=SimpleNamespace(Order=Order, OrderDepth=object, TradingState=object)
):
    from strategies import round4 as trader


class TraderTests(unittest.TestCase):
    def test_two_strategies_share_capacity_on_each_side(self):
        symbol = "VEV_5000"
        for side in (-1, 1):
            orders = {symbol: [Order(symbol, 100, side * 7)]}
            quotes = {
                symbol: [
                    Order(symbol, 100 + side, side * 10),
                    Order(symbol, 100, -side * 10),  # Would cross the intrinsic order.
                    Order(symbol, 100 + 2 * side, -side * 10),
                ]
            }
            trader.merge_voucher_orders(orders, quotes, {symbol: side * 290})
            self.assertEqual([order.quantity * side for order in orders[symbol]], [7, 3, -10])
            self.assertEqual(orders[symbol][-1].price, 100 + 2 * side)

    def test_take_and_quote_stay_within_limits_for_every_starting_position(self):
        depth = SimpleNamespace(buy_orders={101: 45}, sell_orders={105: -70})
        for pos in range(-200, 201):
            for fair in (95, 103, 110):
                legs = trader.quote("HYDROGEL_PACK", depth, pos, fair, 200, 1, 1, 100, 2.0)
                self.assertLessEqual(pos + sum(max(0, o.quantity) for o in legs), 200)
                self.assertGreaterEqual(pos + sum(min(0, o.quantity) for o in legs), -200)

    def test_disabled_counterparty_signal_cannot_move_current_quotes(self):
        depth = SimpleNamespace(buy_orders={9998: 45}, sell_orders={10002: -45})

        def run(lean, disabled):
            data = {"mark_lean": {trader.HYD: lean}, "kill_switches": {"mark_lean": disabled}}
            state = SimpleNamespace(
                traderData=json.dumps(data),
                timestamp=0,
                order_depths={trader.HYD: depth},
                position={},
            )
            return trader.Trader().run(state)[0]

        baseline = run(0, False)
        self.assertEqual(run(3, True), baseline)
        self.assertNotEqual(run(3, False), baseline)

    def test_deep_intrinsic_quote_has_no_smile_weight(self):
        self.assertTrue(math.isnan(trader.implied_vol_call(200, 5200, 5000, 7 / 365)))
        price = trader.bs_call_price(5200, 5100, 7 / 365, 0.24)
        self.assertAlmostEqual(trader.implied_vol_call(price, 5200, 5100, 7 / 365), 0.24, places=7)


class ManualBidTests(unittest.TestCase):
    def test_best_integer_bid_beats_one_more_reserve_than_790(self):
        self.assertAlmostEqual(first_bid_ev(790), 24 * 130 / 51)
        self.assertAlmostEqual(first_bid_ev(791), 25 * 129 / 51)
        self.assertEqual(max(range(670, 921), key=first_bid_ev), 791)

    def test_second_bid_boundary_and_penalty(self):
        self.assertEqual(second_bid_payoff(920, 920), 0)
        self.assertEqual(second_bid_payoff(919, 918), 1)
        self.assertEqual(second_bid_payoff(918, 918), 2)
        self.assertAlmostEqual(second_bid_payoff(916, 918), 0.5)
