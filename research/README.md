# Pricing and counterparty research

Run these from the repository root with Python 3.11 or newer. The first command builds the panel used by the second. All three analyses write to `backtester/runs/analysis/`.

```sh
python3 research/build_voucher_panel.py
python3 research/vol_surface_fit.py
python3 research/counterparty_scan.py
```

[The counterparty study](counterparty_scan.py) measures a buyer’s mark-out as the future midpoint minus the trade price, with the opposite sign for sellers. If the exact future timestamp is missing, both the profit and the volume are excluded from that horizon’s mean. The [trader](../strategies/round4.py) sees only past trades.

## Time and volatility

One session spans 1,000,000 timestamp units. Observations arrive 100 units apart, giving 10,000 observations. At timestamp 500,000 on day one a contract has 6.5 days left. Counting the timestamp as a row index had previously consumed the whole day by timestamp 10,000. The [panel tests](../tests/test_research.py) check all three session boundaries and the midpoint.

The [offline pricer](bs.py) keeps a bracket on volatility. It bisects the interval if vega vanishes or a Newton step would leave it. An expired or unbracketed quote returns NaN. For a cheap option the whole premium can fall below the absolute price tolerance, so the solver also limits the error to one part in 100 million of the time value.

A put can be worth less than one floating-point step at the underlying price. Converting to a call by adding spot and subtracting the discounted strike can erase that time value. Instead, the solver prices the equivalent zero-rate call with spot and discounted strike interchanged.

The [offline smile fit](vol_surface_fit.py) uses underlying midpoints and all usable strikes. The trader uses the underlying microprice and updates only the smile level.

The offline fit centres and scales log-moneyness, then removes the constant and linear projections from the quadratic term. This avoids solving the normal equations in powers of nearly identical small numbers. Fewer than three distinct moneyness values cannot identify the three coefficients.

## Manual options

```sh
python3 research/exotic_pricers.py --spot 40 --sigma 0.20
python3 -m unittest discover -s tests
```

The chooser, digital put and knockout put expire after 21 days. At zero rates the chooser is a 21-day call plus a put expiring on the choice date, day 14. The digital pays 10 if the final spot is strictly below 40.

### Knockout put

For a continuously monitored down-and-out put with no rebate, set `x = log(S/B)`, `y = log(S_T/B)`, `v = σ²T` and `d = (r − σ²/2)T`. On the positive half-line, the density of paths that survive the barrier is

```text
N(y | x+d, v) − exp(−2dx/v) N(y | −x+d, v).
```

The payoff is `K − B exp(y)` on `0 < y < log(K/B)`. The [implementation](exotic_pricers.py) integrates truncated normal moments. When the reflection multiplier is very large, evaluating the two factors separately can overflow or lose a tail. Their density ratio simplifies to `exp(−2xy/v)`, so the fallback integrates the free density times `−expm1(−2xy/v)`.

For spot 40, strike 45, barrier 35, 21/365 years, 20% volatility and zero rates, the knockout is worth 4.9472048283. The vanilla put is worth 5.0046810761. [Independent quadrature tests](../tests/test_option_pricing.py) check the value across spot and rate grids, including spots close to the barrier. Monitoring only at discrete dates would require a different model.
