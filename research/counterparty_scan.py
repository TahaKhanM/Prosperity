"""Measure buyer and seller mark-outs at two exact horizons, censoring missing prices."""

from __future__ import annotations

import argparse
import csv
import math
from collections import defaultdict
from pathlib import Path

if __package__:
    from .market_data import SESSION_LENGTH, read_mids, write_csv
else:
    from market_data import SESSION_LENGTH, read_mids, write_csv


def mid_at(mids: dict[tuple[int, str], float], ts: int, product: str, horizon: int) -> float | None:
    if horizon <= 0:
        raise ValueError("horizon must be positive")
    # Searching past a missing quote would change the holding period.
    return mids.get((ts + horizon, product))


def scan_day(
    prices_path: Path,
    trades_path: Path,
    day: int,
    horizon: int,
    long_horizon: int,
) -> tuple[list[dict[str, object]], list[dict[str, object]]]:
    """Returns (rollup_rows, temporal_rows) for one day."""
    if horizon <= 0 or long_horizon <= 0 or horizon == long_horizon:
        raise ValueError("horizons must be distinct positive integers")
    mids = read_mids(prices_path, day)
    horizons = horizon, long_horizon
    rollup = defaultdict(lambda: defaultdict(float))
    temporal: dict[tuple[str, int], int] = defaultdict(int)

    with trades_path.open(newline="") as f:
        reader = csv.DictReader(f, delimiter=";")
        for row in reader:
            ts = int(row["timestamp"])
            symbol = row["symbol"].strip()
            price, qty = float(row["price"]), float(row["quantity"])
            if (
                not 0 <= ts < SESSION_LENGTH
                or not symbol
                or not math.isfinite(price)
                or not math.isfinite(qty)
                or price < 0
                or qty <= 0
            ):
                raise ValueError(f"invalid trade in {trades_path.name} at line {reader.line_num}")

            buyer = row["buyer"].strip() or "_anon_"
            seller = row["seller"].strip() or "_anon_"
            bucket = ts * 10 // SESSION_LENGTH
            temporal[buyer, bucket] += 1
            if seller != buyer:
                temporal[seller, bucket] += 1

            future = {h: mid_at(mids, ts, symbol, h) for h in horizons}
            for side, cp, sign in (("buyer", buyer, 1), ("seller", seller, -1)):
                stats = rollup[symbol, side, cp]
                stats["n_trades"] += 1
                stats["volume"] += qty
                stats["price_sum"] += price * qty
                for h, mid in future.items():
                    if mid is not None:
                        stats[f"horizon_pnl_{h}"] += sign * (mid - price) * qty
                        stats[f"observed_qty_{h}"] += qty

    rollup_rows = []
    for (symbol, side, cp), stats in rollup.items():
        volume = stats["volume"]
        result = {
            "day": day,
            "product": symbol,
            "side": side,
            "counterparty": cp,
            "n_trades": int(stats["n_trades"]),
            "total_qty": volume,
            "mean_trade_price": round(stats["price_sum"] / volume, 6),
            "signed_flow": volume if side == "buyer" else -volume,
        }
        for h in horizons:
            pnl = stats[f"horizon_pnl_{h}"]
            observed = stats[f"observed_qty_{h}"]
            result[f"horizon_pnl_{h}"] = round(pnl, 4)
            result[f"observed_qty_{h}"] = observed
            result[f"mean_horizon_pnl_{h}"] = round(pnl / observed, 4) if observed else None
        rollup_rows.append(result)

    temporal_rows: list[dict[str, object]] = [
        {"day": day, "counterparty": cp, "hour_bucket": b, "n_trades": n}
        for (cp, b), n in temporal.items()
    ]
    return rollup_rows, temporal_rows


def write_findings_md(
    rollup_rows: list[dict[str, object]],
    out_path: Path,
    horizon: int = 500,
    long_horizon: int = 2000,
) -> None:
    """Descriptive mark-outs: this ranking is not a trading recommendation."""
    out_path.parent.mkdir(parents=True, exist_ok=True)
    by_mark = defaultdict(lambda: {"gross": 0.0, "observed": 0.0, "pnl": 0.0, "long": 0.0})
    for row in rollup_rows:
        cp = str(row["counterparty"])
        if cp == "_anon_":
            continue
        stats = by_mark[cp]
        stats["gross"] += float(row["total_qty"])
        stats["observed"] += float(row[f"observed_qty_{horizon}"])
        stats["pnl"] += float(row[f"horizon_pnl_{horizon}"])
        stats["long"] += float(row[f"horizon_pnl_{long_horizon}"])
    lines = [
        "# Counterparty mark-outs (Round 4)",
        "",
        "Exploratory, in-sample trade-to-future-mid associations. They exclude execution costs",
        "and do not establish that the same prices were available to this trader. Missing",
        "future mids are censored; per-unit means use only observed volume. A separate",
        "chronological holdout and execution test are needed before using a signal.",
        "",
        f"| Mark | Gross qty | Observed qty (h={horizon}) | h={horizon} PnL | per observed unit | h={long_horizon} PnL |",
        "|---|---:|---:|---:|---:|---:|",
    ]
    for cp, row in sorted(by_mark.items(), key=lambda item: -item[1]["pnl"]):
        mean = f"{row['pnl'] / row['observed']:+.2f}" if row["observed"] else "n/a"
        lines.append(
            f"| {cp} | {row['gross']:.0f} | {row['observed']:.0f} | {row['pnl']:+.0f} | {mean} | {row['long']:+.0f} |"
        )
    out_path.write_text("\n".join(lines) + "\n")


def main() -> int:
    here = Path(__file__).resolve().parent
    default_data = here.parent / "backtester" / "datasets" / "round4"
    default_out = here.parent / "backtester" / "runs" / "analysis"
    p = argparse.ArgumentParser()
    p.add_argument("--dataset-root", type=Path, default=default_data)
    p.add_argument("--out-dir", type=Path, default=default_out)
    p.add_argument("--horizon", type=int, default=500)
    p.add_argument("--long-horizon", type=int, default=2000)
    args = p.parse_args()

    all_rollup: list[dict[str, object]] = []
    all_temporal: list[dict[str, object]] = []
    for day in (1, 2, 3):
        prices = args.dataset_root / f"prices_round_4_day_{day}.csv"
        trades = args.dataset_root / f"trades_round_4_day_{day}.csv"
        if not (trades.exists() and prices.exists()):
            print(f"skipping day {day}: missing CSV under {args.dataset_root}")
            continue
        r_rows, t_rows = scan_day(prices, trades, day, args.horizon, args.long_horizon)
        all_rollup.extend(r_rows)
        all_temporal.extend(t_rows)

    if not all_rollup:
        print("no trades data found; check dataset root")
        return 1

    write_csv(all_rollup, args.out_dir / "counterparty_scan.csv")
    write_csv(all_temporal, args.out_dir / "counterparty_temporal.csv")
    write_findings_md(
        all_rollup, args.out_dir / "counterparty_findings.md", args.horizon, args.long_horizon
    )
    print(
        f"wrote {len(all_rollup)} rollup rows, {len(all_temporal)} temporal rows to {args.out_dir}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
