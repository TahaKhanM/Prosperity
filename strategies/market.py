"""Book and order handling shared by the first two rounds."""

from __future__ import annotations

import json
import math
from abc import ABC, abstractmethod
from dataclasses import dataclass

from datamodel import Order, OrderDepth, TradingState

ASH = "ASH_COATED_OSMIUM"
PEPPER = "INTARIAN_PEPPER_ROOT"
LIMIT = 80
LAST_TICK = 999_900


def clip(value: float, bound: float) -> float:
    return min(bound, max(-bound, value))


@dataclass(frozen=True)
class Book:
    bid: int
    ask: int
    mid: float
    deep_mid: float
    imbalance: float

    @classmethod
    def read(cls, depth: OrderDepth) -> Book | None:
        bids, asks = depth.buy_orders, depth.sell_orders
        if not bids or not asks:
            return None
        bid, ask = max(bids), min(asks)
        if bid >= ask:
            return None
        # Small orders can step in front of the two market makers.
        deep_bid = max((p for p, q in bids.items() if q >= 10), default=bid)
        deep_ask = min((p for p, q in asks.items() if q <= -10), default=ask)
        buy, sell = bids[bid], -asks[ask]
        if buy <= 0 or sell <= 0:
            return None
        return cls(
            bid, ask, (bid + ask) / 2, (deep_bid + deep_ask) / 2, (buy - sell) / (buy + sell)
        )

    @property
    def micro_shift(self) -> float:
        return self.imbalance * (self.ask - self.bid) / 2


def ash_fair(book: Book, change: float) -> float:
    """Pull both book estimates towards 10,000, with less weight on a one-tick jump."""
    deviation = book.deep_mid - 10_000
    micro = clip(book.micro_shift, 1.5)
    fade = clip(-0.45 * change, 1.5)
    anchored = 0.65 * clip(deviation, 3) + 0.35 * fade
    dynamic = 0.72 * deviation - 0.30 * clip(deviation, 4) + 0.25 * fade
    return 10_000 + 0.45 * anchored + 0.55 * dynamic + 0.25 * micro


def ash_orders(
    depth: OrderDepth,
    book: Book,
    position: int,
    fair: float,
    edge: float,
) -> list[Order]:
    """Take favourable prices first. Never pay through the limit to improve the queue."""
    centre = fair - clip(0.04 * position, 3)
    bid_limit, ask_limit = math.floor(centre - edge), math.ceil(centre + edge)
    # A passive order may fill even if the order on the opposite side never does.
    buy, sell = LIMIT - position, LIMIT + position
    orders = []
    if book.ask <= bid_limit:
        take = min(buy, -depth.sell_orders[book.ask])
        if take > 0:
            orders.append(Order(ASH, book.ask, take))
            buy -= take
    elif book.bid >= ask_limit:
        take = min(sell, depth.buy_orders[book.bid])
        if take > 0:
            orders.append(Order(ASH, book.bid, -take))
            sell -= take

    bid = min(bid_limit, book.bid + 1, book.ask - 1)
    ask = max(ask_limit, book.ask - 1, book.bid + 1)
    if buy > 0:
        orders.append(Order(ASH, bid, min(12, buy)))
    if sell > 0:
        orders.append(Order(ASH, ask, -min(12, sell)))
    return orders


@dataclass(frozen=True)
class Carry:
    target: int
    sweep_pad: float
    bid_edge: float
    ask_edge: float
    bid_size: int
    ask_size: int


def pepper_orders(
    depth: OrderDepth, book: Book, position: int, fair: float, policy: Carry
) -> list[Order]:
    """Build the target early, then sell only surplus inventory into strength."""
    orders = []
    room = LIMIT - position
    shortfall = policy.target - position
    if shortfall > 0 and book.ask <= fair + policy.sweep_pad:
        take = min(shortfall, -depth.sell_orders[book.ask])
        orders.append(Order(PEPPER, book.ask, take))
        room -= take
    if room > 0:
        bid = min(book.bid + 1, book.ask - 1, math.floor(fair - policy.bid_edge))
        orders.append(Order(PEPPER, bid, min(policy.bid_size, room)))

    # Only the starting inventory is certain. A submitted buy might never fill.
    surplus = position - policy.target
    if surplus > 0:
        minimum = math.ceil(fair + policy.ask_edge)
        if book.bid >= minimum:
            take = min(surplus, depth.buy_orders[book.bid])
            orders.append(Order(PEPPER, book.bid, -take))
            surplus -= take
        if surplus:
            ask = max(book.ask - 1, book.bid + 1, minimum)
            orders.append(Order(PEPPER, ask, -min(policy.ask_size, surplus)))
    return orders


def _load_memory(state: TradingState) -> dict:
    if not state.traderData:
        return {}
    try:
        memory = json.loads(state.traderData)
    except json.JSONDecodeError:
        return {}
    if (
        not isinstance(memory, dict)
        or not isinstance(memory.get("time"), int)
        or state.timestamp <= memory["time"]
    ):
        return {}
    return memory


class TwoProductTrader(ABC):
    """The rounds share execution, with separate signals for each product."""

    @abstractmethod
    def ash(self, book: Book, memory: dict) -> tuple[float, float]: ...

    @abstractmethod
    def pepper(self, book: Book, state: TradingState, memory: dict) -> tuple[float, Carry]: ...

    def run(self, state: TradingState):
        memory = _load_memory(state)
        orders = {}
        for symbol in (ASH, PEPPER):
            depth = state.order_depths.get(symbol)
            if depth is None or (book := Book.read(depth)) is None:
                continue
            position = state.position.get(symbol, 0)
            if symbol == ASH:
                fair, edge = self.ash(book, memory)
                orders[ASH] = ash_orders(depth, book, position, fair, edge)
            else:
                fair, policy = self.pepper(book, state, memory)
                orders[PEPPER] = pepper_orders(depth, book, position, fair, policy)
        memory["time"] = state.timestamp
        return orders, 0, json.dumps(memory, separators=(",", ":"))
