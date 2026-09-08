"""Align each Round 4 voucher with its underlying and remaining time to expiry."""

from __future__ import annotations

import argparse
import math
from pathlib import Path

if __package__:
    from . import bs, market_data
else:
    import bs
    import market_data

TTE_BY_DAY = {1: 7, 2: 6, 3: 5}


def load_day(
    dataset_root: Path, day: int, session_length: int = market_data.SESSION_LENGTH
) -> dict[tuple[int, str], float]:
    path = dataset_root / f"prices_round_4_day_{day}.csv"
    return market_data.read_mids(path, day, session_length)


def build_panel(
    dataset_root: Path,
    year_basis: float,
    ticks_per_day: int = market_data.TICKS_PER_DAY,
) -> list[dict[str, object]]:
    if not math.isfinite(year_basis) or year_basis <= 0 or ticks_per_day <= 0:
        raise ValueError("year basis and ticks per day must be positive")
    session_length = ticks_per_day * market_data.TICK_INTERVAL
    rows: list[dict[str, object]] = []
    for day in sorted(TTE_BY_DAY):
        tick_data = load_day(dataset_root, day, session_length)
        timestamps = sorted({ts for ts, _ in tick_data})
        day_tte_start = TTE_BY_DAY[day]
        for ts in timestamps:
            s = tick_data.get((ts, market_data.UNDERLYING))
            if s is None:
                continue
            tte_days = day_tte_start - ts / session_length
            tte_years = tte_days / year_basis

            row: dict[str, object] = {
                "day": day,
                "timestamp": ts,
                "tte_days": round(tte_days, 6),
                "tte_years": round(tte_years, 8),
                "S": s,
                "hydrogel": tick_data.get((ts, "HYDROGEL_PACK"), ""),
            }
            for k in market_data.STRIKES:
                v = tick_data.get((ts, f"VEV_{k}"))
                if v is None:
                    for key in (
                        f"V_{k}",
                        f"intrinsic_{k}",
                        f"time_value_{k}",
                        f"moneyness_{k}",
                        f"log_moneyness_{k}",
                        f"iv_{k}",
                    ):
                        row[key] = ""
                    continue
                intrinsic = max(s - k, 0.0)
                time_value = v - intrinsic
                moneyness = s / k
                log_m = math.log(moneyness)
                iv = bs.implied_vol_call(v, s, float(k), tte_years)
                row[f"V_{k}"] = v
                row[f"intrinsic_{k}"] = intrinsic
                row[f"time_value_{k}"] = round(time_value, 6)
                row[f"moneyness_{k}"] = round(moneyness, 8)
                row[f"log_moneyness_{k}"] = round(log_m, 8)
                row[f"iv_{k}"] = "" if math.isnan(iv) else round(iv, 8)
            rows.append(row)
    return rows


def main() -> int:
    here = Path(__file__).resolve().parent
    default_data = here.parent / "backtester" / "datasets" / "round4"
    default_out = here.parent / "backtester" / "runs" / "analysis"

    p = argparse.ArgumentParser()
    p.add_argument("--dataset-root", type=Path, default=default_data)
    p.add_argument("--out-dir", type=Path, default=default_out)
    p.add_argument(
        "--year-basis",
        type=float,
        default=365.0,
        help="Days per year (e.g. 365, 252).",
    )
    p.add_argument("--ticks-per-day", type=int, default=market_data.TICKS_PER_DAY)
    p.add_argument("--name", default="voucher_panel.csv")
    args = p.parse_args()

    rows = build_panel(args.dataset_root, args.year_basis, args.ticks_per_day)
    out = args.out_dir / args.name
    if not rows:
        raise SystemExit("panel is empty, check the dataset root and day files")
    market_data.write_csv(rows, out)
    print(f"wrote {len(rows)} rows to {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
