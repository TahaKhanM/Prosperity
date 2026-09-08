# IMC Prosperity 4

After the first two rounds in April 2026, our team was **in the top 32 worldwide for manual trading** and **in the UK top 20 overall**.

I worked on options pricing and counterparty signals. I used an existing [Rust backtester](backtester/) to replay our submissions. I later checked how the expiry date and the fill rules affected the Round 4 result.

- I reproduced the Round 4 submission’s daily P&L and fill counts across **30,000 order book snapshots**.
- Correcting the expiry clock cut simulated P&L by **13,419**. Filling orders only against visible depth cut it by another **19,575**. The two underlying products accounted for 99.2% of that second change.

## Round 4 results

We tuned the strategy on **all three days**. The figures below measure sensitivity on that development sample. They give no estimate of performance on unseen days or official competition P&L.

| Starting days to expiry | Fill model | Day 1 | Day 2 | Day 3 | Total P&L |
| --- | --- | ---: | ---: | ---: | ---: |
| 7, 7, 7 | Depth and trades | 68,985.50 | 110,025.50 | 49,499.50 | 228,510.50 |
| 7, 6, 5 | Depth and trades | 68,985.50 | 89,936.00 | 56,170.00 | 215,091.50 |
| 7, 6, 5 | Visible depth only | 63,999.50 | 82,697.00 | 48,820.00 | 195,516.50 |

Each day starts flat with a fresh trader. After 10,000 snapshots we mark inventory at the last available midpoint and add cash.

Restarting the [submission] resets expiry to seven days. Following the [round notes] instead cost 20,089.50 on day two and gained 6,670.50 on day three. With that schedule fixed, removing inferred fills cost 13,040 on Hydrogel and 6,377 on Velvetfruit. Of the ten listed calls, only the 5,200 strike changed on net, by 158. Earlier fills change later orders, so these differences include the trader’s response.

## Walk through the strategies

### Round 4 · Pricing and execution

Start with `Trader.run` in [the Round 4 trader](strategies/round4.py). The first row of the table gives the [original replay results][evidence] I used to check the refactor.

1. **Fair values.** Hydrogel blends a 10,000 anchor with prices at large resting orders. Velvetfruit smooths the microprice, weighting each best quote by the size opposite it. Imbalance across two book levels shifts the estimate by up to one tick. Trades by selected counterparties shift quotes by side and size. The effect halves every 46 ticks.
2. **Call prices.** For six central strikes, `smile_orders` estimates the intercept of a quadratic volatility smile in log-moneyness. Slope and curvature depend on expiry. The trader excludes low-vega quotes, removes strike biases and weights the remaining implied volatilities by vega before repricing. The 4,000 and 4,500 calls use a separate rule for buying near intrinsic value.
3. **Order sizes.** Either side can fill alone. With position `p` and limit `L`, intrinsic-value orders and smile quotes share `L − p` units of buying capacity and `L + p` of selling capacity. When the smoothed and live spot prices disagree, the trader drops a smile quote that would cross its own intrinsic-value order.

### [Round 3](strategies/round3.py) · Auction bids and the first smile

A first bid must beat the seller’s reserve. Assuming equally likely reserves from 670 to 920 in steps of five, **791** beats one more reserve than 790 and maximises expected payoff at **63.24**. The second bid depends on the rival mean. Its conditional payoff needs an award probability before we can combine the two.

The [Round 3 trader] gave each new smile estimate 40% weight. Cutting this to 0.03% in Round 4 extended a shock’s half-life from 1.36 to about 2,310 updates. We could still fade a jump at one strike without shifting the entire curve.

### [Round 1](strategies/round1.py) and [Round 2](strategies/round2.py) · Carrying inventory

Pepper rose about 1,000 each day. Holding the 80-unit limit would explain roughly 80,000 of daily P&L before costs. The [shared execution rules](strategies/market.py) offer only Pepper above the inventory target and quote Ash on both sides around 10,000.

Round 1 projects Pepper’s drift from its first two-sided quote. Round 2 counts trades above the previous midpoint as buys and those below as sells. Signed volume decays by 14% per tick and shifts both price and target. Ash fades deviations from a 20-observation average.

| Three daily replays | Archived trader | Simplified trader | Difference |
| --- | ---: | ---: | ---: |
| [Round 1 original] | 297,551.00 | 291,335.00 | −6,216.00 |
| [Round 2 baseline] | 309,956.50 | 297,248.00 | −12,708.50 |

Replacing symmetric Pepper quotes with the inventory target raised Round 2 P&L from 283,559.50 to 297,248.00. Pepper still accounted for 9,454.50 of the remaining gap. Both columns use the same data and matcher. Several spread rules, cooldowns and timing assumptions changed together. The simulator excludes the blind auction.

## [Research](research/)

- [Voucher panel](research/build_voucher_panel.py) and [smile fit](research/vol_surface_fit.py) estimate the full curve at each snapshot. Median at-the-money implied volatility was 23.48% across 30,000 snapshots.
- [Counterparty study](research/counterparty_scan.py) measures price moves five and twenty ticks after trades. Mark 67’s Velvetfruit purchases gained 1.19 per unit after five ticks, but [shuffling identities] gave a one-sided p-value of 0.47. We dropped the signal.
- [Vanilla](research/bs.py) and [exotic](research/exotic_pricers.py) pricers cover implied volatility, choosers, digital puts and knockout puts. The [numerical notes](research/README.md) explain the boundary cases.

## [Backtester](backtester/) and reproduction

The [Rust matcher](backtester/src/runner.rs) calls Python through [PyO3](backtester/src/pytrader.rs) once per snapshot. A trade can fill an order now but becomes visible to the strategy only at the next decision. The [replay guide](backtester/README.md) covers queue assumptions, continuous runs and archived traders.

From the repository root, use Python 3.11 or newer with a linkable Python library and stable Rust.

```sh
python3 replay.py --compare --check
make -C backtester round1 round2 PRODUCTS=full
python3 strategies/round3.py
```

[replay.py](replay.py) saves each configuration under `backtester/runs/` and checks daily tick counts, fills, P&L and product differences against [the recorded results](tests/round4_results.json).

## Team and credits

Muhammad Taha, Andy Si, Arham Shuaib, Mahmoud Khoder and Ryan Whalen.

The engine adapts [GeyzsoN’s backtester](https://github.com/GeyzsoN/prosperity_rust_backtester). The [competition archive] preserves the original submissions, hosted replays, research notebooks and [Round 5 experiments].

[submission]: https://github.com/TahaKhanM/Prosperity/blob/8827fac55efa82b896826532bf3030c46f35bb0d/submissions/r4_final_v01_imc_upload.py
[round notes]: https://github.com/TahaKhanM/Prosperity/blob/8827fac55efa82b896826532bf3030c46f35bb0d/docs/competition/context/new_context/round_4_trading_round.md
[evidence]: https://github.com/TahaKhanM/Prosperity/blob/8827fac55efa82b896826532bf3030c46f35bb0d/docs/verification/2026-09-08.json
[Round 3 trader]: https://github.com/TahaKhanM/Prosperity/blob/8827fac55efa82b896826532bf3030c46f35bb0d/official_replays/round3/v12/405092.py#L458-L488
[Round 1 original]: https://github.com/TahaKhanM/Prosperity/blob/8827fac55efa82b896826532bf3030c46f35bb0d/archive/round1_round2/traders/Round1/Ash.py
[Round 2 baseline]: https://github.com/TahaKhanM/Prosperity/blob/8827fac55efa82b896826532bf3030c46f35bb0d/archive/round1_round2/traders/Round2_space/baseline.py
[shuffling identities]: https://github.com/TahaKhanM/Prosperity/blob/8827fac55efa82b896826532bf3030c46f35bb0d/prosperity-research/04_signal_notes/round4/alpha_nulls.md#L31-L37
[competition archive]: https://github.com/TahaKhanM/Prosperity/tree/8827fac55efa82b896826532bf3030c46f35bb0d
[Round 5 experiments]: https://github.com/TahaKhanM/Prosperity/blob/8827fac55efa82b896826532bf3030c46f35bb0d/prosperity_rust_backtester/traders/Round5/README.md
