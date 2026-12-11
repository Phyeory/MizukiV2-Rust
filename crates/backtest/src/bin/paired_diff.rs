//! Paired per-recording comparison of a baseline and a candidate batch
//! (Wilcoxon + bootstrap CI + majority gate).

use std::path::PathBuf;

use backtest::{paired, results};
use clap::Parser;

#[derive(Parser, Debug)]
#[command(about = "Paired-difference significance gate: baseline vs candidate batch")]
struct Args {
    #[arg(long)]
    baseline: String,
    #[arg(long)]
    candidate: String,
    /// Write `<analysis-dir>/<save>.json`.
    #[arg(long)]
    save: Option<String>,
    #[arg(long, default_value = "analysis")]
    analysis_dir: PathBuf,
    #[arg(long)]
    results_dir: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let a = Args::parse();
    let dir = a.results_dir.unwrap_or_else(results::default_dir);
    let base = results::load(&dir, Some(&a.baseline));
    let cand = results::load(&dir, Some(&a.candidate));
    for (name, set) in [("baseline", &base), ("candidate", &cand)] {
        if set.is_empty() {
            eprintln!("No files for {name} batch_id");
            std::process::exit(2);
        }
    }
    let s = paired::compare(&base, &cand, &a.baseline, &a.candidate);
    print!("{}", paired::render(&s));
    if let Some(label) = a.save {
        std::fs::create_dir_all(&a.analysis_dir)?;
        let p = a.analysis_dir.join(format!("{label}.json"));
        std::fs::write(&p, serde_json::to_vec_pretty(&s)?)?;
        println!("\nSaved analysis → {}", p.display());
    }
    Ok(())
}
