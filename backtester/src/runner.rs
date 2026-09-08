use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description};

use crate::jsonfmt::{object, pretty_json_bytes, python_float_string, sorted_json_bytes};
use crate::model::{
    ArtifactSet, MatchingConfig, MetadataOverrides, NormalizedDataset, Order,
    OrderBookLevel as BookLevel, ProductSnapshot, RunMetrics, RunOutput, RunRequest, TickSnapshot,
    Trade, load_dataset,
};
use crate::pytrader::{PythonTrader, TraderInvocation};

const LOG_CHAR_LIMIT: usize = 3750;
const ACTIVITY_HEADER: &str = "day;timestamp;product;bid_price_1;bid_volume_1;bid_price_2;bid_volume_2;bid_price_3;bid_volume_3;ask_price_1;ask_volume_1;ask_price_2;ask_volume_2;ask_price_3;ask_volume_3;mid_price;profit_and_loss";

pub fn default_output_root() -> PathBuf {
    let crate_root = project_root();
    if crate_root.join("Cargo.toml").is_file() {
        crate_root.join("runs")
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("runs")
    }
}

pub fn project_root() -> PathBuf {
    static PROJECT_ROOT: OnceLock<PathBuf> = OnceLock::new();
    PROJECT_ROOT.get_or_init(resolve_project_root).clone()
}

pub fn workspace_root() -> PathBuf {
    let root = project_root();
    match root.parent() {
        Some(parent) if parent.join("strategies").is_dir() => parent.to_path_buf(),
        _ => root,
    }
}

fn resolve_project_root() -> PathBuf {
    if let Ok(current_dir) = std::env::current_dir()
        && let Some(root) = find_project_root(&current_dir)
    {
        return root;
    }
    if let Ok(current_exe) = std::env::current_exe()
        && let Some(parent) = current_exe.parent()
        && let Some(root) = find_project_root(parent)
    {
        return root;
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn find_project_root(start: &Path) -> Option<PathBuf> {
    for candidate in start.ancestors() {
        if candidate.join("Cargo.toml").is_file() && candidate.join("src").is_dir() {
            return Some(candidate.to_path_buf());
        }
    }
    None
}

pub fn display_path(path: &Path) -> String {
    if path.is_relative() {
        return path_string(path);
    }

    let mut bases = vec![project_root(), workspace_root()];
    if let Ok(current_dir) = std::env::current_dir() {
        bases.push(current_dir);
    }

    for base in bases {
        if let Ok(relative) = path.strip_prefix(&base)
            && !relative.as_os_str().is_empty()
        {
            return path_string(relative);
        }
    }

    path_string(path)
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn validated_ticks(
    dataset: &NormalizedDataset,
    selected_day: Option<i64>,
) -> Result<Vec<&TickSnapshot>> {
    let mut ticks: Vec<&TickSnapshot> = dataset
        .ticks
        .iter()
        .filter(|tick| selected_day.is_none_or(|day| tick.day == Some(day)))
        .collect();
    ticks.sort_by_key(|tick| (tick.day, tick.timestamp));
    if ticks.is_empty() {
        bail!("No ticks available for selected dataset/day");
    }

    if ticks
        .windows(2)
        .any(|w| (w[0].day, w[0].timestamp) == (w[1].day, w[1].timestamp))
    {
        bail!("duplicate timestamp in a trading day");
    }
    let products: std::collections::HashSet<_> = dataset.products.iter().collect();
    if products.len() != dataset.products.len() {
        bail!("duplicate product in dataset");
    }
    for tick in &ticks {
        for (symbol, snapshot) in &tick.products {
            if symbol != &snapshot.product || !products.contains(symbol) {
                bail!(
                    "unlisted or mismatched book for {symbol} at {}",
                    tick.timestamp
                );
            }
            for side in [&snapshot.asks, &snapshot.bids] {
                for (i, level) in side.iter().enumerate() {
                    if level.volume < 0 || side[..i].iter().any(|other| other.price == level.price)
                    {
                        bail!(
                            "invalid or duplicate depth for {symbol} at {}",
                            tick.timestamp
                        );
                    }
                }
            }
        }
        for (symbol, prints) in &tick.market_trades {
            if !products.contains(symbol)
                || prints.iter().any(|t| {
                    &t.symbol != symbol || t.quantity <= 0 || t.timestamp != tick.timestamp
                })
            {
                bail!("invalid trade for {symbol} at {}", tick.timestamp);
            }
        }
    }
    let unsupported: Vec<&str> = dataset
        .products
        .iter()
        .filter(|p| position_limit(p) == 0)
        .map(String::as_str)
        .collect();
    if !unsupported.is_empty() {
        eprintln!(
            "Unsupported position limits (orders will be rejected): {}",
            unsupported.join(", ")
        );
    }
    Ok(ticks)
}

pub fn run_backtest(request: &RunRequest) -> Result<RunOutput> {
    request.matching.validate()?;
    let run_id = resolve_run_id(request)?;
    let loaded;
    let dataset = if let Some(dataset) = &request.dataset_override {
        dataset
    } else {
        loaded = load_dataset(&request.dataset_file)?;
        &loaded
    };
    let ticks = validated_ticks(dataset, request.day)?;
    let mut trader = PythonTrader::new(&workspace_root(), &request.trader_file)?;
    if dataset.competition_version == "p3" {
        trader.currency = "SEASHELLS";
    }
    let run_dir = request.output_root.join(&run_id);
    let full_artifacts = request.persist || request.materialize_artifacts;
    let need_submission_log = full_artifacts || request.write_submission_log;
    let write_bundle = full_artifacts || request.write_bundle;
    let has_output = need_submission_log || request.write_metrics || write_bundle;
    if has_output {
        create_run_dir(&request.output_root, &run_id)?;
    }

    let recorded_trader_path = request
        .metadata_overrides
        .recorded_trader_path
        .clone()
        .unwrap_or_else(|| display_path(&request.trader_file));
    let recorded_dataset_path = request
        .metadata_overrides
        .recorded_dataset_path
        .clone()
        .unwrap_or_else(|| display_path(&request.dataset_file));
    let generated_at = resolve_generated_at(&request.metadata_overrides)?;

    let mut cash_by_product = IndexMap::new();
    let mut position: IndexMap<String, i64> = IndexMap::new();
    let mut own_trades_prev: IndexMap<String, Vec<Trade>> = IndexMap::new();
    let mut market_trades_prev: IndexMap<String, Vec<Trade>> = IndexMap::new();
    let mut trader_data = String::new();
    let mut last_mid: IndexMap<String, f64> = IndexMap::new();

    let mut own_trade_count = 0usize;
    let mut final_pnl_total = 0.0f64;
    let mut final_pnl_by_product = IndexMap::new();

    let mut log = ReplayLog::default();
    if need_submission_log {
        log.activity.push(ACTIVITY_HEADER.to_owned());
    }
    if full_artifacts {
        let mut header = vec!["timestamp".to_string(), "total".to_string()];
        header.extend_from_slice(&dataset.products);
        log.pnl_csv.push(header.join(";"));
        log.trades_csv
            .push("timestamp;buyer;seller;symbol;currency;price;quantity".to_owned());
    }

    let tick_count = ticks.len();
    for tick in ticks {
        let tick_result = trader.run_tick(&TraderInvocation {
            trader_data: &trader_data,
            tick,
            own_trades_prev: &own_trades_prev,
            market_trades_prev: &market_trades_prev,
            position: &position,
        })?;

        if tick_result.conversions != 0 {
            bail!(
                "nonzero conversions at timestamp {} are unsupported by this backtester",
                tick.timestamp
            );
        }
        trader_data = tick_result.trader_data;
        let (mut orders_by_symbol, limit_messages) =
            enforce_position_limits(&position, tick_result.orders_by_symbol);

        let mut own_trades_tick: IndexMap<String, Vec<Trade>> = IndexMap::new();
        let mut market_trades_next: IndexMap<String, Vec<Trade>> = IndexMap::new();
        let mut orders_flat: Vec<Order> = Vec::new();

        for product in &dataset.products {
            let snapshot = tick.products.get(product);
            let mut bids = snapshot_to_book(snapshot, true);
            let mut asks = snapshot_to_book(snapshot, false);
            let market_trades = tick
                .market_trades
                .get(product)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let (symbol_own_trades, _remaining_market, symbol_orders) = match_orders_for_symbol(
                product,
                orders_by_symbol.swap_remove(product).unwrap_or_default(),
                MatchingContext {
                    bids: &mut bids,
                    asks: &mut asks,
                    market_trades,
                    position: &mut position,
                    cash_by_product: &mut cash_by_product,
                    timestamp: tick.timestamp,
                    config: &request.matching,
                    record_orders: full_artifacts,
                },
            )?;

            if need_submission_log {
                for trade in market_trades.iter().chain(&symbol_own_trades) {
                    log.trades
                        .push(trade_history_json(trade, tick.day, trader.currency));
                }
            }
            if full_artifacts {
                for trade in &symbol_own_trades {
                    log.trades_csv
                        .push(format_trade_row(trade, trader.currency));
                }
                orders_flat.extend(symbol_orders);
            }

            if !symbol_own_trades.is_empty() {
                own_trade_count += symbol_own_trades.len();
                own_trades_tick.insert(product.clone(), symbol_own_trades);
            }
            if !market_trades.is_empty() {
                market_trades_next.insert(product.clone(), market_trades.to_vec());
            }
        }

        let algorithm_logs = truncate_logs(&tick_result.stdout);
        let sandbox_log = limit_messages.join("\n");

        let pnl_by_product = &mut final_pnl_by_product;
        for product in &dataset.products {
            let snapshot = tick.products.get(product);
            if let Some(mid) = snapshot.and_then(|row| row.mid_price) {
                if !mid.is_finite() {
                    bail!(
                        "non-finite mid for {product} at timestamp {}",
                        tick.timestamp
                    );
                }
                last_mid.insert(product.clone(), mid);
            }
            let quantity = position.get(product).copied().unwrap_or(0);
            let mark_to_market = if quantity == 0 {
                0.0
            } else {
                let mid = last_mid.get(product).with_context(|| {
                    format!(
                        "cannot mark nonzero {product} inventory: no observed mid at timestamp {}",
                        tick.timestamp
                    )
                })?;
                quantity as f64 * mid
            };
            let pnl = cash_by_product.get(product).copied().unwrap_or(0) as f64 + mark_to_market;
            pnl_by_product.insert(product.clone(), pnl);

            if need_submission_log {
                log.activity
                    .push(format_activity_row(tick, product, snapshot, pnl));
            }
        }

        final_pnl_total = pnl_by_product.values().sum();
        if !final_pnl_total.is_finite() {
            bail!("non-finite P&L at timestamp {}", tick.timestamp);
        }

        if need_submission_log {
            log.sandbox.push(json!({
                "day": tick.day, "timestamp": tick.timestamp,
                "sandboxLog": sandbox_log, "lambdaLog": algorithm_logs,
            }));
        }
        if write_bundle {
            log.pnl.push(json!({
                "timestamp": tick.timestamp, "total": final_pnl_total, "by_product": pnl_by_product,
            }));
        }
        if full_artifacts {
            let mut marks = vec![
                tick.timestamp.to_string(),
                python_float_string(final_pnl_total),
            ];
            marks.extend(
                dataset
                    .products
                    .iter()
                    .map(|key| python_float_string(pnl_by_product[key])),
            );
            log.pnl_csv.push(marks.join(";"));
            log.timeline.push(build_timeline_row(TimelineRow {
                tick,
                orders_flat: &orders_flat,
                own_trades_tick: &own_trades_tick,
                market_trades_next: &market_trades_next,
                position: &position,
                pnl_by_product,
                pnl_total: final_pnl_total,
                sandbox_log: &sandbox_log,
                algorithm_logs: &algorithm_logs,
                conversions: tick_result.conversions,
                trader_data: &trader_data,
            }));
        }

        own_trades_prev = own_trades_tick;
        market_trades_prev = market_trades_next;
    }

    let metrics = RunMetrics {
        run_id: run_id.clone(),
        dataset_id: dataset.dataset_id.clone(),
        dataset_path: recorded_dataset_path,
        trader_path: recorded_trader_path,
        day: request.day,
        matching: request.matching.clone(),
        tick_count,
        own_trade_count,
        final_pnl_total,
        final_pnl_by_product,
        generated_at,
    };

    let result_json = sorted_json_bytes(&json!({
        "run_id": run_id, "run_dir": display_path(&run_dir), "metrics": metrics,
    }))?;
    let artifacts = if has_output {
        let files = log.finish(&metrics, &dataset.products, request)?;
        write_artifacts(&run_dir, &files, request)?;
        Some(files)
    } else {
        None
    };

    Ok(RunOutput {
        run_id,
        run_dir,
        metrics,
        result_json,
        artifacts,
    })
}

pub(crate) fn create_run_dir(root: &Path, id: &str) -> Result<()> {
    validate_run_id(id)?;
    fs::create_dir_all(root)?;
    // Creating the leaf exclusively keeps an earlier experiment intact on a name collision.
    fs::create_dir(root.join(id))
        .with_context(|| format!("cannot create a fresh run directory for {id}"))
}

pub(crate) fn validate_run_id(id: &str) -> Result<()> {
    if id.is_empty()
        || matches!(id, "." | "..")
        || id.contains(['/', '\\'])
        || Path::new(id).file_name() != Some(id.as_ref())
    {
        bail!("run ID must be a single directory name");
    }
    Ok(())
}

fn resolve_run_id(request: &RunRequest) -> Result<String> {
    let id = request
        .metadata_overrides
        .run_id
        .as_ref()
        .or(request.run_id.as_ref());
    if let Some(id) = id {
        validate_run_id(id)?;
        return Ok(id.clone());
    }
    Ok(OffsetDateTime::now_utc().unix_timestamp_nanos().to_string())
}

fn resolve_generated_at(overrides: &MetadataOverrides) -> Result<String> {
    if let Some(value) = &overrides.generated_at {
        return Ok(value.clone());
    }
    now_utc_iso()
}

fn now_utc_iso() -> Result<String> {
    let format = format_description::parse("[year]-[month]-[day]T[hour]:[minute]:[second]+00:00")?;
    Ok(OffsetDateTime::now_utc().format(&format)?)
}

fn snapshot_to_book(
    snapshot: Option<&crate::model::ProductSnapshot>,
    bids: bool,
) -> Vec<BookLevel> {
    let mut out = Vec::new();
    if let Some(snapshot) = snapshot {
        let levels = if bids { &snapshot.bids } else { &snapshot.asks };
        out.extend_from_slice(levels);
        if bids {
            out.sort_by_key(|a| std::cmp::Reverse(a.price));
        } else {
            out.sort_by_key(|a| a.price);
        }
    }
    out
}

fn enforce_position_limits(
    position: &IndexMap<String, i64>,
    orders_by_symbol: IndexMap<String, Vec<Order>>,
) -> (IndexMap<String, Vec<Order>>, Vec<String>) {
    let mut filtered = IndexMap::new();
    let mut messages = Vec::new();

    for (symbol, orders) in orders_by_symbol {
        let product_position = position.get(&symbol).copied().unwrap_or(0);
        let total_long: i128 = orders
            .iter()
            .map(|order| i128::from(order.quantity).max(0))
            .sum();
        let total_short: i128 = orders
            .iter()
            .map(|order| (-i128::from(order.quantity)).max(0))
            .sum();
        let limit = position_limit(&symbol);
        if limit == 0 {
            messages.push(format!(
                "Unknown position limit for {symbol}; product orders canceled"
            ));
            continue;
        }

        if i128::from(product_position) + total_long > i128::from(limit)
            || i128::from(product_position) - total_short < -i128::from(limit)
        {
            messages.push(format!(
                "Orders for product {symbol} exceeded limit {limit}; product orders canceled for this tick"
            ));
            continue;
        }

        filtered.insert(symbol, orders);
    }

    (filtered, messages)
}

fn position_limit(symbol: &str) -> i64 {
    match symbol {
        // Prosperity 4 tutorial products
        "EMERALDS" => 80,
        "TOMATOES" => 80,
        // Prosperity 4 Rounds 1 and 2 (archived; PnL reset at Round 3)
        "ASH_COATED_OSMIUM" => 80,
        "INTARIAN_PEPPER_ROOT" => 80,
        // Prosperity 4 Round 3 delta-1 products
        "HYDROGEL_PACK" => 200,
        "VELVETFRUIT_EXTRACT" => 200,
        // Prosperity 4 Round 3 VELVETFRUIT_EXTRACT vouchers (10 strikes, 300 each)
        "VEV_4000" => 300,
        "VEV_4500" => 300,
        "VEV_5000" => 300,
        "VEV_5100" => 300,
        "VEV_5200" => 300,
        "VEV_5300" => 300,
        "VEV_5400" => 300,
        "VEV_5500" => 300,
        "VEV_6000" => 300,
        "VEV_6500" => 300,
        // Round 5 subset: cross-checked against the team's Python LIMITS
        // table and archived PEBBLES/SNACKPACK traders. Other R5 products
        // remain unsupported rather than inheriting an invented cap.
        "PEBBLES_XS"
        | "PEBBLES_S"
        | "PEBBLES_M"
        | "PEBBLES_L"
        | "PEBBLES_XL"
        | "SNACKPACK_CHOCOLATE"
        | "SNACKPACK_PISTACHIO"
        | "SNACKPACK_RASPBERRY"
        | "SNACKPACK_STRAWBERRY"
        | "SNACKPACK_VANILLA" => 10,
        // Legacy Prosperity 3 products retained for cross-version reference
        "RAINFOREST_RESIN" => 50,
        "KELP" => 50,
        "SQUID_INK" => 50,
        "CROISSANTS" => 250,
        "JAMS" => 350,
        "DJEMBES" => 60,
        "PICNIC_BASKET1" => 60,
        "PICNIC_BASKET2" => 100,
        "VOLCANIC_ROCK" => 400,
        "VOLCANIC_ROCK_VOUCHER_9500" => 200,
        "VOLCANIC_ROCK_VOUCHER_9750" => 200,
        "VOLCANIC_ROCK_VOUCHER_10000" => 200,
        "VOLCANIC_ROCK_VOUCHER_10250" => 200,
        "VOLCANIC_ROCK_VOUCHER_10500" => 200,
        "MAGNIFICENT_MACARONS" => 75,
        _ => 0,
    }
}

struct MatchingContext<'a> {
    bids: &'a mut [BookLevel],
    asks: &'a mut [BookLevel],
    market_trades: &'a [crate::model::MarketTrade],
    position: &'a mut IndexMap<String, i64>,
    cash_by_product: &'a mut IndexMap<String, i128>,
    timestamp: i64,
    config: &'a MatchingConfig,
    record_orders: bool,
}

fn match_orders_for_symbol(
    symbol: &str,
    orders: Vec<Order>,
    context: MatchingContext<'_>,
) -> Result<(Vec<Trade>, Vec<Trade>, Vec<Order>)> {
    let MatchingContext {
        bids,
        asks,
        market_trades,
        position,
        cash_by_product,
        timestamp,
        config,
        record_orders,
    } = context;
    let mut own_trades = Vec::new();
    let order_rows = if record_orders {
        orders.clone()
    } else {
        Vec::new()
    };
    let mut record_fill =
        |price: i64, signed_quantity: i64, buyer: &str, seller: &str| -> Result<()> {
            let price =
                slippage_adjusted_price(price, signed_quantity > 0, config.price_slippage_bps)?;
            own_trades.push(Trade {
                symbol: symbol.to_owned(),
                price,
                quantity: signed_quantity.abs(),
                buyer: buyer.to_owned(),
                seller: seller.to_owned(),
                timestamp,
            });
            *position.entry(symbol.to_owned()).or_insert(0) += signed_quantity;
            // Both inputs are integer ticks. Keep cash exact across offsetting fills.
            *cash_by_product.entry(symbol.to_owned()).or_insert(0) -=
                i128::from(price) * i128::from(signed_quantity);
            Ok(())
        };
    // Better prices have priority over the order in which the strategy built its list.
    let mut orders = orders;
    orders.sort_by(|a, b| match (a.quantity > 0, b.quantity > 0) {
        (true, true) => b.price.cmp(&a.price),
        (false, false) => a.price.cmp(&b.price),
        _ => b.quantity.cmp(&a.quantity),
    });
    let best_bid = bids
        .iter()
        .filter(|level| level.volume > 0)
        .map(|level| level.price)
        .max();
    let best_ask = asks
        .iter()
        .filter(|level| level.volume > 0)
        .map(|level| level.price)
        .min();
    let mut market_available: Vec<Trade> = market_trades
        .iter()
        .filter(|trade| !market_trade_duplicates_touch(trade, best_bid, best_ask))
        .map(|trade| Trade {
            quantity: queue_penetration_available(trade.quantity, config.queue_penetration),
            timestamp,
            ..trade.clone()
        })
        .collect();
    let mut buy_queue_remaining: HashMap<i64, i64> = bids
        .iter()
        .filter(|level| level.volume > 0)
        .map(|level| (level.price, level.volume))
        .collect();
    let mut sell_queue_remaining: HashMap<i64, i64> = asks
        .iter()
        .filter(|level| level.volume > 0)
        .map(|level| (level.price, level.volume))
        .collect();

    for order in orders {
        let mut remaining = order.quantity;
        if remaining > 0 {
            for level in asks.iter_mut() {
                if remaining <= 0 {
                    break;
                }
                if level.price > order.price || level.volume <= 0 {
                    continue;
                }
                let fill = remaining.min(level.volume);
                record_fill(level.price, fill, "SUBMISSION", "")?;
                level.volume -= fill;
                remaining -= fill;
            }
        } else if remaining < 0 {
            for level in bids.iter_mut() {
                if remaining >= 0 {
                    break;
                }
                if level.price < order.price || level.volume <= 0 {
                    continue;
                }
                let fill = (-remaining).min(level.volume);
                record_fill(level.price, -fill, "", "SUBMISSION")?;
                level.volume -= fill;
                remaining += fill;
            }
        }

        if remaining != 0 && !config.mode_is_none() {
            for trade in &mut market_available {
                if remaining == 0 {
                    break;
                }
                if trade.quantity <= 0 {
                    continue;
                }
                if !eligible_trade_price(
                    order.price,
                    trade.price,
                    remaining,
                    &config.trade_match_mode,
                ) {
                    continue;
                }
                let queue = if remaining > 0 {
                    &mut buy_queue_remaining
                } else {
                    &mut sell_queue_remaining
                };
                if trade.price == order.price
                    && let Some(ahead) = queue.get_mut(&order.price)
                {
                    let consumed = trade.quantity.min(*ahead);
                    trade.quantity -= consumed;
                    *ahead -= consumed;
                }
                if trade.quantity <= 0 {
                    continue;
                }

                let fill = remaining.abs().min(trade.quantity);
                if remaining > 0 {
                    record_fill(order.price, fill, "SUBMISSION", &trade.seller)?;
                    remaining -= fill;
                } else {
                    record_fill(order.price, -fill, &trade.buyer, "SUBMISSION")?;
                    remaining += fill;
                }
                trade.quantity -= fill;
            }
        }
    }

    let remaining_market = market_available
        .into_iter()
        .filter(|trade| trade.quantity > 0)
        .collect();
    Ok((own_trades, remaining_market, order_rows))
}

fn market_trade_duplicates_touch(
    trade: &crate::model::MarketTrade,
    best_bid: Option<i64>,
    best_ask: Option<i64>,
) -> bool {
    if trade.buyer == "SUBMISSION"
        && let Some(best_ask) = best_ask
        && trade.price >= best_ask
    {
        return true;
    }
    if trade.seller == "SUBMISSION"
        && let Some(best_bid) = best_bid
        && trade.price <= best_bid
    {
        return true;
    }
    false
}

fn queue_penetration_available(quantity: i64, queue_penetration: f64) -> i64 {
    if quantity <= 0 || queue_penetration <= 0.0 {
        return 0;
    }
    if queue_penetration == 1.0 {
        return quantity;
    }
    python_round_to_i64(quantity as f64 * queue_penetration).clamp(1, quantity)
}

fn eligible_trade_price(order_price: i64, trade_price: i64, quantity: i64, mode: &str) -> bool {
    if mode == "none" {
        return false;
    }
    if quantity > 0 {
        if mode == "all" {
            return trade_price <= order_price;
        }
        return trade_price < order_price;
    }
    if quantity < 0 {
        if mode == "all" {
            return trade_price >= order_price;
        }
        return trade_price > order_price;
    }
    false
}

fn slippage_adjusted_price(price: i64, is_buy: bool, bps: f64) -> Result<i64> {
    if bps <= 0.0 {
        return Ok(price);
    }
    let factor = 1.0 + (bps / 10_000.0);
    let adjusted = if is_buy {
        price as f64 * factor
    } else {
        price as f64 / factor
    };
    // The first positive value outside i64 is exactly representable as a float.
    if !(i64::MIN as f64..-(i64::MIN as f64)).contains(&adjusted) {
        bail!("slippage-adjusted price exceeds the supported range for {price}");
    }
    Ok(python_round_to_i64(adjusted))
}

fn python_round_to_i64(value: f64) -> i64 {
    value.round_ties_even() as i64
}

fn python_round_to_digits(value: f64, digits: i32) -> f64 {
    let factor = 10_f64.powi(digits);
    if value.abs() >= (1u64 << 53) as f64 / factor {
        return value;
    }
    (value * factor).round_ties_even() / factor
}

fn truncate_logs(raw: &str) -> String {
    raw.trim_end().chars().take(LOG_CHAR_LIMIT).collect()
}

#[derive(Default)]
struct ReplayLog {
    activity: Vec<String>,
    sandbox: Vec<Value>,
    trades: Vec<Value>,
    timeline: Vec<Value>,
    pnl: Vec<Value>,
    pnl_csv: Vec<String>,
    trades_csv: Vec<String>,
}

impl ReplayLog {
    fn finish(
        self,
        metrics: &RunMetrics,
        products: &[String],
        request: &RunRequest,
    ) -> Result<ArtifactSet> {
        let full = request.persist || request.materialize_artifacts;
        let mut output = ArtifactSet::default();
        if full || request.write_metrics {
            output.metrics_json = sorted_json_bytes(&serde_json::to_value(metrics)?)?;
        }
        if full || request.write_bundle {
            // Move the timeline into the bundle. In full mode it holds every order and book.
            let mut bundle = object(vec![
                (
                    "run",
                    json!({
                        "run_id": metrics.run_id, "dataset_id": metrics.dataset_id,
                        "dataset_path": metrics.dataset_path, "trader_path": metrics.trader_path,
                        "day": metrics.day, "matching": metrics.matching, "generated_at": metrics.generated_at,
                    }),
                ),
                ("products", json!(products)),
                ("timeline", Value::Array(self.timeline)),
                ("pnl_series", Value::Array(self.pnl)),
            ]);
            bundle.sort_all_objects();
            output.bundle_json = pretty_json_bytes(&bundle)?;
        }
        if full {
            output.activity_csv = build_lines_bytes(&self.activity);
            output.pnl_by_product_csv = build_lines_bytes(&self.pnl_csv);
            output.trades_csv = build_lines_bytes(&self.trades_csv);
            output.combined_log = build_combined_log(&self.sandbox, &self.activity, &self.trades)?;
        }
        if full || request.write_submission_log {
            output.submission_log = pretty_json_bytes(&object(vec![
                ("submissionId", Value::String(metrics.run_id.clone())),
                ("activitiesLog", Value::String(self.activity.join("\n"))),
                ("logs", Value::Array(self.sandbox)),
                ("tradeHistory", Value::Array(self.trades)),
            ]))?;
        }
        Ok(output)
    }
}

struct TimelineRow<'a> {
    tick: &'a TickSnapshot,
    orders_flat: &'a [Order],
    own_trades_tick: &'a IndexMap<String, Vec<Trade>>,
    market_trades_next: &'a IndexMap<String, Vec<Trade>>,
    position: &'a IndexMap<String, i64>,
    pnl_by_product: &'a IndexMap<String, f64>,
    pnl_total: f64,
    sandbox_log: &'a str,
    algorithm_logs: &'a str,
    conversions: i64,
    trader_data: &'a str,
}

fn build_timeline_row(row: TimelineRow<'_>) -> Value {
    let mut products = serde_json::Map::new();
    for (product, book) in &row.tick.products {
        products.insert(
            product.clone(),
            json!({
                "bids": book.bids,
                "asks": book.asks,
                "mid_price": book.mid_price,
            }),
        );
    }
    let mut timeline = json!({
        "timestamp": row.tick.timestamp,
        "day": row.tick.day,
        "orders": row.orders_flat,
        "own_trades": row.own_trades_tick.values().flatten().collect::<Vec<_>>(),
        "market_trades": row.market_trades_next.values().flatten().collect::<Vec<_>>(),
        "position": row.position,
        "pnl_total": row.pnl_total,
        "pnl_by_product": row.pnl_by_product,
        "sandbox_logs": row.sandbox_log,
        "algorithm_logs": row.algorithm_logs,
        "conversions": row.conversions,
        "trader_data": row.trader_data,
    });
    timeline["products"] = Value::Object(products);
    timeline
}

fn format_activity_row(
    tick: &TickSnapshot,
    product: &str,
    snapshot: Option<&ProductSnapshot>,
    pnl: f64,
) -> String {
    let mut fields = vec![
        tick.day.map(|day| day.to_string()).unwrap_or_default(),
        tick.timestamp.to_string(),
        product.to_owned(),
    ];
    // The exchange format reserves exactly three price/size pairs on each side.
    for levels in [snapshot.map(|s| &s.bids), snapshot.map(|s| &s.asks)] {
        for index in 0..3 {
            if let Some(level) = levels.and_then(|side| side.get(index)) {
                fields.push(level.price.to_string());
                fields.push(level.volume.to_string());
            } else {
                fields.extend([String::new(), String::new()]);
            }
        }
    }
    fields.push(
        snapshot
            .and_then(|row| row.mid_price)
            .map(python_float_string)
            .unwrap_or_default(),
    );
    fields.push(python_float_string(python_round_to_digits(pnl, 6)));
    fields.join(";")
}

fn build_lines_bytes(lines: &[String]) -> Vec<u8> {
    let mut out = lines.join("\n").into_bytes();
    out.push(b'\n');
    out
}

fn build_combined_log(
    sandbox_rows: &[Value],
    activity_rows: &[String],
    trade_history: &[Value],
) -> Result<Vec<u8>> {
    let mut out = b"Sandbox logs:\n".to_vec();
    for row in sandbox_rows {
        serde_json::to_writer_pretty(&mut out, row)?;
        out.push(b'\n');
    }
    out.extend_from_slice(b"\nActivities log:\n");
    out.extend_from_slice(activity_rows.join("\n").as_bytes());
    out.extend_from_slice(b"\n\nTrade History:\n");
    serde_json::to_writer_pretty(&mut out, trade_history)?;
    out.push(b'\n');
    Ok(out)
}

fn write_artifacts(run_dir: &Path, artifacts: &ArtifactSet, request: &RunRequest) -> Result<()> {
    for (name, bytes, selected) in [
        (
            "metrics.json",
            &artifacts.metrics_json,
            request.write_metrics,
        ),
        ("bundle.json", &artifacts.bundle_json, request.write_bundle),
        (
            "submission.log",
            &artifacts.submission_log,
            request.write_submission_log,
        ),
        ("activity.csv", &artifacts.activity_csv, false),
        ("pnl_by_product.csv", &artifacts.pnl_by_product_csv, false),
        ("combined.log", &artifacts.combined_log, false),
        ("trades.csv", &artifacts.trades_csv, false),
    ] {
        if request.persist || selected {
            fs::write(run_dir.join(name), bytes)
                .with_context(|| format!("failed to write {name} in {}", run_dir.display()))?;
        }
    }
    Ok(())
}

fn format_trade_row(trade: &Trade, currency: &str) -> String {
    format!(
        "{};{};{};{};{};{};{}",
        trade.timestamp,
        trade.buyer,
        trade.seller,
        trade.symbol,
        currency,
        trade.price,
        trade.quantity
    )
}

fn trade_history_json(trade: &Trade, day: Option<i64>, currency: &str) -> Value {
    json!({
        "day": day, "timestamp": trade.timestamp, "buyer": trade.buyer, "seller": trade.seller,
        "symbol": trade.symbol, "currency": currency, "price": trade.price, "quantity": trade.quantity,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        BookLevel, MatchingContext, eligible_trade_price, enforce_position_limits,
        market_trade_duplicates_touch, match_orders_for_symbol, project_root,
        queue_penetration_available, run_backtest, slippage_adjusted_price,
    };
    use crate::model::{
        MarketTrade, MatchingConfig, NormalizedDataset, ObservationState, Order, OrderBookLevel,
        ProductSnapshot, RunRequest, TickSnapshot,
    };
    use indexmap::IndexMap;
    use serde_json::Value;
    use std::fs;

    fn order(symbol: &str, price: i64, quantity: i64) -> Order {
        Order {
            symbol: symbol.into(),
            price,
            quantity,
        }
    }

    fn print_at(price: i64, quantity: i64) -> MarketTrade {
        MarketTrade {
            symbol: "TOMATOES".into(),
            price,
            quantity,
            timestamp: 100,
            buyer: "A".into(),
            seller: "B".into(),
        }
    }

    #[test]
    fn run_directory_never_replaces_existing_results() {
        let root = std::env::temp_dir().join(format!(
            "run-root-{}",
            time::OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        for bad in ["", ".", "..", "../other", "a/b", "/tmp", "a\\b"] {
            assert!(super::validate_run_id(bad).is_err());
        }
        super::create_run_dir(&root, "trial").unwrap();
        fs::write(root.join("trial/result"), "first").unwrap();
        assert!(super::create_run_dir(&root, "trial").is_err());
        assert_eq!(
            fs::read_to_string(root.join("trial/result")).unwrap(),
            "first"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_matching_assumptions_are_rejected() {
        let mut cfg = MatchingConfig::default();
        for value in [f64::NAN, f64::INFINITY, -0.1, 1.01] {
            cfg.queue_penetration = value;
            assert!(cfg.validate().is_err());
        }
        cfg.queue_penetration = 0.0;
        cfg.price_slippage_bps = -1.0;
        assert!(cfg.validate().is_err());
        cfg.price_slippage_bps = 0.0;
        cfg.trade_match_mode = "some".into();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn queue_penetration_uses_bankers_rounding() {
        assert_eq!(queue_penetration_available(5, 0.5), 2);
        assert_eq!(queue_penetration_available(3, 0.5), 2);
        assert_eq!(
            queue_penetration_available(9_007_199_254_740_993, 1.0),
            9_007_199_254_740_993
        );
    }

    #[test]
    fn slippage_adjustment_matches_expected_rounding() {
        assert_eq!(slippage_adjusted_price(10005, true, 50.0).unwrap(), 10055);
        assert_eq!(slippage_adjusted_price(10005, false, 50.0).unwrap(), 9955);
        assert!(slippage_adjusted_price(10005, true, f64::MAX).is_err());
    }

    #[test]
    fn worse_mode_requires_a_print_strictly_through_the_limit() {
        for side in [-1, 1] {
            assert!(eligible_trade_price(100, 100, side, "all"));
            assert!(!eligible_trade_price(100, 100, side, "worse"));
            assert!(eligible_trade_price(100, 100 - side, side, "worse"));
            assert!(!eligible_trade_price(100, 100 - side, side, "none"));
        }
    }

    #[test]
    fn duplicated_submission_fills_at_the_touch_are_ignored() {
        let duplicate =
            |trade: &MarketTrade| market_trade_duplicates_touch(trade, Some(100), Some(104));
        let mut sale = print_at(100, 4);
        sale.seller = "SUBMISSION".into();
        assert!(duplicate(&sale));
        sale.price = 101;
        assert!(!duplicate(&sale));

        let mut purchase = print_at(106, 4);
        purchase.buyer = "SUBMISSION".into();
        assert!(duplicate(&purchase));
    }

    #[test]
    fn better_prices_get_first_claim_on_a_print_and_cash_balances() {
        for side in [1, -1] {
            let sym = "TOMATOES";
            let orders = [100, 100 + side].map(|price| order(sym, price, 3 * side));
            let prints = [print_at(100, 4)];
            let mut position = IndexMap::new();
            let mut cash = IndexMap::new();
            let (fills, rest, _) = match_orders_for_symbol(
                sym,
                orders.to_vec(),
                MatchingContext {
                    bids: &mut [],
                    asks: &mut [],
                    market_trades: &prints,
                    position: &mut position,
                    cash_by_product: &mut cash,
                    timestamp: 100,
                    config: &MatchingConfig::default(),
                    record_orders: false,
                },
            )
            .unwrap();
            assert_eq!(fills.len(), 2);
            assert_eq!((fills[0].price, fills[0].quantity), (100 + side, 3));
            assert_eq!(fills[1].quantity, 1);
            assert!(rest.is_empty());
            assert_eq!(position[sym], 4 * side);
            assert_eq!(cash[sym], i128::from(-side * (400 + 3 * side)));
        }
    }

    #[test]
    fn same_price_market_trade_respects_visible_queue_ahead() {
        let orders = vec![order("TOMATOES", 100, 4)];
        let mut bids = [BookLevel {
            price: 100,
            volume: 5,
        }];
        let market_trades = [print_at(100, 3)];
        let mut position = IndexMap::new();
        let mut cash = IndexMap::new();
        let config = MatchingConfig::default();
        let (own_trades, remaining_market, order_rows) = match_orders_for_symbol(
            "TOMATOES",
            orders,
            MatchingContext {
                bids: &mut bids,
                asks: &mut [],
                market_trades: &market_trades,
                position: &mut position,
                cash_by_product: &mut cash,
                timestamp: 100,
                config: &config,
                record_orders: true,
            },
        )
        .unwrap();

        assert!(own_trades.is_empty());
        assert!(remaining_market.is_empty());
        assert_eq!(order_rows.len(), 1);
        assert_eq!(order_rows[0].quantity, 4);
    }

    #[test]
    fn limits_apply_to_each_side_before_netting() {
        for (symbol, position, quantity, accepted) in [
            ("EMERALDS", 75, 5, true),
            ("EMERALDS", 75, 6, false),
            ("TOMATOES", -75, -5, true),
            ("TOMATOES", -75, -6, false),
            ("PEBBLES_XL", 0, 10, true),
            ("SNACKPACK_VANILLA", 0, 11, false),
            ("UNRECOGNIZED", 0, 1, false),
        ] {
            let positions = IndexMap::from([(symbol.into(), position)]);
            let orders = vec![
                order(symbol, 100, quantity),
                order(symbol, 100 + quantity.signum(), -quantity),
            ];
            let (filtered, messages) =
                enforce_position_limits(&positions, IndexMap::from([(symbol.into(), orders)]));
            assert_eq!(
                filtered.contains_key(symbol),
                accepted,
                "{symbol} {quantity}"
            );
            assert_eq!(messages.is_empty(), accepted);
        }
    }

    #[test]
    fn impossible_orders_do_not_overflow_position_checks() {
        for quantity in [i64::MIN, i64::MAX] {
            let orders = vec![order("EMERALDS", 10000, quantity); 2];
            let (filtered, messages) = enforce_position_limits(
                &IndexMap::new(),
                IndexMap::from([("EMERALDS".into(), orders)]),
            );
            assert!(filtered.is_empty());
            assert_eq!(messages.len(), 1);
        }
    }

    fn tutorial_run(name: &str) -> RunRequest {
        let output_root =
            std::env::temp_dir().join(format!("runner-{name}-{}", std::process::id()));
        fs::create_dir(&output_root).unwrap();
        RunRequest {
            trader_file: project_root().join("tests/fixtures/smoke_trader.py"),
            dataset_file: project_root().join("datasets/tutorial/prices_round_0_day_-1.csv"),
            dataset_override: None,
            day: Some(-1),
            matching: MatchingConfig::default(),
            run_id: Some(name.into()),
            output_root,
            persist: false,
            write_metrics: true,
            write_bundle: false,
            write_submission_log: true,
            materialize_artifacts: false,
            metadata_overrides: Default::default(),
        }
    }

    #[test]
    fn log_only_mode_writes_submission_log_and_metrics() {
        let request = tutorial_run("log-only");
        let output = run_backtest(&request).expect("backtest should succeed");

        assert!(output.run_dir.join("metrics.json").is_file());
        let log: Value =
            serde_json::from_slice(&fs::read(output.run_dir.join("submission.log")).unwrap())
                .unwrap();
        let trades = log["tradeHistory"].as_array().unwrap();
        assert!(!trades.is_empty());
        assert!(trades.iter().all(|trade| trade["currency"] == "XIRECS"));
        fs::remove_dir_all(request.output_root).unwrap();
    }

    #[test]
    fn carry_preserves_inventory_and_last_midpoint_across_days() {
        let mut request = tutorial_run("carry");
        let trader_file = request.output_root.join("carry_probe_trader.py");
        fs::write(
            &trader_file,
            r#"from datamodel import Order, TradingState

class Trader:
    def run(self, state: TradingState):
        assert state.listings["EMERALDS"].denomination == "XIRECS"
        seen = int(state.position.get("EMERALDS", 0))
        print(f"seen={seen}")
        orders = {}
        if seen == 0:
            orders["EMERALDS"] = [Order("EMERALDS", 10000, 1)]
        return orders, 0, ""
"#,
        )
        .expect("temp trader file should be written");

        let tick = |day, mid_price| TickSnapshot {
            timestamp: 0,
            day: Some(day),
            products: IndexMap::from([(
                "EMERALDS".into(),
                ProductSnapshot {
                    product: "EMERALDS".into(),
                    bids: vec![OrderBookLevel {
                        price: 9999,
                        volume: 1,
                    }],
                    asks: vec![OrderBookLevel {
                        price: 10000,
                        volume: 1,
                    }],
                    mid_price,
                },
            )]),
            market_trades: IndexMap::new(),
            observations: ObservationState::default(),
        };
        request.dataset_override = Some(NormalizedDataset {
            schema_version: "test".into(),
            competition_version: "test".into(),
            dataset_id: "carry-test".into(),
            source: "test".into(),
            products: vec!["EMERALDS".into()],
            metadata: IndexMap::new(),
            ticks: vec![tick(-2, Some(9999.5)), tick(-1, None)],
        });
        request.trader_file = trader_file;
        request.day = None;
        request.write_bundle = true;
        request.materialize_artifacts = true;

        let output = run_backtest(&request).expect("carry backtest should succeed");
        let bundle: Value = serde_json::from_slice(&output.artifacts.unwrap().bundle_json).unwrap();
        let timeline = &bundle["timeline"];
        assert_eq!(output.metrics.final_pnl_total, -0.5);
        assert_eq!(timeline[0]["algorithm_logs"], "seen=0");
        assert_eq!(timeline[1]["algorithm_logs"], "seen=1");
        assert_eq!(timeline[1]["position"]["EMERALDS"], 1);
        assert_eq!(timeline[1]["day"], -1);
        assert!(output.run_dir.join("bundle.json").is_file());
        assert!(!output.run_dir.join("trades.csv").exists());
        fs::remove_dir_all(request.output_root).unwrap();
    }
}
