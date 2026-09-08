"""Round 1. Mean reversion in Ash and a rising intraday reference for Pepper."""

from datamodel import TradingState
from market import LAST_TICK, Book, Carry, TwoProductTrader, ash_fair


class Trader(TwoProductTrader):
    def ash(self, book: Book, memory: dict) -> tuple[float, float]:
        change = book.mid - memory.get("ash_mid", book.mid)
        memory["ash_mid"] = book.mid
        return ash_fair(book, change), 2

    def pepper(self, book: Book, state: TradingState, memory: dict) -> tuple[float, Carry]:
        # The archived 81-point curve rises roughly 1,000 ticks over a full day.
        # A late first quote should only get the drift since that quote.
        opening = memory.setdefault("pepper_open", book.deep_mid)
        start = memory.setdefault("pepper_start", state.timestamp)
        trend = opening + 1_000 * (min(state.timestamp, LAST_TICK) - start) / LAST_TICK
        # Pay up to enter when Pepper is cheap relative to its drift.
        target = 78
        if book.mid < trend - 2:
            target = 80
        elif book.mid > trend + 5.5:
            target = 76
        policy = Carry(target, sweep_pad=3.2, bid_edge=2, ask_edge=8, bid_size=14, ask_size=1)
        return max(trend - 0.35, book.deep_mid), policy
