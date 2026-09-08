"""Round 4 replay strategy. The original single-file upload is linked in the README."""

from __future__ import annotations

import json
import math
from typing import Any, NamedTuple

from datamodel import Order, OrderDepth, TradingState

HYD = "HYDROGEL_PACK"
VFE = "VELVETFRUIT_EXTRACT"
HYD_LIMIT = 200
VFE_LIMIT = 200
VOUCHER_LIMIT = 300

ANCHOR = 10000.0
ANCHOR_WEIGHT = 0.40
HYD_SMOOTHING = 0.18
HYD_TAKE_EDGE = 4
HYD_QUOTE_EDGE = 3
HYD_SIZE = 20
HYD_IMBALANCE_WEIGHT = 5.0
WALL_WEIGHT = 0.9
MIN_WALL_SIZE = 15

VFE_SMOOTHING = 0.20
VFE_TAKE_EDGE = 1
VFE_QUOTE_EDGE = 1
VFE_SIZE = 100
VFE_IMBALANCE_WEIGHT = 5.0
VFE_MAX_SKEW = 1.0


ACC_STRIKES = (4000, 4500)
ACC_SLACK = 4
ACC_SIZE_PER_TICK = 50
EXIT_SLACK = 6

MAX_VOUCHER_FADE = 0.5

VFE_FADE = 0.03
VFE_MAX_FADE = 3.0


LEAN_DECAY = 0.985
MAX_SHIFT = 3.0

# Each pair gives the quote shift per 20 units when this counterparty buys or sells.
MARK_RULES_HYD: dict[str, tuple[float, float]] = {
    "Mark 14": (+0.20, -0.20),
    "Mark 38": (-0.20, +0.20),
    "Mark 22": (-0.20, 0.0),
}
# Mark 67 failed the identity permutation check.
MARK_RULES_VFE: dict[str, tuple[float, float]] = {
    "Mark 14": (+0.10, -0.10),
    "Mark 38": (-0.10, +0.10),
    "Mark 49": (0.0, +0.10),
    "Mark 22": (0.0, +0.05),
}


START_TTE_DAYS = 7.0
DAY_TICKS = 1_000_000.0
SMILE_TTE_FLOOR_DAYS = 0.25

SMILE_A1_BASE = -0.011
SMILE_A1_DRIFT_PER_DAY = -0.075
SMILE_A2_BASE = 7.21
SMILE_A2_DRIFT_PER_DAY = 0.815

SMILE_A0_EMA_ALPHA = 0.0003
SMILE_TAKE_EDGE_SHELLS = 0.7
SMILE_QUOTE_VEGA_FRAC = 0.006
SMILE_QUOTE_MIN_EDGE = 1
SMILE_QUOTE_SIZE = 5
SMILE_SOFT_CAP = 80
SMILE_VEGA_FLOOR = 0.5

SMILE_WARMUP_TICKS = 20

V5000_IMB_BETA = 3.0
V5000_IMB_CAP = 1.0


_SQRT2 = math.sqrt(2.0)
_SQRT_2PI = math.sqrt(2.0 * math.pi)


def _ncdf(x: float) -> float:
    return 0.5 * math.erfc(-x / _SQRT2)


def _npdf(x: float) -> float:
    return math.exp(-0.5 * x * x) / _SQRT_2PI


def bs_call_price(s: float, k: float, t: float, sigma: float, r: float = 0.0) -> float:
    if t <= 0.0 or sigma <= 0.0:
        return max(s - k * math.exp(-r * t), 0.0)
    vsqrt_t = sigma * math.sqrt(t)
    d1 = (math.log(s / k) + (r + 0.5 * sigma * sigma) * t) / vsqrt_t
    d2 = d1 - vsqrt_t
    return s * _ncdf(d1) - k * math.exp(-r * t) * _ncdf(d2)


def bs_call_vega(s: float, k: float, t: float, sigma: float, r: float = 0.0) -> float:
    if t <= 0.0 or sigma <= 0.0:
        return 0.0
    vsqrt_t = sigma * math.sqrt(t)
    d1 = (math.log(s / k) + (r + 0.5 * sigma * sigma) * t) / vsqrt_t
    return s * _npdf(d1) * math.sqrt(t)


def implied_vol_call(price: float, s: float, k: float, t: float) -> float:
    """Zero-rate inversion. Intrinsic quotes carry no usable smile information."""
    if not max(s - k, 0.0) < price < s or t <= 0:
        return math.nan
    lo, hi = 0.0, 5.0
    if bs_call_price(s, k, t, hi) < price:
        return math.nan
    sigma = 0.5 if price < 0.3 * s else 0.3
    for _ in range(80):
        error = bs_call_price(s, k, t, sigma) - price
        if abs(error) < 1e-6:
            return sigma
        if error > 0:
            hi = sigma
        else:
            lo = sigma
        vega = bs_call_vega(s, k, t, sigma)
        candidate = sigma - error / vega if vega > 1e-10 else math.nan
        sigma = candidate if lo < candidate < hi else (lo + hi) / 2
    return math.nan


def best_bid(d: OrderDepth) -> int | None:
    return max(d.buy_orders, default=None)


def best_ask(d: OrderDepth) -> int | None:
    return min(d.sell_orders, default=None)


def midpoint(d: OrderDepth) -> float | None:
    b, a = best_bid(d), best_ask(d)
    return None if b is None or a is None else (b + a) / 2.0


def microprice(d: OrderDepth) -> float | None:
    b, a = best_bid(d), best_ask(d)
    if b is None or a is None:
        return None
    bv = d.buy_orders[b]
    av = -d.sell_orders[a]
    t = bv + av
    return (b + a) / 2.0 if t <= 0 else (a * bv + b * av) / t


def imbalance(d: OrderDepth) -> float:
    b, a = best_bid(d), best_ask(d)
    if b is None or a is None:
        return 0.0
    bv = d.buy_orders[b]
    av = -d.sell_orders[a]
    t = bv + av
    return 0.0 if t <= 0 else (bv - av) / t


def two_level_imbalance(d: OrderDepth) -> float:
    if not d.buy_orders or not d.sell_orders:
        return 0.0
    bids = sorted(d.buy_orders, reverse=True)[:2]
    asks = sorted(d.sell_orders)[:2]
    buy = sum(d.buy_orders[price] for price in bids)
    sell = sum(-d.sell_orders[price] for price in asks)
    return (buy - sell) / (buy + sell) if buy + sell > 0 else 0.0


def wall_midpoint(d: OrderDepth, vol_thr: int) -> float | None:
    if not d.buy_orders or not d.sell_orders:
        return None
    bids = [(p, v) for p, v in d.buy_orders.items() if v >= vol_thr]
    asks = [(p, -v) for p, v in d.sell_orders.items() if -v >= vol_thr]
    if not bids or not asks:
        return None
    # Break ties towards the touch regardless of insertion order.
    wb = max(bids, key=lambda x: (x[1], x[0]))[0]
    wa = max(asks, key=lambda x: (x[1], -x[0]))[0]
    return (wb + wa) / 2.0


def voucher_strike(s: str) -> int | None:
    if s.startswith("VEV_"):
        try:
            return int(s[4:])
        except ValueError:
            return None
    return None


def buy_capacity(pos: int, cap: int, bought: int, requested: int) -> int:
    return max(0, min(requested, cap - pos - bought))


def sell_capacity(pos: int, cap: int, sold: int, requested: int) -> int:
    return max(0, min(requested, cap + pos - sold))


def ema(previous: float | None, observation: float, weight: float) -> float:
    return observation if previous is None else previous * (1 - weight) + observation * weight


def clamp(x: float, lo: float, hi: float) -> float:
    return max(lo, min(hi, x))


def update_counterparty_shifts(
    shifts: dict[str, float],
    market_trades: dict[str, list[Any]],
    current_ts: int,
    last_ts: int,
) -> None:
    """Weight prints by the side taken by a named counterparty."""
    elapsed = max(0, (current_ts - last_ts) // 100)
    decay = LEAN_DECAY**elapsed
    for product in shifts:
        shifts[product] *= decay

    for product, rules in ((HYD, MARK_RULES_HYD), (VFE, MARK_RULES_VFE)):
        for trade in market_trades.get(product, []):
            buyer = (trade.buyer or "").strip()
            seller = (trade.seller or "").strip()
            buy_weight = rules.get(buyer, (0, 0))[0]
            sell_weight = rules.get(seller, (0, 0))[1]
            shift = (buy_weight + sell_weight) * trade.quantity / 20
            if shift:
                shifts[product] = clamp(shifts.get(product, 0.0) + shift, -MAX_SHIFT, MAX_SHIFT)


def _tte_years(timestamp: int) -> float:
    days_left = max(START_TTE_DAYS - timestamp / DAY_TICKS, SMILE_TTE_FLOOR_DAYS)
    return days_left / 365.0


def _smile_shape(tte_days: float) -> tuple[float, float]:
    drift = max(0.0, 8.0 - tte_days)
    a1 = SMILE_A1_BASE + SMILE_A1_DRIFT_PER_DAY * drift
    a2 = SMILE_A2_BASE + SMILE_A2_DRIFT_PER_DAY * drift
    return a1, a2


class StrikeFit(NamedTuple):
    # Bias is in implied volatility. Fade is a price adjustment per tick of mid change.
    bias: float
    fade: float


SMILE = {
    5000: StrikeFit(bias=-0.0077, fade=0.06),
    5100: StrikeFit(bias=+0.0004, fade=0.06),
    5200: StrikeFit(bias=+0.0076, fade=0.084),
    5300: StrikeFit(bias=+0.0087, fade=0.12),
    5400: StrikeFit(bias=-0.0144, fade=0.15),
    5500: StrikeFit(bias=-0.0067, fade=0.15),
}


class SmilePoint(NamedTuple):
    strike: int
    mid: float
    log_moneyness: float
    implied_vol: float
    vega: float


def smile_points(depths: dict[str, OrderDepth], spot: float, years: float) -> list[SmilePoint]:
    points = []
    for strike in SMILE:
        depth = depths.get(f"VEV_{strike}")
        if depth is None or (mid := midpoint(depth)) is None or mid <= 0:
            continue
        iv = implied_vol_call(mid, spot, strike, years)
        if not math.isfinite(iv) or iv <= 0.005:
            continue
        vega = bs_call_vega(spot, strike, years, iv)
        if vega >= SMILE_VEGA_FLOOR:
            points.append(SmilePoint(strike, mid, math.log(spot / strike), iv, vega))
    return points


def smile_orders(
    memory: dict[str, Any],
    depths: dict[str, OrderDepth],
    positions: dict[str, int],
    timestamp: int,
    spot: float | None,
    use_imbalance: bool,
) -> dict[str, list[Order]]:
    if spot is None or spot <= 0:
        return {}
    years = _tte_years(timestamp)
    points = smile_points(depths, spot, years)
    if not points:
        return {}

    # The historical fit fixes slope and curvature. Only the intercept
    # updates online, giving the most price-sensitive strikes more weight.
    slope, curvature = _smile_shape(years * 365)
    weighted = 0.0
    for point in points:
        x = point.log_moneyness
        unbiased = point.implied_vol - SMILE[point.strike].bias
        weighted += point.vega * (unbiased - slope * x - curvature * x * x)
    observed = weighted / sum(point.vega for point in points)
    intercept = ema(memory.get("smile_a0"), observed, SMILE_A0_EMA_ALPHA)
    memory["smile_a0"] = intercept
    memory["smile_ticks"] = memory.get("smile_ticks", 0) + 1
    if memory["smile_ticks"] < SMILE_WARMUP_TICKS:
        return {}

    orders = {}
    previous = memory.setdefault("prev_mid", {})
    for point in points:
        strike, x = point.strike, point.log_moneyness
        symbol = f"VEV_{strike}"
        depth = depths[symbol]
        fit = SMILE[strike]
        iv = intercept + slope * x + curvature * x * x + fit.bias
        if iv <= 0.005:
            continue
        fair = bs_call_price(spot, strike, years, iv)
        if fair <= 0:
            continue

        change = point.mid - previous.get(symbol, point.mid)
        previous[symbol] = point.mid
        fair += clamp(-fit.fade * change, -MAX_VOUCHER_FADE, MAX_VOUCHER_FADE)
        if strike == 5000 and use_imbalance:
            shift = V5000_IMB_BETA * two_level_imbalance(depth)
            fair += clamp(shift, -V5000_IMB_CAP, V5000_IMB_CAP)

        edge = max(SMILE_QUOTE_MIN_EDGE, point.vega * SMILE_QUOTE_VEGA_FRAC)
        legs = quote(
            symbol,
            depth,
            positions.get(symbol, 0),
            fair,
            cap=VOUCHER_LIMIT,
            take_edge=SMILE_TAKE_EDGE_SHELLS,
            quote_edge=edge,
            size=SMILE_QUOTE_SIZE,
            inventory_skew=1.0,
            take_size=4 * SMILE_QUOTE_SIZE,
            soft_cap=SMILE_SOFT_CAP,
        )
        if legs:
            orders[symbol] = legs
    return orders


def quote(
    symbol: str,
    depth: OrderDepth,
    pos: int,
    fair: float,
    cap: int,
    take_edge: float,
    quote_edge: float,
    size: int,
    inventory_skew: float,
    *,
    take_size: int | None = None,
    soft_cap: int | None = None,
) -> list[Order]:
    """Take a mispriced touch first. Each side of the quote must fit even if the other never fills."""
    bid, ask = best_bid(depth), best_ask(depth)
    orders = []
    bought = sold = 0
    take_size = cap if take_size is None else take_size
    if ask is not None and ask + take_edge <= fair:
        bought = buy_capacity(pos, cap, 0, min(-depth.sell_orders[ask], take_size))
        if bought:
            orders.append(Order(symbol, ask, bought))
    if bid is not None and bid - take_edge >= fair:
        sold = sell_capacity(pos, cap, 0, min(depth.buy_orders[bid], take_size))
        if sold:
            orders.append(Order(symbol, bid, -sold))
    inventory = clamp((pos + bought - sold) / cap, -1.0, 1.0)
    buy = math.floor(fair - quote_edge)
    sell = math.ceil(fair + quote_edge)
    if bid is not None:
        buy = min(buy, bid + 1)
        sell = max(sell, bid + 1)
    if ask is not None:
        buy = min(buy, ask - 1)
        sell = max(sell, ask - 1)
    buy = max(1, buy)
    if buy >= sell:
        return orders
    buy_size = buy_capacity(pos, cap, bought, round(size * (1 - inventory_skew * inventory)))
    sell_size = sell_capacity(pos, cap, sold, round(size * (1 + inventory_skew * inventory)))
    if buy_size and (soft_cap is None or pos <= soft_cap) and (ask is None or buy < ask):
        orders.append(Order(symbol, buy, buy_size))
    if sell_size and (soft_cap is None or pos >= -soft_cap):
        orders.append(Order(symbol, sell, -sell_size))
    return orders


def intrinsic_orders(
    depths: dict[str, OrderDepth], positions: dict[str, int], spot: float
) -> dict[str, list[Order]]:
    """Accumulate deep ITM calls. Elsewhere trade only outside the call price bounds."""
    orders = {}
    for symbol, depth in depths.items():
        strike = voucher_strike(symbol)
        if strike is None or not 4000 <= strike <= 6500:
            continue
        pos = positions.get(symbol, 0)
        intrinsic = max(spot - strike, 0.0)
        bid, ask = best_bid(depth), best_ask(depth)
        if strike in ACC_STRIKES:
            buy = ask is not None and ask <= intrinsic + ACC_SLACK
            sell = bid is not None and bid >= intrinsic + EXIT_SLACK and pos > 0
            max_buy, max_sell = ACC_SIZE_PER_TICK, min(pos, ACC_SIZE_PER_TICK)
        else:
            buy = ask is not None and ask + 1 < intrinsic
            sell = bid is not None and bid - 1 > spot
            max_buy = max_sell = VOUCHER_LIMIT

        if buy:
            size = buy_capacity(pos, VOUCHER_LIMIT, 0, min(-depth.sell_orders[ask], max_buy))
            if size:
                orders.setdefault(symbol, []).append(Order(symbol, ask, size))
        if sell:
            size = sell_capacity(pos, VOUCHER_LIMIT, 0, min(depth.buy_orders[bid], max_sell))
            if size:
                orders.setdefault(symbol, []).append(Order(symbol, bid, -size))
    return orders


def merge_voucher_orders(
    orders: dict[str, list[Order]],
    quotes: dict[str, list[Order]],
    positions: dict[str, int],
) -> None:
    """Keep intrinsic trades first when the two spot estimates disagree."""
    for symbol, legs in quotes.items():
        previous = orders.setdefault(symbol, [])
        bought = sum(max(0, o.quantity) for o in previous)
        sold = sum(max(0, -o.quantity) for o in previous)
        pos = positions.get(symbol, 0)
        for order in legs:
            if order.quantity > 0:
                if any(o.quantity < 0 and o.price <= order.price for o in previous):
                    continue
                qty = buy_capacity(pos, VOUCHER_LIMIT, bought, order.quantity)
                bought += qty
            else:
                if any(o.quantity > 0 and o.price >= order.price for o in previous):
                    continue
                qty = -sell_capacity(pos, VOUCHER_LIMIT, sold, -order.quantity)
                sold -= qty
            if qty:
                previous.append(Order(symbol, order.price, qty))


def hydrogel_price(depth: OrderDepth, previous: float | None) -> float | None:
    micro = microprice(depth)
    wall = wall_midpoint(depth, MIN_WALL_SIZE)
    if micro is None:
        return previous
    book = micro if wall is None else WALL_WEIGHT * wall + (1 - WALL_WEIGHT) * micro
    return ema(previous, ANCHOR_WEIGHT * ANCHOR + (1 - ANCHOR_WEIGHT) * book, HYD_SMOOTHING)


def read_state(raw: str, now: int) -> dict[str, Any]:
    if not raw:
        return {}
    try:
        memory = json.loads(raw)
    except json.JSONDecodeError:
        return {}
    if not isinstance(memory, dict):
        return {}
    last = memory.get("last_ts", now)
    if not isinstance(last, int) or not 0 <= last <= now:
        return {}
    return memory


class Trader:
    def run(self, state: TradingState):
        memory = read_state(state.traderData, state.timestamp)
        disabled = memory.get("kill_switches", {})
        prices = memory.get("fs", {})
        smile = memory.get("smile", {})
        shifts = memory.get("mark_lean", {})
        positions, depths = state.position, state.order_depths
        orders = {}

        if disabled.get("mark_lean"):
            shifts = {}
        else:
            update_counterparty_shifts(
                shifts,
                getattr(state, "market_trades", {}),
                state.timestamp,
                memory.get("last_ts", state.timestamp),
            )

        hydrogel = depths.get(HYD)
        if hydrogel is not None:
            price = hydrogel_price(hydrogel, prices.get(HYD))
            if price is not None:
                prices[HYD] = price
                fair = price + HYD_IMBALANCE_WEIGHT * imbalance(hydrogel) + shifts.get(HYD, 0.0)
                orders[HYD] = quote(
                    HYD,
                    hydrogel,
                    positions.get(HYD, 0),
                    fair,
                    cap=HYD_LIMIT,
                    take_edge=HYD_TAKE_EDGE,
                    quote_edge=HYD_QUOTE_EDGE,
                    size=HYD_SIZE,
                    inventory_skew=2.0,
                )

        fruit = depths.get(VFE)
        spot = microprice(fruit) if fruit is not None else None
        mid = midpoint(fruit) if fruit is not None else None
        if spot is not None:
            prices[VFE] = ema(prices.get(VFE), spot, VFE_SMOOTHING)
        if fruit is not None and VFE in prices:
            skew = clamp(
                VFE_IMBALANCE_WEIGHT * two_level_imbalance(fruit),
                -VFE_MAX_SKEW,
                VFE_MAX_SKEW,
            )
            previous = memory.get("prev_vfe_mid")
            change = mid - previous if mid is not None and previous is not None else 0.0
            fade = clamp(-VFE_FADE * change, -VFE_MAX_FADE, VFE_MAX_FADE)
            fair = prices[VFE] + skew + fade + shifts.get(VFE, 0.0)
            orders[VFE] = quote(
                VFE,
                fruit,
                positions.get(VFE, 0),
                fair,
                cap=VFE_LIMIT,
                take_edge=VFE_TAKE_EDGE,
                quote_edge=VFE_QUOTE_EDGE,
                size=VFE_SIZE,
                inventory_skew=1.5,
            )

        # The bounds use the smoothed underlying. The smile needs a live quote.
        if VFE in prices:
            orders.update(intrinsic_orders(depths, positions, prices[VFE]))
        options = smile_orders(
            smile,
            depths,
            positions,
            state.timestamp,
            spot,
            use_imbalance=not disabled.get("v5000_imb"),
        )
        merge_voucher_orders(orders, options, positions)

        # Only the latest marks and six option mids cross the exchange boundary.
        saved = {
            "fs": {key: round(value, 4) for key, value in prices.items()},
            "prev_vfe_mid": round(mid, 4) if mid is not None else None,
            "mark_lean": {key: round(value, 4) for key, value in shifts.items()},
            "last_ts": state.timestamp,
            "kill_switches": disabled,
            "smile": smile,
        }
        return orders, 0, json.dumps(saved, separators=(",", ":"))
