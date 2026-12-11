//! Batch headline aggregation over per-recording results files.

use std::path::PathBuf;

use backtest::{aggregate, results};
use clap::Parser;

#[derive(Parser, Debug)]
#[command(about = "Aggregate a batch's per-recording results files")]
struct Args {
    /// Batch to aggregate (default: the newest file per recording).
    #[arg(long)]
    batch_id: Option<String>,
    #[arg(long, default_value = "latest")]
    label: String,
    /// Write `<analysis-dir>/<label>.json`.
    #[arg(long)]
    save: bool,
    #[arg(long, default_value = "analysis")]
    analysis_dir: PathBuf,
    #[arg(long)]
    results_dir: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let a = Args::parse();
    let dir = a.results_dir.unwrap_or_else(results::default_dir);
    let records = results::records(&dir, a.batch_id.as_deref());
    if records.is_empty() {
        eprintln!("No results found for batch_id={:?}", a.batch_id);
        std::process::exit(2);
    }
    let agg = aggregate::aggregate(&records);
    print!("{}", aggregate::render(&a.label, &agg));
    if a.save {
        std::fs::create_dir_all(&a.analysis_dir)?;
        let p = a.analysis_dir.join(format!("{}.json", a.label));
        std::fs::write(&p, serde_json::to_vec_pretty(&agg)?)?;
        println!("\nSaved analysis → {}", p.display());
    }
    Ok(())
}
