"""Fit IV = a + b log(S/K) + c log(S/K)² independently at each timestamp."""

from __future__ import annotations

import argparse
import csv
import math
from pathlib import Path
from statistics import median

if __package__:
    from .market_data import STRIKES, write_csv
else:
    from market_data import STRIKES, write_csv


def _get_float(row: dict[str, str], key: str) -> float | None:
    v = row.get(key, "")
    if v == "" or v is None:
        return None
    try:
        f = float(v)
        return f if math.isfinite(f) else None
    except ValueError:
        return None


def fit_parabola(points: list[tuple[float, float]]) -> tuple[float, float, float, float] | None:
    """Least squares on a centred basis. Three distinct strikes are required."""
    if len({x for x, _ in points}) < 3:
        return None
    if any(not math.isfinite(x) or not math.isfinite(y) for x, y in points):
        raise ValueError("non-finite smile observation")
    n = len(points)
    center = math.fsum(x for x, _ in points) / n
    scale = max(abs(x - center) for x, _ in points)
    z = [(x - center) / scale for x, _ in points]
    y = [value for _, value in points]

    def dot(a, b):
        return math.fsum(i * j for i, j in zip(a, b, strict=True))

    # Orthogonalise z² against 1 and z before projecting volatility onto it.
    z2 = [v * v for v in z]
    mean_square = math.fsum(z2) / n
    slope = dot(z2, z) / dot(z, z)
    q = [v * v - mean_square - slope * v for v in z]
    norm = dot(q, q)
    if norm <= 1e-24 * n:
        return None
    quadratic = dot(q, y) / norm
    linear = dot(z, y) / dot(z, z) - slope * quadratic
    constant = math.fsum(y) / n - mean_square * quadratic
    c = quadratic / (scale * scale)
    b = linear / scale - 2 * c * center
    a = constant - center * (b + c * center)
    rss = math.fsum(
        (value - (constant + v * (linear + quadratic * v))) ** 2
        for v, value in zip(z, y, strict=True)
    )
    return a, b, c, rss


def fit_all(panel_path: Path) -> tuple[list[dict[str, object]], list[dict[str, object]]]:
    coeffs: list[dict[str, object]] = []
    residuals: list[dict[str, object]] = []
    with panel_path.open() as f:
        reader = csv.DictReader(f, delimiter=";")
        for row in reader:
            day = int(row["day"])
            ts = int(row["timestamp"])
            tte = _get_float(row, "tte_years")
            pts: list[tuple[float, float, int]] = []
            for k in STRIKES:
                m = _get_float(row, f"log_moneyness_{k}")
                iv = _get_float(row, f"iv_{k}")
                if m is None or iv is None:
                    continue
                if iv <= 1e-5:
                    continue  # drop deep-ITM intrinsic floors
                pts.append((m, iv, k))
            if len(pts) < 3:
                continue
            fit = fit_parabola([(x, y) for x, y, _ in pts])
            if fit is None:
                continue
            a0, a1, a2, rss = fit
            coeffs.append(
                {
                    "day": day,
                    "timestamp": ts,
                    "tte_years": tte,
                    "atm_iv": a0,
                    "skew": a1,
                    "convexity": a2,
                    "rss": rss,
                    "n_points": len(pts),
                }
            )
            for x, y, k in pts:
                pred = a0 + a1 * x + a2 * x * x
                residuals.append(
                    {
                        "day": day,
                        "timestamp": ts,
                        "strike": k,
                        "log_moneyness": x,
                        "iv": y,
                        "iv_fit": pred,
                        "iv_resid": y - pred,
                    }
                )
    return coeffs, residuals


def main() -> int:
    here = Path(__file__).resolve().parent
    default_panel = here.parent / "backtester" / "runs" / "analysis" / "voucher_panel.csv"
    default_out = here.parent / "backtester" / "runs" / "analysis"

    p = argparse.ArgumentParser()
    p.add_argument("--panel", type=Path, default=default_panel)
    p.add_argument("--out-dir", type=Path, default=default_out)
    args = p.parse_args()

    coeffs, residuals = fit_all(args.panel)
    if not coeffs:
        raise SystemExit("no usable smiles in the panel")
    write_csv(coeffs, args.out_dir / "vol_surface_coeffs.csv")
    write_csv(residuals, args.out_dir / "vol_surface_residuals.csv")
    atm = [float(r["atm_iv"]) for r in coeffs]
    skew = [float(r["skew"]) for r in coeffs]
    cvx = [float(r["convexity"]) for r in coeffs]
    print(
        f"fitted {len(coeffs)} ticks | ATM IV {median(atm):.4f} | "
        f"median skew {median(skew):.4f} | median curvature {median(cvx):.4f}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
