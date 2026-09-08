"""Round 4 market data shared by the offline analyses."""

import csv
import math
from pathlib import Path

STRIKES = (4000, 4500, 5000, 5100, 5200, 5300, 5400, 5500, 6000, 6500)
UNDERLYING = "VELVETFRUIT_EXTRACT"
TICKS_PER_DAY = 10_000
TICK_INTERVAL = 100
SESSION_LENGTH = TICKS_PER_DAY * TICK_INTERVAL


def read_mids(
    path: Path, day: int, session_length: int = SESSION_LENGTH
) -> dict[tuple[int, str], float]:
    prices = {}
    missing = set()
    with path.open(newline="") as f:
        for row in csv.DictReader(f, delimiter=";"):
            if "day" in row and int(row["day"]) != day:
                raise ValueError(f"wrong session in {path.name}")
            ts, product = int(row["timestamp"]), row["product"].strip()
            key = ts, product
            if not product or not 0 <= ts < session_length:
                raise ValueError(f"invalid observation {key} in {path.name}")
            if key in prices or key in missing:
                raise ValueError(f"duplicate observation {key} in {path.name}")
            if not row["mid_price"].strip():
                missing.add(key)
                continue
            mid = float(row["mid_price"])
            if not math.isfinite(mid) or mid < 0 or (product == UNDERLYING and mid == 0):
                raise ValueError(f"invalid midpoint for {key} in {path.name}")
            prices[key] = mid
    return prices


def write_csv(rows: list[dict[str, object]], path: Path) -> None:
    if not rows:
        raise ValueError(f"no rows to write to {path}")
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=list(rows[0]), delimiter=";")
        writer.writeheader()
        writer.writerows(rows)
