# Replay engine

Rust parses the dataset and owns the order book, cash and positions. [PyO3](src/pytrader.rs) calls the Python trader once per snapshot. The trader sees the current depth, its saved state and the preceding tick’s fills and public prints. A print at time `t` can affect fills at `t`, but the trader first sees it on the next decision.

The [matcher](src/runner.rs) rejects the entire set of orders for a product if either side could breach the position cap. Marketable orders consume visible depth. For the residual quantity, the fill model has three settings.

| `--trade-match-mode` | Eligible historical prints |
| --- | --- |
| `all` | At the limit price after visible queue depth, or strictly through the limit |
| `worse` | Strictly through the limit only |
| `none` | None. Only visible depth can fill an order. |

The simulation allocates available volume in price order, preserving submission order on ties. Cash stays in integer ticks until marking. The bundled Prosperity 4 files use XIRECS. In a normalised JSON snapshot, a missing trade timestamp inherits the tick time. An explicit zero means the opening tick. `--queue-penetration` scales each print’s quantity before the queue calculation. A positive fraction rounds to at least one unit for a nonempty print. `--price-slippage-bps` stresses the booked execution price after matching. It can take that accounting price beyond the order limit.

There is no impact, latency, fee or expiry settlement model. Conversions are unsupported. Missing midpoints carry forward, and an open position without a prior mark stops the run. A stale mark is especially poor evidence of what it would cost to unwind.

## One day or a continuous replay

From this directory, run the engine tests, then replay day two with seven days to expiry or carry state across all three sessions.

```sh
make test
make round4 DAY=2 PRODUCTS=full
make round4 CARRY=1
```

Carry mode advances the timestamps across session boundaries and retains inventory. The [comparison in the project README](../README.md) resets both for each day. To replay only day two at its historical six-day expiry, run `python3 ../replay.py --day 2`. The [tutorial dataset](datasets/tutorial/) contains short excerpts for testing the reader and day boundaries.

The engine runs the trader in the same Python process. Use trusted source files. Pass an explicit trader and dataset to the CLI. Run IDs must be new directory names. The default writes metrics and a submission log. Choose `--artifact-mode none` for metrics alone, `diagnostic` for a P&L series or `full` for the order and fill timeline.

```sh
./scripts/cargo_local.sh run --locked --release -- --trader ../strategies/round4.py \
  --dataset round4 --day 2 --trade-match-mode worse --artifact-mode diagnostic
```

## Replaying the earlier versions

The Round 1 and 2 targets use the same market data and execution assumptions as the archived traders. Each day starts with a fresh account. To run the archived column from this directory, use a clone containing the competition history.

```sh
archive=8827fac55efa82b896826532bf3030c46f35bb0d
originals=$(mktemp -d)
git show "${archive}:archive/round1_round2/traders/Round1/Ash.py" > "$originals/round1.py"
git show "${archive}:archive/round1_round2/traders/Round2_space/baseline.py" > "$originals/round2.py"
for round in round1 round2; do
  ./scripts/cargo_local.sh run --locked --release -- --trader "$originals/$round.py" \
    --dataset "$round" --products full --artifact-mode none
done
```
