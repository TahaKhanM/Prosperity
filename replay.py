"""Replay one development day, or compare expiry and fill assumptions across all three."""

import argparse
import hashlib
import json
import math
import re
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
BACKTESTER = ROOT / "backtester"
SOURCE = ROOT / "strategies" / "round4.py"
DAYS = (1, 2, 3)


def configure_trader(source: str, days: float) -> str:
    if not math.isfinite(days) or days <= 0:
        raise ValueError("starting expiry must be finite and positive")
    configured, count = re.subn(
        r"^START_TTE_DAYS = [0-9.]+$", f"START_TTE_DAYS = {days!r}", source, flags=re.MULTILINE
    )
    if count != 1:
        raise ValueError("expected exactly one START_TTE_DAYS assignment")
    return configured


def replay(day: int, expiry: float, mode: str, output: Path) -> dict:
    source = SOURCE.read_text()
    configured = configure_trader(source, expiry)
    # A unique file per run also avoids stale Python bytecode on same-length edits.
    trader = output / f"day{day}_{mode}_{expiry!r}.py"
    trader.write_text(configured)
    run_id = trader.stem
    subprocess.run(
        [
            "./scripts/cargo_local.sh",
            "run",
            "--locked",
            "--release",
            "--quiet",
            "--",
            "--trader",
            str(trader),
            "--dataset",
            "round4",
            "--day",
            str(day),
            "--trade-match-mode",
            mode,
            "--run-id",
            run_id,
            "--output-root",
            str(output),
            "--artifact-mode",
            "none",
            "--products",
            "off",
        ],
        cwd=BACKTESTER,
        check=True,
        stdout=subprocess.DEVNULL,
    )
    result = json.loads((output / run_id / "metrics.json").read_text())
    result["start_tte_days"] = expiry
    result["source_sha256"] = hashlib.sha256(source.encode()).hexdigest()
    result["configured_sha256"] = hashlib.sha256(configured.encode()).hexdigest()
    return result


def pnl_by_product(days: list[dict]) -> dict[str, float]:
    totals = {}
    for i, day in enumerate(days, start=1):
        products = day["final_pnl_by_product"]
        if not products or (i > 1 and products.keys() != totals.keys()):
            raise ValueError(f"Missing or inconsistent products on day {i}")
        for product, pnl in products.items():
            totals[product] = totals.get(product, 0.0) + pnl
    return totals


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    selection = parser.add_mutually_exclusive_group(required=True)
    selection.add_argument("--day", type=int, choices=DAYS)
    selection.add_argument("--compare", action="store_true")
    parser.add_argument("--start-tte-days", type=float)
    parser.add_argument(
        "--check", action="store_true", help="Compare all day totals with the regression fixture"
    )
    args = parser.parse_args()
    if args.check and not args.compare:
        parser.error("--check requires --compare")
    if args.compare and args.start_tte_days is not None:
        parser.error("--start-tte-days requires --day")
    if args.start_tte_days is not None and not (
        math.isfinite(args.start_tte_days) and args.start_tte_days > 0
    ):
        parser.error("--start-tte-days must be finite and positive")
    runs = BACKTESTER / "runs"
    runs.mkdir(exist_ok=True)
    output = Path(tempfile.mkdtemp(prefix="round4-", dir=runs))
    print(f"Saving inputs and metrics under {output.relative_to(ROOT)}", flush=True)
    if args.compare:
        cases = [
            ("Fixed expiry", (7.0, 7.0, 7.0), "all"),
            ("Rolling expiry", (7.0, 6.0, 5.0), "all"),
            ("Rolling, depth only", (7.0, 6.0, 5.0), "none"),
        ]
    else:
        expiry = float(8 - args.day) if args.start_tte_days is None else args.start_tte_days
        cases = [(f"Day {args.day}", (expiry,), "all")]
    results = {}
    cache = {}
    for label, expiries, mode in cases:
        rows = []
        for day, expiry in zip(DAYS if args.compare else [args.day], expiries, strict=True):
            key = day, expiry, mode
            if key not in cache:
                cache[key] = replay(day, expiry, mode, output)
            rows.append(cache[key])
        results[label] = rows
        pnls = [row["final_pnl_total"] for row in rows]
        print(label, *(f"{p:,.2f}" for p in pnls), f"total {sum(pnls):,.2f}", flush=True)
    (output / "comparison.json").write_text(json.dumps(results, indent=2) + "\n")

    if args.compare:
        rolling = pnl_by_product(results["Rolling expiry"])
        visible = pnl_by_product(results["Rolling, depth only"])
        if rolling.keys() != visible.keys():
            raise SystemExit("Product sets differ between fill models")
        differences = {key: rolling[key] - visible[key] for key in rolling}
        print("Rolling minus visible depth, by product")
        for product, delta in differences.items():
            if delta:
                print(f"  {product} {delta:+,.2f}")

    if args.check:
        expected = json.loads((ROOT / "tests/round4_results.json").read_text())
        actual = {
            label: [
                [row["tick_count"], row["own_trade_count"], row["final_pnl_total"]] for row in rows
            ]
            for label, rows in results.items()
        }
        actual["Rolling minus visible depth"] = differences
        if actual != expected:
            raise SystemExit(f"Replay changed. Expected {expected}, got {actual}")


if __name__ == "__main__":
    main()
