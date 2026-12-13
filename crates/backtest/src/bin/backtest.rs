//! THE batch backtest CLI (replaces run_iteration.py / run_iter.py /
//! run_batch*.py): run a batch, write per-recording results files,
//! aggregate, save `<analysis-dir>/<label>.json`, print the headline and
//! append it to the research log.

use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context as _, bail};
use backtest::run::{Context, Options, Persist, Window, run_batch, select};
use backtest::{aggregate, results};
use clap::Parser;
use simulate::{Costs, ExecMode};
use store::{DataPaths, RecordingsCorpus};

#[derive(Parser, Debug)]
#[command(about = "Batch backtest over completed recordings")]
struct Args {
    /// Iteration label, e.g. iter01_baseline (batch id = <label>_<unix>).
    #[arg(long)]
    label: String,
    /// JSON file with engine parameter overrides.
    #[arg(long)]
    params: Option<PathBuf>,
    #[arg(long, default_value_t = 2)]
    engine_version: u8,
    #[arg(long, default_value_t = 0.1)]
    buy_size_sol: f64,
    /// Worker threads (0 = all cores).
    #[arg(long, alias = "max-workers", default_value_t = 0)]
    workers: usize,
    /// Restrict to these recording ids.
    #[arg(long, num_args = 1..)]
    recording_ids: Option<Vec<i64>>,
    /// JSON file holding a list of recording ids.
    #[arg(long)]
    recording_ids_file: Option<PathBuf>,
    /// Only recordings started within the last N days.
    #[arg(long, default_value_t = 0.0)]
    last_days: f64,
    /// Defer entry fills to t_signal + N s on the recorded path.
    #[arg(long, default_value_t = 0.0)]
    entry_latency_seconds: f64,
    /// Defer every exit fill to t_signal + N s on the recorded path.
    #[arg(long, default_value_t = 0.0)]
    exit_latency_seconds: f64,
    /// Execution model: instant (default), latency, or legacy (n+1 mid-bar).
    #[arg(long, default_value = "instant")]
    exec_model: String,
    /// Shift simulated BUY fills +N% (premium sensitivity).
    #[arg(long, default_value_t = 0.0)]
    exec_offset_pct_buy: f64,
    #[arg(long, default_value_t = 0.0)]
    exec_offset_pct_sell: f64,
    /// Recording corpus: unseen (active) or original.
    #[arg(long, default_value = "unseen")]
    recordings_db: String,
    /// Results directory (default: $BACKTEST_RESULTS_DIR or ./backtest_results).
    #[arg(long)]
    results_dir: Option<PathBuf>,
    /// Where `<label>.json` is saved.
    #[arg(long, default_value = "analysis")]
    analysis_dir: PathBuf,
    /// Append the headline here (only if the file exists).
    #[arg(long, default_value = "RESEARCH_LOG.md")]
    research_log: PathBuf,
    /// Do not write rows to backtest_data.db.
    #[arg(long)]
    no_persist: bool,
}

fn main() -> anyhow::Result<()> {
    tracing_init();
    let a = Args::parse();
    let params: domain::ParamMap = match &a.params {
        Some(p) => serde_json::from_slice(&std::fs::read(p).with_context(|| format!("reading {}", p.display()))?)?,
        None => domain::ParamMap::new(),
    };
    let ids: Option<Vec<i64>> = match (&a.recording_ids, &a.recording_ids_file) {
        (Some(ids), _) => Some(ids.clone()),
        (None, Some(f)) => Some(serde_json::from_slice(&std::fs::read(f)?)?),
        _ => None,
    };
    let corpus = RecordingsCorpus::parse(Some(&a.recordings_db))?;
    let results_dir = a.results_dir.clone().unwrap_or_else(results::default_dir);
    let ctx = Context::new(&DataPaths::from_env(), corpus, Some(results_dir.clone()));
    ctx.backtests.init()?;
    let window = if a.last_days > 0.0 { Window::LastDays(a.last_days) } else { Window::All };
    let recs = select(&ctx, window, ids.as_deref())?;
    if recs.is_empty() {
        bail!("no completed recordings selected");
    }
    let batch_id = format!("{}_{}", a.label, chrono::Utc::now().timestamp());
    let opts = Options {
        version: a.engine_version,
        params,
        costs: Costs {
            buy_size_sol: a.buy_size_sol,
            exec_offset_pct_buy: a.exec_offset_pct_buy,
            exec_offset_pct_sell: a.exec_offset_pct_sell,
            ..Costs::default()
        },
        entry_latency_seconds: a.entry_latency_seconds,
        exit_latency_seconds: a.exit_latency_seconds,
        exec_mode: match a.exec_model.as_str() {
            "legacy" => ExecMode::Legacy,
            "latency" => ExecMode::Latency,
            "instant" => ExecMode::Instant,
            other => bail!("unknown exec_model {other:?} (expected instant, latency or legacy)"),
        },
        batch_id: Some(batch_id.clone()),
        persist: if a.no_persist { Persist::Nothing } else { Persist::Summary },
        ..Options::default()
    };
    println!(
        "Running backtest batch (engine_version={}, batch_id={batch_id}, recordings={})...",
        a.engine_version,
        recs.len()
    );
    let t0 = Instant::now();
    let out = run_batch(&ctx, &recs, &opts, a.workers);
    let elapsed = t0.elapsed().as_secs_f64();
    let errors: Vec<_> = out.iter().filter_map(|r| r.as_ref().err()).collect();
    for (id, e) in &errors {
        eprintln!("rec {id}: {e}");
    }
    println!("\nCompleted {} backtests in {elapsed:.1}s  |  errors: {}", out.len(), errors.len());

    let records = results::records(&results_dir, Some(&batch_id));
    if records.is_empty() {
        eprintln!("WARNING: no per-trade results files — no recording traded?");
        return Ok(());
    }
    let agg = aggregate::aggregate(&records);
    print!("{}", aggregate::render(&a.label, &agg));
    std::fs::create_dir_all(&a.analysis_dir)?;
    let out_path = a.analysis_dir.join(format!("{}.json", a.label));
    std::fs::write(&out_path, serde_json::to_vec_pretty(&agg)?)?;
    println!("\nSaved aggregate analysis → {}", out_path.display());
    let line = aggregate::headline(&a.label, &agg, errors.len(), elapsed);
    println!("\n{line}");
    if a.research_log.exists() {
        let mut f = std::fs::OpenOptions::new().append(true).open(&a.research_log)?;
        writeln!(f, "- {} `{line}`", chrono::Utc::now().format("%Y-%m-%d"))?;
    }
    Ok(())
}

fn tracing_init() {
    let _ = tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::default());
}
