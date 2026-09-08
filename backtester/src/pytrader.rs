use std::ffi::CString;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use pyo3::ffi::c_str;
use pyo3::prelude::*;
use pyo3::sync::{MutexExt, PyOnceLock};
use pyo3::types::{PyDict, PyList, PyModule, PyTuple};

use crate::model::{Order, TickSnapshot, Trade};

const PY_HELPER: &str = r#"
import importlib.util
import io
from operator import index
from pathlib import Path
import sys
from contextlib import contextmanager, redirect_stdout

from engine import datamodel
from engine.datamodel import ConversionObservation, Listing, Observation, OrderDepth, Trade, TradingState


@contextmanager
def trader_imports(module, paths, local_modules):
    # Imports can occur in Trader.run as well as at the top of the strategy.
    old_path = sys.path
    missing = object()
    bindings = {**local_modules, "datamodel": datamodel, module.__name__: module}
    saved = {key: sys.modules.get(key, missing) for key in bindings}
    sys.path = [*paths, *old_path]
    sys.modules.update(bindings)
    before = set(sys.modules)
    try:
        yield
    finally:
        sys.path = old_path
        # Each replay gets its own strategy helpers, even when filenames match.
        for key in sys.modules.keys() - before:
            origin = getattr(sys.modules.get(key), "__file__", None)
            if origin and any(Path(origin).is_relative_to(root) for root in paths):
                local_modules[key] = sys.modules.pop(key)
        for key, previous in saved.items():
            if previous is missing:
                sys.modules.pop(key, None)
            else:
                sys.modules[key] = previous


def load_trader_instance(module_name, trader_file, paths):
    spec = importlib.util.spec_from_file_location(module_name, trader_file)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Cannot load trader file: {trader_file}")

    module = importlib.util.module_from_spec(spec)
    local_modules = {}
    with trader_imports(module, paths, local_modules):
        # Rapid edits can leave same-size bytecode looking current for a second.
        with open(trader_file, "rb") as source:
            exec(compile(source.read(), trader_file, "exec"), module.__dict__)
        if not hasattr(module, "Trader"):
            raise RuntimeError("Trader file does not define a Trader class")
        return module.Trader(), module, paths, local_modules


def _build_order_depths(payload):
    order_depths = {}
    for symbol, rows in payload.items():
        buy_rows, sell_rows = rows
        depth = OrderDepth()
        depth.buy_orders = {int(price): int(volume) for price, volume in buy_rows}
        depth.sell_orders = {int(price): int(volume) for price, volume in sell_rows}
        order_depths[str(symbol)] = depth
    return order_depths


def _build_trade_dict(payload):
    out = {}
    for symbol, rows in payload.items():
        out[str(symbol)] = [
            Trade(str(trade_symbol), int(price), int(quantity), str(buyer), str(seller), int(timestamp))
            for trade_symbol, price, quantity, buyer, seller, timestamp in rows
        ]
    return out


def _build_conversion_observations(payload):
    return {
        str(product): ConversionObservation(
            float(values[0]),
            float(values[1]),
            float(values[2]),
            float(values[3]),
            float(values[4]),
            float(values[5]),
            float(values[6]),
        )
        for product, values in payload.items()
    }


def _build_state(
    trader_data,
    timestamp,
    listing_symbols,
    currency,
    order_depth_payload,
    own_trade_payload,
    market_trade_payload,
    position_payload,
    plain_obs_payload,
    conversion_payload,
):
    listings = {str(product): Listing(str(product), str(product), currency) for product in listing_symbols}
    order_depths = _build_order_depths(order_depth_payload)
    own_trades = _build_trade_dict(own_trade_payload)
    market_trades = _build_trade_dict(market_trade_payload)
    position = {str(product): int(qty) for product, qty in position_payload}
    plain = {str(product): int(value) for product, value in plain_obs_payload}
    observations = Observation(
        plainValueObservations=plain,
        conversionObservations=_build_conversion_observations(conversion_payload),
    )
    return TradingState(
        str(trader_data),
        int(timestamp),
        listings,
        order_depths,
        own_trades,
        market_trades,
        position,
        observations,
    )


def _normalize_orders(raw_orders):
    if not isinstance(raw_orders, dict):
        raise RuntimeError(f"Trader.run returned non-dict orders: {type(raw_orders)}")

    normalized = {}
    for symbol, orders in raw_orders.items():
        if orders is None:
            continue
        if not isinstance(symbol, str):
            raise RuntimeError("Orders dictionary keys must be strings")
        if not isinstance(orders, list):
            raise RuntimeError(f"Orders for {symbol} are not a list")

        normalized_orders = []
        for order in orders:
            if isinstance(order, (tuple, list)) and len(order) == 3:
                product, price, quantity = order
            else:
                product, price, quantity = order.symbol, order.price, order.quantity
            if product != symbol:
                raise ValueError(f"Order for {product} in {symbol} book")
            # __index__ accepts integer scalar types without truncating fractional orders.
            normalized_orders.append((symbol, index(price), index(quantity)))

        normalized[symbol] = normalized_orders

    return normalized


def _normalize_run_output(output):
    if isinstance(output, tuple):
        if len(output) == 3:
            orders, conversions, trader_data = output
        elif len(output) == 2:
            orders, trader_data = output
            conversions = 0
        elif len(output) == 1:
            orders = output[0]
            conversions = 0
            trader_data = ""
        else:
            raise RuntimeError("Trader.run returned tuple with unsupported length")
    else:
        orders = output
        conversions = 0
        trader_data = ""

    return _normalize_orders(orders), index(conversions), str(trader_data)


def invoke_trader_on_payload(
    loaded,
    trader_data,
    timestamp,
    listing_symbols,
    currency,
    order_depth_payload,
    own_trade_payload,
    market_trade_payload,
    position_payload,
    plain_obs_payload,
    conversion_payload,
):
    state = _build_state(
        trader_data,
        timestamp,
        listing_symbols,
        currency,
        order_depth_payload,
        own_trade_payload,
        market_trade_payload,
        position_payload,
        plain_obs_payload,
        conversion_payload,
    )
    captured_stdout = io.StringIO()
    trader, module, paths, local_modules = loaded
    with trader_imports(module, paths, local_modules), redirect_stdout(captured_stdout):
        output = trader.run(state)
    orders, conversions, next_trader_data = _normalize_run_output(output)
    return orders, conversions, next_trader_data, captured_stdout.getvalue()
"#;

const DATAMODEL_SOURCE: &str = r#"
from __future__ import annotations

import json
from json import JSONEncoder
from typing import Dict, List, Optional

Time = int
Symbol = str
Product = str
Position = int
UserId = str
ObservationValue = int


class Listing:
    def __init__(self, symbol: Symbol, product: Product, denomination: Product):
        self.symbol = symbol
        self.product = product
        self.denomination = denomination


class ConversionObservation:
    def __init__(
        self,
        bidPrice: float,
        askPrice: float,
        transportFees: float,
        exportTariff: float,
        importTariff: float,
        sugarPrice: float,
        sunlightIndex: float,
    ):
        self.bidPrice = bidPrice
        self.askPrice = askPrice
        self.transportFees = transportFees
        self.exportTariff = exportTariff
        self.importTariff = importTariff
        self.sugarPrice = sugarPrice
        self.sunlightIndex = sunlightIndex


class Observation:
    def __init__(
        self,
        plainValueObservations: Optional[Dict[Product, ObservationValue]] = None,
        conversionObservations: Optional[Dict[Product, ConversionObservation]] = None,
    ) -> None:
        self.plainValueObservations = plainValueObservations or {}
        self.conversionObservations = conversionObservations or {}


class Order:
    def __init__(self, symbol: Symbol, price: int, quantity: int) -> None:
        self.symbol = symbol
        self.price = price
        self.quantity = quantity

    def __repr__(self) -> str:
        return f"Order({self.symbol}, {self.price}, {self.quantity})"


class OrderDepth:
    def __init__(self):
        self.buy_orders: Dict[int, int] = {}
        self.sell_orders: Dict[int, int] = {}


class Trade:
    def __init__(
        self,
        symbol: Symbol,
        price: int,
        quantity: int,
        buyer: Optional[UserId] = None,
        seller: Optional[UserId] = None,
        timestamp: int = 0,
    ) -> None:
        self.symbol = symbol
        self.price = price
        self.quantity = quantity
        self.buyer = buyer
        self.seller = seller
        self.timestamp = timestamp

    def __repr__(self) -> str:
        return (
            f"Trade({self.symbol}, {self.price}, {self.quantity}, "
            f"{self.buyer}, {self.seller}, {self.timestamp})"
        )


class TradingState:
    def __init__(
        self,
        traderData: str,
        timestamp: Time,
        listings: Dict[Symbol, Listing],
        order_depths: Dict[Symbol, OrderDepth],
        own_trades: Dict[Symbol, List[Trade]],
        market_trades: Dict[Symbol, List[Trade]],
        position: Dict[Product, Position],
        observations: Observation,
    ):
        self.traderData = traderData
        self.timestamp = timestamp
        self.listings = listings
        self.order_depths = order_depths
        self.own_trades = own_trades
        self.market_trades = market_trades
        self.position = position
        self.observations = observations

    def toJSON(self) -> str:
        return json.dumps(self, default=lambda o: o.__dict__, sort_keys=True)


class ProsperityEncoder(JSONEncoder):
    def default(self, o):
        return o.__dict__
"#;

pub struct TraderInvocation<'a> {
    pub trader_data: &'a str,
    pub tick: &'a TickSnapshot,
    pub own_trades_prev: &'a IndexMap<String, Vec<Trade>>,
    pub market_trades_prev: &'a IndexMap<String, Vec<Trade>>,
    pub position: &'a IndexMap<String, i64>,
}

pub struct TraderRunResult {
    pub orders_by_symbol: IndexMap<String, Vec<Order>>,
    pub conversions: i64,
    pub trader_data: String,
    pub stdout: String,
}

// Python can release the GIL during imports or a call to run(). The module
// bindings and stdout redirection must stay together across those releases.
static TRADER_CALL: Mutex<()> = Mutex::new(());
static HELPER: PyOnceLock<Py<PyModule>> = PyOnceLock::new();

pub struct PythonTrader {
    trader: Py<PyAny>,
    invoke_fn: Py<PyAny>,
    pub(crate) currency: &'static str,
}

impl PythonTrader {
    pub fn new(workspace_root: &Path, trader_file: &Path) -> Result<Self> {
        Python::attach(|py| -> Result<Self> {
            let _guard = TRADER_CALL
                .lock_py_attached(py)
                .map_err(|_| anyhow::anyhow!("trader lock poisoned"))?;
            let helper = HELPER
                .get_or_try_init(py, || -> Result<_> {
                    install_datamodel(py)?;
                    let helper_code = CString::new(PY_HELPER)?;
                    Ok(PyModule::from_code(
                        py,
                        helper_code.as_c_str(),
                        c_str!("rust_backtester_helper.py"),
                        c_str!("rust_backtester_helper"),
                    )?
                    .unbind())
                })?
                .bind(py);
            let trader_dir = trader_file.parent().unwrap_or(workspace_root);
            let module_name = format!(
                "user_trader_{}",
                safe_filename(
                    trader_file
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or("trader")
                )
            );
            let trader_path = trader_file.to_string_lossy().to_string();
            let trader = helper.getattr("load_trader_instance")?.call1((
                module_name,
                trader_path,
                (
                    trader_dir.to_string_lossy(),
                    workspace_root.to_string_lossy(),
                ),
            ))?;
            let invoke_fn = helper.getattr("invoke_trader_on_payload")?;

            Ok(Self {
                trader: trader.unbind(),
                invoke_fn: invoke_fn.unbind(),
                currency: "XIRECS",
            })
        })
    }

    pub fn run_tick(&mut self, input: &TraderInvocation<'_>) -> Result<TraderRunResult> {
        Python::attach(|py| -> Result<TraderRunResult> {
            let _guard = TRADER_CALL
                .lock_py_attached(py)
                .map_err(|_| anyhow::anyhow!("trader lock poisoned"))?;
            let listing_symbols = PyList::new(py, input.tick.products.keys())?;
            let order_depth_payload = build_order_depth_payload(py, input.tick)?;
            let own_trade_payload = build_trade_payload(py, input.own_trades_prev)?;
            let market_trade_payload = build_trade_payload(py, input.market_trades_prev)?;
            let position_payload = PyList::new(py, input.position.iter())?;
            let plain_obs_payload = PyList::new(py, input.tick.observations.plain.iter())?;
            let conversion_payload = build_conversion_payload(py, input.tick)?;

            let output_and_stdout = self.invoke_fn.bind(py).call1((
                self.trader.bind(py),
                input.trader_data,
                input.tick.timestamp,
                listing_symbols,
                self.currency,
                order_depth_payload,
                own_trade_payload,
                market_trade_payload,
                position_payload,
                plain_obs_payload,
                conversion_payload,
            ))?;

            let tuple = output_and_stdout.cast::<PyTuple>().map_err(|_| {
                anyhow::anyhow!("invoke_trader_on_payload returned non-tuple payload")
            })?;
            let orders_obj = tuple.get_item(0)?;
            let conversions = tuple.get_item(1)?.extract::<i64>()?;
            let trader_data = tuple
                .get_item(2)?
                .str()?
                .to_str()
                .context("traderData could not be converted to utf-8")?
                .to_string();
            let stdout = tuple
                .get_item(3)?
                .str()?
                .to_str()
                .context("stdout could not be converted to utf-8")?
                .to_string();

            Ok(TraderRunResult {
                orders_by_symbol: extract_orders(orders_obj)?,
                conversions,
                trader_data,
                stdout,
            })
        })
    }
}

fn install_datamodel(py: Python<'_>) -> Result<()> {
    let datamodel_code = CString::new(DATAMODEL_SOURCE)?;
    let datamodel_module = PyModule::from_code(
        py,
        datamodel_code.as_c_str(),
        c_str!("datamodel.py"),
        c_str!("engine.datamodel"),
    )?;
    let engine_module = PyModule::new(py, "engine")?;
    engine_module.setattr("datamodel", datamodel_module.clone())?;

    let sys = py.import("sys")?;
    let modules = sys.getattr("modules")?;
    modules.set_item("engine", engine_module)?;
    modules.set_item("engine.datamodel", datamodel_module.clone())?;

    Ok(())
}

fn build_order_depth_payload<'py>(
    py: Python<'py>,
    tick: &TickSnapshot,
) -> Result<Bound<'py, PyDict>> {
    let payload = PyDict::new(py);
    for (product, snapshot) in &tick.products {
        let buy_levels = PyList::new(
            py,
            snapshot
                .bids
                .iter()
                .map(|level| (level.price, level.volume)),
        )?;
        let sell_levels = PyList::new(
            py,
            snapshot
                .asks
                .iter()
                .map(|level| (level.price, -level.volume)),
        )?;
        payload.set_item(product, (buy_levels, sell_levels))?;
    }
    Ok(payload)
}

fn build_trade_payload<'py>(
    py: Python<'py>,
    trades: &IndexMap<String, Vec<Trade>>,
) -> Result<Bound<'py, PyDict>> {
    let payload = PyDict::new(py);
    for (symbol, rows) in trades {
        let list = PyList::new(
            py,
            rows.iter().map(|trade| {
                (
                    trade.symbol.clone(),
                    trade.price,
                    trade.quantity,
                    trade.buyer.clone(),
                    trade.seller.clone(),
                    trade.timestamp,
                )
            }),
        )?;
        payload.set_item(symbol, list)?;
    }
    Ok(payload)
}

fn build_conversion_payload<'py>(
    py: Python<'py>,
    tick: &TickSnapshot,
) -> Result<Bound<'py, PyDict>> {
    let payload = PyDict::new(py);
    for (product, values) in &tick.observations.conversion {
        payload.set_item(
            product,
            (
                values.get("bidPrice").copied().unwrap_or(0.0),
                values.get("askPrice").copied().unwrap_or(0.0),
                values.get("transportFees").copied().unwrap_or(0.0),
                values.get("exportTariff").copied().unwrap_or(0.0),
                values.get("importTariff").copied().unwrap_or(0.0),
                values.get("sugarPrice").copied().unwrap_or(0.0),
                values.get("sunlightIndex").copied().unwrap_or(0.0),
            ),
        )?;
    }
    Ok(payload)
}

fn extract_orders(raw_orders: Bound<'_, PyAny>) -> Result<IndexMap<String, Vec<Order>>> {
    let orders_dict = raw_orders
        .cast::<PyDict>()
        .map_err(|_| anyhow::anyhow!("normalized orders payload is not a dict"))?;
    let mut normalized = IndexMap::new();
    for (symbol_obj, rows_obj) in orders_dict.iter() {
        let symbol = symbol_obj.extract::<String>()?;
        let rows = rows_obj
            .cast::<PyList>()
            .map_err(|_| anyhow::anyhow!("normalized orders for {symbol} are not a list"))?;
        let mut product_orders = Vec::with_capacity(rows.len());
        for row in rows.iter() {
            let tuple = row
                .cast::<PyTuple>()
                .map_err(|_| anyhow::anyhow!("normalized order row for {symbol} is not a tuple"))?;
            if tuple.len() != 3 {
                bail!("normalized order row for {symbol} has unexpected length");
            }
            product_orders.push(Order {
                symbol: tuple.get_item(0)?.extract::<String>()?,
                price: tuple.get_item(1)?.extract::<i64>()?,
                quantity: tuple.get_item(2)?.extract::<i64>()?,
            });
        }
        normalized.insert(symbol, product_orders);
    }
    Ok(normalized)
}

fn safe_filename(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_traders_keep_their_imports_and_output() -> Result<()> {
        let root = std::env::temp_dir().join(format!("parallel-traders-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let source = r#"import time
time.sleep(0.01)
from datamodel import TradingState

class Trader:
    def run(self, state):
        print(state.traderData)
        time.sleep(0.01)
        from datamodel import Order
        assert isinstance(state, TradingState)
        from strategy_helper import tag
        print(tag)
        return {}, 0, ""
"#;
        let start = std::sync::Barrier::new(2);
        let run = |tag: &str| -> Result<()> {
            let folder = root.join(tag);
            std::fs::create_dir_all(&folder)?;
            let file = folder.join("trader.py");
            std::fs::write(&file, source)?;
            std::fs::write(folder.join("strategy_helper.py"), format!("tag = '{tag}'"))?;
            start.wait();
            let mut trader = PythonTrader::new(&root, &file)?;
            let tick = serde_json::from_str(r#"{"timestamp":0,"products":{}}"#)?;
            let output = trader.run_tick(&TraderInvocation {
                trader_data: tag,
                tick: &tick,
                own_trades_prev: &IndexMap::new(),
                market_trades_prev: &IndexMap::new(),
                position: &IndexMap::new(),
            })?;
            assert_eq!(output.stdout, format!("{tag}\n{tag}\n"));
            Ok(())
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(|| run("first"));
            let second = run("second");
            first.join().unwrap().and(second)
        })?;
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
