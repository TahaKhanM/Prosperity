use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use indexmap::IndexMap;
use serde_json::Value;

use crate::jsonfmt::{object, pretty_json_bytes};
use crate::model::{
    MatchingConfig, MetadataOverrides, NormalizedDataset, RunRequest, load_dataset,
    materialize_submission_json_if_missing,
};
use crate::runner::{default_output_root, display_path, project_root, run_backtest};

#[derive(Debug, Parser)]
#[command(
    name = "rust_backtester",
    about = "Rust IMC Prosperity backtester",
    version
)]
struct Args {
    #[arg(long)]
    trader: PathBuf,
    #[arg(long)]
    dataset: String,
    #[arg(long, allow_negative_numbers = true)]
    day: Option<i64>,
    #[arg(long = "run-id")]
    run_id: Option<String>,
    #[arg(long = "trade-match-mode", default_value = "all")]
    trade_match_mode: String,
    #[arg(long = "queue-penetration", default_value_t = 1.0)]
    queue_penetration: f64,
    #[arg(long = "price-slippage-bps", default_value_t = 0.0)]
    price_slippage_bps: f64,
    #[arg(long = "output-root")]
    output_root: Option<PathBuf>,
    #[arg(long, default_value_t = false)]
    persist: bool,
    #[arg(long, alias = "carry-state", default_value_t = false)]
    carry: bool,
    #[arg(long, default_value_t = false)]
    flat: bool,
    #[arg(long = "artifact-mode", value_enum)]
    artifact_mode: Option<ArtifactMode>,
    #[arg(long, value_enum, default_value_t = ProductDisplayMode::Summary)]
    products: ProductDisplayMode,
}

pub fn run() -> Result<()> {
    let args = Args::parse();
    let trader = resolve_trader(&args.trader)?;
    let dataset = resolve_dataset_input(Some(&args.dataset))?;
    let output_root = args.output_root.clone().unwrap_or_else(default_output_root);

    let (run_id_seed, plans) = build_run_plan(
        &dataset.roots,
        args.day,
        args.run_id.as_deref(),
        dataset.exclude_submission_when_day_filtered,
        args.carry,
    )?;
    crate::runner::validate_run_id(&run_id_seed)?;
    let flat_layout = args.flat && plans.len() > 1;
    let flat_dir = if flat_layout {
        Some(output_root.join(&run_id_seed))
    } else {
        None
    };
    let mut rows = Vec::with_capacity(plans.len());
    let mut combined_logs = Vec::with_capacity(plans.len());
    let matching = MatchingConfig {
        trade_match_mode: args.trade_match_mode.clone(),
        queue_penetration: args.queue_penetration,
        price_slippage_bps: args.price_slippage_bps,
    };
    matching.validate()?;
    if flat_layout {
        crate::runner::create_run_dir(&output_root, &run_id_seed)?;
    }
    let artifact_mode = resolve_artifact_mode(&args);
    let persist = artifact_mode == ArtifactMode::Full;

    for plan in plans {
        let output = run_backtest(&RunRequest {
            trader_file: trader.path.clone(),
            dataset_file: plan.dataset_file,
            dataset_override: plan.dataset_override,
            day: plan.day,
            matching: matching.clone(),
            run_id: Some(plan.run_id),
            output_root: output_root.clone(),
            persist,
            write_metrics: true,
            write_bundle: artifact_mode == ArtifactMode::Diagnostic,
            write_submission_log: artifact_mode == ArtifactMode::Submission,
            materialize_artifacts: false,
            metadata_overrides: plan.metadata_overrides,
        })?;

        let run_dir_label = if let Some(flat_dir) = &flat_dir {
            for entry in fs::read_dir(&output.run_dir)? {
                let file = entry?.path();
                let name = file
                    .file_name()
                    .and_then(|s| s.to_str())
                    .context("invalid artifact name")?;
                fs::rename(
                    &file,
                    flat_dir.join(format!("{}-{name}", plan.artifact_prefix)),
                )?;
            }
            fs::remove_dir(&output.run_dir).with_context(|| {
                format!(
                    "failed to remove temporary child run directory {}",
                    output.run_dir.display()
                )
            })?;
            format!("{}/{}-*", display_path(flat_dir), plan.artifact_prefix)
        } else {
            display_path(&output.run_dir)
        };

        rows.push(SummaryRow {
            dataset: plan.summary_label,
            day: output.metrics.day,
            tick_count: output.metrics.tick_count,
            own_trade_count: output.metrics.own_trade_count,
            final_pnl_total: output.metrics.final_pnl_total,
            final_pnl_by_product: output.metrics.final_pnl_by_product.clone(),
            run_dir: Some(run_dir_label),
        });
        combined_logs.push(output.artifacts.map(|a| a.combined_log).unwrap_or_default());
    }

    let bundle_dir = if let Some(flat_dir) = &flat_dir {
        write_flat_bundle(flat_dir, &trader, &dataset, &rows, &combined_logs)?;
        Some(display_path(flat_dir))
    } else if persist && rows.len() > 1 {
        Some(write_combined_bundle(
            &output_root,
            &run_id_seed,
            &trader,
            &dataset,
            &rows,
            &combined_logs,
        )?)
    } else {
        None
    };

    print_summary(
        &rows,
        &trader,
        &dataset,
        artifact_mode,
        args.products,
        bundle_dir.as_deref(),
        flat_layout,
    );
    Ok(())
}

#[derive(Debug, Clone)]
struct PlannedRun {
    dataset_file: PathBuf,
    dataset_override: Option<NormalizedDataset>,
    day: Option<i64>,
    run_id: String,
    artifact_prefix: String,
    summary_label: String,
    metadata_overrides: MetadataOverrides,
}

#[derive(Debug, Clone)]
struct ResolvedTrader {
    path: PathBuf,
}

#[derive(Debug, Clone)]
struct ResolvedDataset {
    roots: Vec<PathBuf>,
    label: String,
    auto_selected: bool,
    exclude_submission_when_day_filtered: bool,
}

#[derive(Debug)]
struct SummaryRow {
    dataset: String,
    day: Option<i64>,
    tick_count: usize,
    own_trade_count: usize,
    final_pnl_total: f64,
    final_pnl_by_product: IndexMap<String, f64>,
    run_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct ProductMatrixRow {
    product: String,
    values: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
struct ProductMatrix {
    columns: Vec<String>,
    rows: Vec<ProductMatrixRow>,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, ValueEnum)]
enum ProductDisplayMode {
    Off,
    Summary,
    Full,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, ValueEnum)]
enum ArtifactMode {
    None,
    Diagnostic,
    Submission,
    Full,
}

fn resolve_artifact_mode(args: &Args) -> ArtifactMode {
    if let Some(mode) = args.artifact_mode {
        return mode;
    }
    if args.persist {
        return ArtifactMode::Full;
    }
    ArtifactMode::Submission
}

fn build_run_plan(
    dataset_roots: &[PathBuf],
    requested_day: Option<i64>,
    requested_run_id: Option<&str>,
    exclude_submission_when_day_filtered: bool,
    carry_state: bool,
) -> Result<(String, Vec<PlannedRun>)> {
    let mut seen = BTreeSet::new();
    let mut targets = Vec::new();

    for dataset_root in dataset_roots {
        let dataset_files = collect_dataset_files(dataset_root)?;
        let input_is_file = dataset_root.is_file();

        for dataset_file in dataset_files {
            if !seen.insert(dataset_file.clone()) {
                continue;
            }
            if exclude_submission_when_day_filtered
                && requested_day.is_some()
                && is_submission_like_path(&dataset_file)
            {
                continue;
            }
            let dataset = load_dataset(&dataset_file)?;
            let days = collect_requested_days(&dataset, requested_day)
                .with_context(|| format!("invalid day labels in {}", dataset_file.display()))?;
            if days.is_empty() {
                if input_is_file {
                    bail!(
                        "day {} not found in dataset {}",
                        requested_day.unwrap_or_default(),
                        display_path(&dataset_file)
                    );
                }
                continue;
            }
            for day in days {
                targets.push((dataset_file.clone(), day));
            }
        }
    }

    if targets.is_empty() {
        let label = dataset_roots
            .first()
            .map(|path| display_path(path))
            .unwrap_or_else(|| "dataset selection".to_string());
        bail!("no runnable datasets found at {label}");
    }

    targets.sort_by(|(left_path, left_day), (right_path, right_day)| {
        dataset_order_key(left_path, *left_day).cmp(&dataset_order_key(right_path, *right_day))
    });

    let run_id_seed = requested_run_id
        .map(ToOwned::to_owned)
        .unwrap_or_else(default_run_id_seed);
    let plans = if carry_state {
        build_carry_plans(&targets, &run_id_seed)?
    } else {
        build_standard_plans(targets, &run_id_seed)
    };

    let mut prefixes = BTreeSet::new();
    for plan in &plans {
        if !prefixes.insert(&plan.artifact_prefix) {
            bail!(
                "multiple datasets would write {}. Run them separately.",
                plan.artifact_prefix
            );
        }
    }
    Ok((run_id_seed, plans))
}

fn build_standard_plans(
    targets: Vec<(PathBuf, Option<i64>)>,
    run_id_seed: &str,
) -> Vec<PlannedRun> {
    let multiple_runs = targets.len() > 1;
    targets
        .into_iter()
        .map(|(dataset_file, day)| build_single_plan(dataset_file, day, run_id_seed, multiple_runs))
        .collect()
}

fn build_carry_plans(
    targets: &[(PathBuf, Option<i64>)],
    run_id_seed: &str,
) -> Result<Vec<PlannedRun>> {
    let mut plans = Vec::new();
    let mut carry_buffer: Vec<(PathBuf, Option<i64>)> = Vec::new();
    let mut carry_key: Option<String> = None;

    for (dataset_file, day) in targets {
        if is_submission_like_path(dataset_file) {
            flush_carry_buffer(&mut plans, &mut carry_buffer)?;
            carry_key = None;
            plans.push(build_single_plan(dataset_file.clone(), *day, "", false));
            continue;
        }

        let next_key = carry_group_key(dataset_file);
        if !carry_buffer.is_empty() && carry_key.as_ref() != Some(&next_key) {
            flush_carry_buffer(&mut plans, &mut carry_buffer)?;
        }
        carry_key = Some(next_key);
        carry_buffer.push((dataset_file.clone(), *day));
    }
    flush_carry_buffer(&mut plans, &mut carry_buffer)?;

    let multiple_runs = plans.len() > 1;
    for plan in &mut plans {
        plan.run_id = if multiple_runs {
            format!("{run_id_seed}-{}", plan.artifact_prefix)
        } else {
            run_id_seed.to_string()
        };
    }

    Ok(plans)
}

fn flush_carry_buffer(
    plans: &mut Vec<PlannedRun>,
    carry_buffer: &mut Vec<(PathBuf, Option<i64>)>,
) -> Result<()> {
    if carry_buffer.is_empty() {
        return Ok(());
    }

    if carry_buffer.len() == 1 {
        let (dataset_file, day) = carry_buffer
            .pop()
            .expect("carry buffer should have one item");
        plans.push(build_single_plan(dataset_file, day, "", false));
        return Ok(());
    }

    let first_file = carry_buffer[0].0.clone();
    let artifact_prefix = carry_artifact_prefix(&first_file);
    let summary_label = carry_summary_label(&first_file);
    let dataset_override = Some(build_carry_dataset(carry_buffer)?);
    let recorded_dataset_path = Some(carry_recorded_dataset_path(carry_buffer));

    plans.push(PlannedRun {
        dataset_file: first_file,
        dataset_override,
        day: None,
        run_id: String::new(),
        artifact_prefix,
        summary_label,
        metadata_overrides: MetadataOverrides {
            recorded_dataset_path,
            ..Default::default()
        },
    });
    carry_buffer.clear();
    Ok(())
}

fn build_single_plan(
    dataset_file: PathBuf,
    day: Option<i64>,
    run_id_seed: &str,
    multiple_runs: bool,
) -> PlannedRun {
    let artifact_prefix = run_suffix(&dataset_file, day);
    PlannedRun {
        run_id: if multiple_runs {
            format!("{run_id_seed}-{artifact_prefix}")
        } else {
            run_id_seed.to_string()
        },
        dataset_override: None,
        summary_label: short_dataset_label(&dataset_file),
        metadata_overrides: Default::default(),
        dataset_file,
        day,
        artifact_prefix,
    }
}

fn carry_group_key(path: &Path) -> String {
    if is_day_dataset_path(path) {
        return path
            .parent()
            .map(display_path)
            .unwrap_or_else(|| display_path(path));
    }
    display_path(path)
}

fn carry_artifact_prefix(path: &Path) -> String {
    let base = dataset_container_label(path).unwrap_or_else(|| dataset_stem_label(path));
    sanitize_identifier(&format!("{base}-carry"))
}

fn carry_summary_label(path: &Path) -> String {
    format!(
        "{}-carry",
        dataset_container_label(path).unwrap_or_else(|| short_dataset_label(path))
    )
}

fn carry_recorded_dataset_path(targets: &[(PathBuf, Option<i64>)]) -> String {
    let base = carry_group_key(&targets[0].0);
    let day_labels: Vec<String> = targets
        .iter()
        .map(|(_, day)| {
            day.map(|value| value.to_string())
                .unwrap_or_else(|| "all".to_string())
        })
        .collect();
    format!("{base} [carry days: {}]", day_labels.join(","))
}

fn build_carry_dataset(targets: &[(PathBuf, Option<i64>)]) -> Result<NormalizedDataset> {
    let mut cache: BTreeMap<PathBuf, NormalizedDataset> = BTreeMap::new();
    let mut schema_version: Option<String> = None;
    let mut competition_version: Option<String> = None;
    let mut products = BTreeSet::new();
    let mut ticks = Vec::new();
    let carried_inputs: Vec<Value> = targets
        .iter()
        .map(|(path, day)| {
            Value::String(match day {
                Some(value) => format!("{}#day={value}", display_path(path)),
                None => display_path(path),
            })
        })
        .collect();

    for (dataset_file, day) in targets {
        if !cache.contains_key(dataset_file) {
            cache.insert(dataset_file.clone(), load_dataset(dataset_file)?);
        }
        let dataset = cache
            .get(dataset_file)
            .context("carry dataset should have been cached")?;

        match (&schema_version, &competition_version) {
            (Some(expected_schema), Some(expected_competition)) => {
                if dataset.schema_version != *expected_schema
                    || dataset.competition_version != *expected_competition
                {
                    bail!(
                        "cannot carry across incompatible datasets: {}",
                        display_path(dataset_file)
                    );
                }
            }
            _ => {
                schema_version = Some(dataset.schema_version.clone());
                competition_version = Some(dataset.competition_version.clone());
            }
        }

        for product in &dataset.products {
            products.insert(product.clone());
        }
        ticks.extend(
            dataset
                .ticks
                .iter()
                .filter(|tick| day.is_none_or(|value| tick.day == Some(value)))
                .cloned(),
        );
    }

    ticks.sort_by_key(|tick| (tick.day, tick.timestamp));
    normalize_carry_timestamps(&mut ticks)?;

    let mut metadata = IndexMap::new();
    metadata.insert("carry".to_string(), Value::Bool(true));
    metadata.insert(
        "carry_timestamp_mode".to_string(),
        Value::String("continuous".to_string()),
    );
    metadata.insert("carried_inputs".to_string(), Value::Array(carried_inputs));

    Ok(NormalizedDataset {
        schema_version: schema_version.context("carry dataset missing schema version")?,
        competition_version: competition_version
            .context("carry dataset missing competition version")?,
        dataset_id: carry_artifact_prefix(&targets[0].0),
        source: format!("carry:{}", carry_recorded_dataset_path(targets)),
        products: products.into_iter().collect(),
        metadata,
        ticks,
    })
}

fn normalize_carry_timestamps(ticks: &mut [crate::model::TickSnapshot]) -> Result<()> {
    let mut next_base = 0i128;
    for session in ticks.chunk_by_mut(|a, b| a.day == b.day) {
        let start = i128::from(session[0].timestamp);
        let step = session
            .windows(2)
            .map(|pair| i128::from(pair[1].timestamp) - i128::from(pair[0].timestamp))
            .find(|&delta| delta > 0)
            .unwrap_or(1);
        let offset = next_base - start;
        for tick in session {
            let original = tick.timestamp;
            tick.timestamp = i64::try_from(i128::from(original) + offset)
                .context("carry timestamp exceeds the supported range")?;
            for trade in tick.market_trades.values_mut().flatten() {
                if trade.timestamp != original {
                    bail!("trade timestamp differs from its tick at {original}");
                }
                trade.timestamp = tick.timestamp;
            }
            next_base = i128::from(tick.timestamp) + step;
        }
    }
    Ok(())
}

fn collect_dataset_files(dataset_root: &Path) -> Result<Vec<PathBuf>> {
    if dataset_root.is_file() {
        if dataset_candidate_key(dataset_root).is_none() {
            bail!("unsupported dataset file {}", display_path(dataset_root));
        }
        if let Some(preferred_path) = ensure_submission_json_materialized(dataset_root)? {
            return Ok(vec![preferred_path]);
        }
        return Ok(vec![dataset_root.to_path_buf()]);
    }
    if !dataset_root.is_dir() {
        bail!(
            "dataset path is not a file or directory: {}",
            dataset_root.display()
        );
    }

    let mut selected: IndexMap<String, (u8, PathBuf)> = IndexMap::new();
    for entry in fs::read_dir(dataset_root).with_context(|| {
        format!(
            "failed to read dataset directory {}",
            dataset_root.display()
        )
    })? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let path = if is_submission_candidate_path(&path) {
            ensure_submission_json_materialized(&path)?.unwrap_or(path)
        } else {
            path
        };
        let Some(key) = dataset_candidate_key(&path) else {
            continue;
        };
        let rank = dataset_candidate_rank(&path);
        let replace = match selected.get(&key) {
            None => true,
            Some((best_rank, best_path)) => {
                rank > *best_rank || (rank == *best_rank && path < *best_path)
            }
        };
        if replace {
            selected.insert(key, (rank, path));
        }
    }
    let mut files: Vec<PathBuf> = selected.into_values().map(|(_, path)| path).collect();
    files.sort();

    if files.is_empty() {
        bail!(
            "no supported datasets found in {}",
            display_path(dataset_root)
        );
    }

    Ok(files)
}

fn resolve_trader(path: &Path) -> Result<ResolvedTrader> {
    let path = path
        .canonicalize()
        .with_context(|| format!("failed to resolve trader {}", path.display()))?;
    if !path.is_file() {
        bail!("expected a trader file at {}", path.display());
    }
    Ok(ResolvedTrader { path })
}

fn resolve_dataset_input(requested: Option<&str>) -> Result<ResolvedDataset> {
    resolve_dataset_input_with_root(requested, &project_root().join("datasets"))
}

fn resolve_dataset_input_with_root(
    requested: Option<&str>,
    datasets_root: &Path,
) -> Result<ResolvedDataset> {
    let requested = requested.unwrap_or("latest");
    let normalized = requested.to_ascii_lowercase();

    if let Some(round_name) = normalized.strip_suffix("-submission") {
        let round_root = round_root_for_name(datasets_root, round_name)?;
        return Ok(ResolvedDataset {
            roots: vec![round_submission_entry(&round_root)?],
            label: format!("{round_name}-sub"),
            auto_selected: false,
            exclude_submission_when_day_filtered: false,
        });
    }

    let resolved = match normalized.as_str() {
        "latest" => {
            let latest_round = latest_round_root(datasets_root)?;
            ResolvedDataset {
                roots: vec![latest_round.clone()],
                label: short_round_label(&latest_round),
                auto_selected: true,
                exclude_submission_when_day_filtered: true,
            }
        }
        "tutorial" | "tut" | "tutorial-round" | "tut-round" => ResolvedDataset {
            roots: vec![datasets_root.join("tutorial")],
            label: "tutorial".to_string(),
            auto_selected: false,
            exclude_submission_when_day_filtered: true,
        },
        "round1" | "r1" => round_dataset(datasets_root, "round1")?,
        "round2" | "r2" => round_dataset(datasets_root, "round2")?,
        "round3" | "r3" => round_dataset(datasets_root, "round3")?,
        "round4" | "r4" => round_dataset(datasets_root, "round4")?,
        "round5" | "r5" => round_dataset(datasets_root, "round5")?,
        "round6" | "r6" => round_dataset(datasets_root, "round6")?,
        "round7" | "r7" => round_dataset(datasets_root, "round7")?,
        "round8" | "r8" => round_dataset(datasets_root, "round8")?,
        "submission" | "tut-sub" | "sub" => {
            let latest_round = if normalized == "tut-sub" {
                datasets_root.join("tutorial")
            } else {
                latest_round_root(datasets_root)?
            };
            ResolvedDataset {
                roots: vec![round_submission_entry(&latest_round)?],
                label: format!("{}-sub", short_round_label(&latest_round)),
                auto_selected: false,
                exclude_submission_when_day_filtered: false,
            }
        }
        "tutorial-1" | "tut-1" | "tut-d-1" => ResolvedDataset {
            roots: vec![round_day_entry(&datasets_root.join("tutorial"), -1)?],
            label: "tut-d-1".to_string(),
            auto_selected: false,
            exclude_submission_when_day_filtered: false,
        },
        "tutorial-2" | "tut-2" | "tut-d-2" => ResolvedDataset {
            roots: vec![round_day_entry(&datasets_root.join("tutorial"), -2)?],
            label: "tut-d-2".to_string(),
            auto_selected: false,
            exclude_submission_when_day_filtered: false,
        },
        _ => {
            let path = PathBuf::from(requested);
            let canonical = path
                .canonicalize()
                .with_context(|| format!("failed to resolve dataset {}", path.display()))?;
            ResolvedDataset {
                label: short_dataset_label(&canonical),
                roots: vec![canonical],
                auto_selected: false,
                exclude_submission_when_day_filtered: false,
            }
        }
    };

    Ok(resolved)
}

fn round_dataset(datasets_root: &Path, round: &str) -> Result<ResolvedDataset> {
    let root = round_root_for_name(datasets_root, round)?;

    Ok(ResolvedDataset {
        roots: vec![root],
        label: round.to_string(),
        auto_selected: false,
        exclude_submission_when_day_filtered: true,
    })
}

fn round_root_for_name(datasets_root: &Path, round: &str) -> Result<PathBuf> {
    let root = datasets_root.join(round);
    if !root.is_dir() {
        bail!("dataset round not found: {}", root.display());
    }
    Ok(root)
}

fn latest_round_root(datasets_root: &Path) -> Result<PathBuf> {
    let mut candidates = vec![datasets_root.join("tutorial")];
    candidates.extend((1..=8).map(|index| datasets_root.join(format!("round{index}"))));

    candidates
        .into_iter()
        .filter(|path| path.is_dir())
        .rfind(|path| {
            fs::read_dir(path)
                .ok()
                .into_iter()
                .flat_map(|entries| entries.flatten())
                .any(|entry| dataset_candidate_key(&entry.path()).is_some())
        })
        .ok_or_else(|| anyhow::anyhow!("no populated round directories found under datasets/"))
}

fn short_round_label(path: &Path) -> String {
    path.file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("latest-round")
        .to_string()
}

fn collect_requested_days(
    dataset: &crate::model::NormalizedDataset,
    requested_day: Option<i64>,
) -> Result<Vec<Option<i64>>> {
    let days: BTreeSet<_> = dataset.ticks.iter().map(|tick| tick.day).collect();
    if days.len() > 1 && days.contains(&None) {
        bail!("cannot mix dated and undated ticks");
    }
    Ok(days
        .into_iter()
        .filter(|day| requested_day.is_none() || *day == requested_day)
        .collect())
}

fn default_run_id_seed() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!("backtest-{millis}")
}

fn run_suffix(dataset_file: &Path, day: Option<i64>) -> String {
    let base = match dataset_container_label(dataset_file) {
        Some(container) if is_submission_like_path(dataset_file) => {
            format!("{container}-submission")
        }
        Some(container) => container,
        None => dataset_stem_label(dataset_file),
    };
    // Slugification collapses repeated dashes, so day--1 would collide with day-1.
    let suffix = match day {
        Some(d) if d < 0 => format!("day-neg{}", d.unsigned_abs()),
        Some(d) => format!("day-{d}"),
        None => "all".to_string(),
    };
    sanitize_identifier(&format!("{base}-{suffix}"))
}

fn sanitize_identifier(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut last_was_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash {
            out.push('-');
            last_was_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

fn short_dataset_label(path: &Path) -> String {
    match day_key_from_path(path).as_deref() {
        Some("day_-1") => "D-1".to_string(),
        Some("day_-2") => "D-2".to_string(),
        _ if is_submission_like_path(path) => "SUB".to_string(),
        _ => shorten_identifier(&dataset_stem_label(path).replace('_', "-"), 20),
    }
}

fn shorten_identifier(value: &str, max_len: usize) -> String {
    if value.len() <= max_len {
        return value.to_string();
    }
    value.chars().take(max_len).collect()
}

fn dataset_order_key(path: &Path, day: Option<i64>) -> (bool, i64, &Path) {
    (is_submission_like_path(path), day.unwrap_or_default(), path)
}

fn round_day_entry(round_root: &Path, day: i64) -> Result<PathBuf> {
    let wanted = format!("day_{day}");
    collect_dataset_files(round_root)?
        .into_iter()
        .find(|path| day_key_from_path(path).as_deref() == Some(wanted.as_str()))
        .with_context(|| {
            format!(
                "day {day} dataset not found in {}",
                display_path(round_root)
            )
        })
}

fn round_submission_entry(round_root: &Path) -> Result<PathBuf> {
    let mut candidates: Vec<PathBuf> = collect_dataset_files(round_root)?
        .into_iter()
        .filter(|path| is_submission_candidate_path(path))
        .collect();
    candidates.sort_by(|left, right| {
        submission_candidate_rank(right)
            .cmp(&submission_candidate_rank(left))
            .then_with(|| left.cmp(right))
    });
    candidates.into_iter().next().with_context(|| {
        format!(
            "submission dataset not found in {}",
            display_path(round_root)
        )
    })
}

fn dataset_candidate_key(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    if is_submission_candidate_path(path) {
        return Some("submission".to_string());
    }
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if is_trades_csv_name(&name) {
        return None;
    }
    if is_prices_csv_name(&name) {
        return day_key_from_name(&name).or_else(|| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().to_string())
        });
    }
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("log") => None,
        Some("json") => path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string()),
        _ => None,
    }
}

fn dataset_candidate_rank(path: &Path) -> u8 {
    if is_submission_candidate_path(path) {
        return submission_candidate_rank(path);
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if is_prices_csv_name(&name) {
        return 2;
    }
    if name.ends_with(".json") {
        return 1;
    }
    0
}

fn dataset_stem_label(path: &Path) -> String {
    if let Some(day_key) = day_key_from_path(path) {
        return day_key;
    }
    if is_submission_like_path(path) {
        return "submission".to_string();
    }
    path.file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("dataset")
        .to_string()
}

fn dataset_container_label(path: &Path) -> Option<String> {
    path.parent()
        .and_then(|parent| parent.file_name())
        .and_then(|value| value.to_str())
        .map(ToOwned::to_owned)
        .filter(|value| !value.is_empty() && value != ".")
}

fn day_key_from_path(path: &Path) -> Option<String> {
    day_key_from_name(path.file_name()?.to_str()?)
}

fn day_key_from_name(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let start = lower.find("day_")?;
    let suffix = &lower[start + 4..];
    let end = suffix
        .find(|ch: char| !ch.is_ascii_digit() && ch != '-')
        .unwrap_or(suffix.len());
    let token = &suffix[..end];
    if token.is_empty() {
        return None;
    }
    Some(format!("day_{token}"))
}

fn is_day_dataset_path(path: &Path) -> bool {
    day_key_from_path(path).is_some()
}

fn is_submission_candidate_path(path: &Path) -> bool {
    is_submission_like_path(path) && !is_day_dataset_path(path)
}

fn is_submission_like_path(path: &Path) -> bool {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    matches!(extension.as_str(), "log" | "json") && is_submission_stem(&stem)
}

fn is_submission_stem(stem: &str) -> bool {
    stem.contains("submission") || (!stem.is_empty() && stem.chars().all(|ch| ch.is_ascii_digit()))
}

fn submission_candidate_rank(path: &Path) -> u8 {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match name.as_str() {
        "submission.json" => 4,
        _ if name.ends_with(".json") => 3,
        "submission.log" => 2,
        _ => 1,
    }
}

fn ensure_submission_json_materialized(path: &Path) -> Result<Option<PathBuf>> {
    if let Some(json_path) = materialize_submission_json_if_missing(path)? {
        println!(
            "generated normalized submission dataset: {} (from {})",
            display_path(&json_path),
            display_path(path)
        );
        return Ok(Some(json_path));
    }

    if is_submission_candidate_path(path)
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
            .eq_ignore_ascii_case("log")
    {
        let json_path = path.with_extension("json");
        if json_path.is_file() {
            return Ok(Some(json_path));
        }
    }

    Ok(None)
}

fn is_prices_csv_name(name: &str) -> bool {
    name.starts_with("prices_") && name.ends_with(".csv")
}

fn is_trades_csv_name(name: &str) -> bool {
    name.starts_with("trades_") && name.ends_with(".csv")
}

fn short_trader_label(path: &Path) -> String {
    path.file_name()
        .and_then(|value| value.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| display_path(path))
}

fn print_summary(
    rows: &[SummaryRow],
    trader: &ResolvedTrader,
    dataset: &ResolvedDataset,
    artifact_mode: ArtifactMode,
    products: ProductDisplayMode,
    bundle_dir: Option<&str>,
    flat_layout: bool,
) {
    println!("trader: {}", short_trader_label(&trader.path));
    println!(
        "dataset: {}{}",
        dataset.label,
        if dataset.auto_selected {
            " [default]"
        } else {
            ""
        }
    );
    println!(
        "artifacts: {}",
        match artifact_mode {
            ArtifactMode::None => "metrics-only",
            ArtifactMode::Diagnostic => "metrics+pnl-series",
            ArtifactMode::Submission => "metrics+log",
            ArtifactMode::Full => "saved",
        }
    );
    if let Some(bundle_dir) = bundle_dir {
        if flat_layout {
            println!("bundle: {bundle_dir} [flat multi-run output]");
        } else {
            println!(
                "bundle: {bundle_dir} [manifest+combined logs only; use each RUN_DIR/submission.log for visualization]"
            );
        }
    }
    println!(
        "{:<12} {:>6} {:>8} {:>11} {:>12}  RUN_DIR",
        "SET", "DAY", "TICKS", "OWN_TRADES", "FINAL_PNL"
    );
    for row in rows {
        println!(
            "{:<12} {:>6} {:>8} {:>11} {:>12.2}  {}",
            row.dataset,
            render_day(row.day),
            row.tick_count,
            row.own_trade_count,
            row.final_pnl_total,
            row.run_dir.as_deref().unwrap_or("-")
        );
    }
    print_product_table(rows, products);
}

fn render_day(day: Option<i64>) -> String {
    day.map(|value| value.to_string())
        .unwrap_or_else(|| "all".to_string())
}

fn write_flat_bundle(
    flat_dir: &Path,
    trader: &ResolvedTrader,
    dataset: &ResolvedDataset,
    rows: &[SummaryRow],
    combined_logs: &[Vec<u8>],
) -> Result<()> {
    let summary_json = build_bundle_manifest(
        flat_dir
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("bundle"),
        trader,
        dataset,
        rows,
    )?;
    fs::write(flat_dir.join("manifest.json"), summary_json)
        .with_context(|| format!("failed to write manifest.json in {}", flat_dir.display()))?;

    let has_combined_logs = combined_logs.iter().any(|log| !log.is_empty());
    if has_combined_logs {
        let combined_log = merge_combined_logs(rows, combined_logs);
        fs::write(flat_dir.join("combined.log"), combined_log)
            .with_context(|| format!("failed to write combined.log in {}", flat_dir.display()))?;
    }

    Ok(())
}

fn print_product_table(rows: &[SummaryRow], mode: ProductDisplayMode) {
    let matrix = build_product_matrix(rows, mode);
    if matrix.rows.is_empty() {
        return;
    }

    let product_width = matrix
        .rows
        .iter()
        .map(|row| row.product.len())
        .max()
        .unwrap_or(7)
        .max("PRODUCT".len());
    let column_widths: Vec<usize> = matrix
        .columns
        .iter()
        .map(|label| label.len().max(10))
        .collect();

    println!();
    print!("{:<product_width$}", "PRODUCT");
    for (label, width) in matrix.columns.iter().zip(&column_widths) {
        print!(" {:>width$}", label, width = *width);
    }
    println!();

    for row in matrix.rows {
        print!("{:<product_width$}", row.product);
        for (value, width) in row.values.iter().zip(&column_widths) {
            print!(" {:>width$.2}", value, width = *width);
        }
        println!();
    }
}

fn write_combined_bundle(
    output_root: &Path,
    run_id_seed: &str,
    trader: &ResolvedTrader,
    dataset: &ResolvedDataset,
    rows: &[SummaryRow],
    combined_logs: &[Vec<u8>],
) -> Result<String> {
    let bundle_dir = output_root.join(run_id_seed);
    crate::runner::create_run_dir(output_root, run_id_seed)?;
    let combined_log = merge_combined_logs(rows, combined_logs);
    fs::write(bundle_dir.join("combined.log"), combined_log)
        .with_context(|| format!("failed to write combined.log in {}", bundle_dir.display()))?;

    let summary_json = build_bundle_manifest(run_id_seed, trader, dataset, rows)?;
    fs::write(bundle_dir.join("manifest.json"), summary_json)
        .with_context(|| format!("failed to write manifest.json in {}", bundle_dir.display()))?;

    Ok(display_path(&bundle_dir))
}

fn merge_combined_logs(rows: &[SummaryRow], combined_logs: &[Vec<u8>]) -> Vec<u8> {
    let mut out = String::new();
    for (index, (row, log)) in rows.iter().zip(combined_logs).enumerate() {
        if index > 0 {
            out.push_str("\n\n");
        }
        out.push_str(&format!("=== {} ===\n", product_column_label(row)));
        out.push_str(&String::from_utf8_lossy(log));
    }
    out.into_bytes()
}

fn build_bundle_manifest(
    run_id_seed: &str,
    trader: &ResolvedTrader,
    dataset: &ResolvedDataset,
    rows: &[SummaryRow],
) -> Result<Vec<u8>> {
    let rows_json = rows
        .iter()
        .map(|row| {
            object(vec![
                ("set", Value::String(row.dataset.clone())),
                (
                    "day",
                    row.day
                        .map(|value| Value::Number(value.into()))
                        .unwrap_or(Value::Null),
                ),
                ("tick_count", Value::Number((row.tick_count as u64).into())),
                (
                    "own_trade_count",
                    Value::Number((row.own_trade_count as u64).into()),
                ),
                (
                    "final_pnl_total",
                    serde_json::Number::from_f64(row.final_pnl_total)
                        .map(Value::Number)
                        .unwrap_or(Value::Null),
                ),
                (
                    "run_dir",
                    row.run_dir
                        .as_ref()
                        .map(|value| Value::String(value.clone()))
                        .unwrap_or(Value::Null),
                ),
            ])
        })
        .collect();

    pretty_json_bytes(&object(vec![
        ("run_id", Value::String(run_id_seed.to_string())),
        ("trader", Value::String(short_trader_label(&trader.path))),
        ("dataset", Value::String(dataset.label.clone())),
        ("results", Value::Array(rows_json)),
    ]))
}

fn build_product_matrix(rows: &[SummaryRow], mode: ProductDisplayMode) -> ProductMatrix {
    if mode == ProductDisplayMode::Off {
        return ProductMatrix {
            columns: Vec::new(),
            rows: Vec::new(),
        };
    }

    let columns: Vec<String> = rows.iter().map(product_column_label).collect();
    let mut product_map: IndexMap<String, Vec<f64>> = IndexMap::new();
    for (col_idx, row) in rows.iter().enumerate() {
        for (product, pnl) in &row.final_pnl_by_product {
            let entry = product_map
                .entry(product.clone())
                .or_insert_with(|| vec![0.0; rows.len()]);
            entry[col_idx] = *pnl;
        }
    }

    let symbols: BTreeSet<_> = product_map.keys().cloned().collect();
    let mut ranked: Vec<(String, Vec<f64>, f64)> = product_map
        .into_iter()
        .map(|(product, values)| {
            let max_abs = values.iter().map(|value| value.abs()).fold(0.0, f64::max);
            let short = short_product_label(&product);
            let label = if symbols.contains(short) {
                product
            } else {
                short.to_owned()
            };
            (label, values, max_abs)
        })
        .collect();
    ranked.sort_by(|(left_name, _, left_abs), (right_name, _, right_abs)| {
        right_abs
            .partial_cmp(left_abs)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left_name.cmp(right_name))
    });

    let matrix_rows = match mode {
        ProductDisplayMode::Off => Vec::new(),
        ProductDisplayMode::Full => ranked
            .into_iter()
            .map(|(product, values, _)| ProductMatrixRow { product, values })
            .collect(),
        ProductDisplayMode::Summary => {
            let shown_count = ranked.len().min(6);
            let mut out: Vec<ProductMatrixRow> = ranked
                .iter()
                .take(shown_count)
                .map(|(product, values, _)| ProductMatrixRow {
                    product: product.clone(),
                    values: values.clone(),
                })
                .collect();
            let remaining = &ranked[shown_count..];
            if !remaining.is_empty() {
                let mut values = vec![0.0; columns.len()];
                for (_, row_values, _) in remaining {
                    for (index, value) in row_values.iter().enumerate() {
                        values[index] += value;
                    }
                }
                out.push(ProductMatrixRow {
                    product: format!("OTHER(+{})", remaining.len()),
                    values,
                });
            }
            out
        }
    };

    ProductMatrix {
        columns,
        rows: matrix_rows,
    }
}

fn product_column_label(row: &SummaryRow) -> String {
    row.dataset.clone()
}

fn short_product_label(product: &str) -> &str {
    match product {
        "EMERALDS" => "EMR",
        "TOMATOES" => "TOM",
        "RAINFOREST_RESIN" => "RESIN",
        "KELP" => "KELP",
        "SQUID_INK" => "SQUID",
        "CROISSANTS" => "CROISS",
        "JAMS" => "JAMS",
        "DJEMBES" => "DJEMBE",
        "PICNIC_BASKET1" => "PB1",
        "PICNIC_BASKET2" => "PB2",
        "VOLCANIC_ROCK" => "ROCK",
        "VOLCANIC_ROCK_VOUCHER_9500" => "V9500",
        "VOLCANIC_ROCK_VOUCHER_9750" => "V9750",
        "VOLCANIC_ROCK_VOUCHER_10000" => "V10000",
        "VOLCANIC_ROCK_VOUCHER_10250" => "V10250",
        "VOLCANIC_ROCK_VOUCHER_10500" => "V10500",
        "MAGNIFICENT_MACARONS" => "MACARON",
        _ => product,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn summary_keeps_colliding_names_distinct_and_sums_the_tail() {
        let row = SummaryRow {
            dataset: "day".into(),
            day: None,
            tick_count: 1,
            own_trade_count: 0,
            final_pnl_total: 16.0,
            final_pnl_by_product: IndexMap::from([
                ("ROCK".into(), 7.0),
                ("VOLCANIC_ROCK".into(), -8.0),
                ("EMERALDS".into(), 6.0),
                ("TOMATOES".into(), 5.0),
                ("VEV_5000".into(), 4.0),
                ("VEV_5100".into(), 3.0),
                ("VEV_5200".into(), -2.0),
                ("VEV_5300".into(), 1.0),
            ]),
            run_dir: None,
        };
        let table = build_product_matrix(&[row], ProductDisplayMode::Summary);
        assert_eq!(table.rows[0].product, "VOLCANIC_ROCK");
        assert_eq!(table.rows[1].product, "ROCK");
        assert_eq!(table.rows[6].product, "OTHER(+2)");
        assert_eq!(table.rows[6].values, [-1.0]);
        assert_eq!(table.rows.iter().map(|r| r.values[0]).sum::<f64>(), 16.0);
    }

    #[test]
    fn reject_mixed_dated_and_undated_ticks() -> Result<()> {
        let mut data =
            load_dataset(&project_root().join("datasets/tutorial/prices_round_0_day_-1.csv"))?;
        assert_eq!(collect_requested_days(&data, None)?, [Some(-1)]);
        data.ticks[0].day = None;
        assert!(collect_requested_days(&data, None).is_err());
        Ok(())
    }

    #[test]
    fn latest_skips_empty_rounds_and_explicit_paths_bypass_discovery() -> Result<()> {
        let root = std::env::temp_dir().join(format!("dataset-alias-{}", std::process::id()));
        fs::create_dir(&root)?;
        fs::create_dir(root.join("round4"))?;
        fs::create_dir(root.join("round5"))?;
        fs::write(root.join("round4/prices_round_4_day_1.csv"), "")?;
        let latest = resolve_dataset_input_with_root(None, &root)?;
        assert_eq!(latest.roots, [root.join("round4")]);
        assert!(latest.auto_selected);

        let path = project_root().join("datasets/tutorial");
        let explicit = resolve_dataset_input_with_root(path.to_str(), &root.join("round5"))?;
        assert_eq!(explicit.roots, [path.canonicalize()?]);
        assert!(!explicit.auto_selected);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn carry_joins_trading_days_but_keeps_the_submission_separate() -> Result<()> {
        let (_, plans) = build_run_plan(
            &[project_root().join("datasets/tutorial")],
            None,
            Some("carry-check"),
            true,
            true,
        )?;
        assert_eq!(plans.len(), 2);
        let ticks = &plans[0].dataset_override.as_ref().unwrap().ticks;
        let boundary = ticks.partition_point(|tick| tick.day == Some(-2));
        assert_eq!(ticks[boundary - 1].timestamp, 999_900);
        assert_eq!(ticks[boundary].timestamp, 1_000_000);
        assert_eq!(ticks[boundary].day, Some(-1));
        assert_eq!(plans[1].artifact_prefix, "tutorial-submission-day-neg1");
        assert!(plans[1].dataset_override.is_none());
        assert_eq!(plans[1].day, Some(-1));
        Ok(())
    }

    #[test]
    fn carried_trades_inherit_the_tick_when_json_omits_the_timestamp() {
        let mut ticks: Vec<crate::model::TickSnapshot> = serde_json::from_str(
            r#"[
            {"day":1, "timestamp":0, "products":{}},
            {"day":1, "timestamp":100, "products":{}},
            {"day":2, "timestamp":0, "products":{}},
            {"day":2, "timestamp":100, "products":{}, "market_trades":{"A":[
                {"symbol":"A","price":5,"quantity":2},
                {"symbol":"A","price":5,"quantity":1,"timestamp":100}
            ]}}
        ]"#,
        )
        .unwrap();
        let mut mismatched = ticks.clone();
        mismatched[3].market_trades["A"][1].timestamp = 0;
        assert!(super::normalize_carry_timestamps(&mut mismatched).is_err());

        super::normalize_carry_timestamps(&mut ticks).unwrap();
        assert_eq!(ticks[3].timestamp, 300);
        assert!(
            ticks[3].market_trades["A"]
                .iter()
                .all(|trade| trade.timestamp == 300)
        );
    }

    #[test]
    fn carry_rejects_an_unrepresentable_span() {
        let mut ticks: Vec<crate::model::TickSnapshot> = serde_json::from_str(
            r#"[
            {"day":1, "timestamp":-1, "products":{}},
            {"day":1, "timestamp":9223372036854775807, "products":{}}
        ]"#,
        )
        .unwrap();
        assert!(super::normalize_carry_timestamps(&mut ticks).is_err());
    }

    #[test]
    fn convert_only_submission_logs_and_prefer_the_named_entry() -> Result<()> {
        let root = std::env::temp_dir().join(format!("submission-logs-{}", std::process::id()));
        fs::create_dir(&root)?;
        let prices =
            fs::read_to_string(project_root().join("datasets/tutorial/prices_round_0_day_-1.csv"))?;
        let log = json!({"activitiesLog": prices}).to_string();
        fs::write(root.join("combined.log"), "unrelated output")?;
        fs::write(root.join("511.log"), &log)?;
        let files = collect_dataset_files(&root)?;
        assert_eq!(files, [root.join("511.json")]);
        assert!(!root.join("combined.json").exists());
        assert_eq!(
            load_dataset(&files[0])?.dataset_id,
            "official_submission_511_alltrades"
        );

        fs::write(root.join("submission.log"), log)?;
        let selected = round_submission_entry(&root)?;
        assert_eq!(selected, root.join("submission.json"));
        assert!(selected.is_file());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
