"""Round 2. A rolling reference for Ash and a flow-dependent target for Pepper."""

from statistics import fmean, pstdev

from datamodel import TradingState
from market import LAST_TICK, PEPPER, Book, Carry, TwoProductTrader, ash_fair, clip


class Trader(TwoProductTrader):
    def ash(self, book: Book, memory: dict) -> tuple[float, float]:
        history = memory.setdefault("mids", [])
        change = book.mid - history[-1] if history else 0
        history.append(book.mid)
        del history[:-20]
        deviation = pstdev(history) if len(history) >= 5 else 0
        z_score = (book.mid - fmean(history)) / deviation if deviation else 0

        # The two estimates in the original model weighted imbalance and
        # recent deviations differently. Keep their 45:55 blend.
        imbalance = 1.6 * book.imbalance
        reversion = clip(-0.9 * z_score, 1.8)
        anchored = 0.25 * imbalance + 0.30 * reversion
        dynamic = 0.20 * imbalance + 0.25 * reversion
        fair = ash_fair(book, change) + 0.45 * anchored + 0.55 * dynamic
        edge = 1.75 + 0.22 * max(0, book.ask - book.bid - 8)
        return fair, edge

    def pepper(self, book: Book, state: TradingState, memory: dict) -> tuple[float, Carry]:
        # Ash can keep trading while Pepper is one-sided. Decay across the
        # whole gap and only sign prints against the immediately preceding book.
        previous = memory.get("pepper_mid")
        elapsed = (state.timestamp - memory.get("pepper_time", state.timestamp)) / 100
        flow = 0.86**elapsed * memory.get("flow", 0.0)
        if previous is not None and elapsed == 1:
            for trade in state.market_trades.get(PEPPER, []):
                if trade.price > previous:
                    flow += trade.quantity
                elif trade.price < previous:
                    flow -= trade.quantity
        memory.update(pepper_mid=book.mid, pepper_time=state.timestamp, flow=flow)
        fair = book.deep_mid + 0.2 * clip(0.35 * book.micro_shift, 1) + clip(flow / 18, 0.7)
        target = 45 if state.timestamp < 0.02 * LAST_TICK else 76
        if flow >= 6:
            target += 4
        elif flow <= -6:
            target -= 4
        policy = Carry(target, sweep_pad=8.5, bid_edge=1.6, ask_edge=8.5, bid_size=18, ask_size=8)
        return fair, policy

    def bid(self) -> int:
        # The blind auction briefing gave 19.5 as an example median.
        return 20
