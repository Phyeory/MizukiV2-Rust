//! `pump-chart`: the web server (REST + WebSocket + static frontend).
//!
//! Configuration: `PUMPCHART_DATA_DIR` (default `./data`), `--host`,
//! `--port`, `--frontend` (built frontend directory).  The wallet key is
//! read from `<data>/live_key.json` (set via the dashboard) and never
//! leaves the backend.

mod create;
mod newpairs_session;
mod routes;
mod session;
mod state;
mod ws;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use store::DataPaths;

use crate::state::AppState;

#[derive(Parser)]
#[command(about = "pump-chart server")]
struct Args {
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 8000)]
    port: u16,
    /// Frontend directory (index.html + js/ + css/ of the original
    /// dashboard; must match the Python `index.html` byte-for-byte).
    #[arg(long, default_value = "frontend")]
    frontend: PathBuf,
}

const STALE_SCAN: Duration = Duration::from_secs(60);
const OUTCOME_REAP: Duration = Duration::from_secs(600);

/// Periodic housekeeping: close crashed recordings, label feed outcomes.
fn background(app: &Arc<AppState>) {
    let a = Arc::clone(app);
    tokio::spawn(async move {
        loop {
            let b = Arc::clone(&a);
            let r = tokio::task::spawn_blocking(move || routes::recordings::finish_stale_now(&b, 60.0)).await;
            if let Ok(v) = r
                && v["fixed"].as_array().is_some_and(|f| !f.is_empty())
            {
                tracing::info!("[STALE] closed stale recordings: {}", v["fixed"]);
            }
            tokio::time::sleep(STALE_SCAN).await;
        }
    });
    let a = Arc::clone(app);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(OUTCOME_REAP).await;
            let (db, rec) = (a.feed_db.clone(), a.paths.unseen_db.clone());
            match tokio::task::spawn_blocking(move || db.run_outcome_reaper(&rec, 200)).await {
                Ok(Ok(n)) if n > 0 => tracing::info!("[OUTCOME] labelled {n} feed outcome(s)"),
                Ok(Err(e)) => tracing::warn!("[OUTCOME] reaper failed: {e}"),
                _ => {}
            }
        }
    });
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let app = AppState::new(DataPaths::from_env(), args.frontend, backtest::results::default_dir())?;
    background(&app);
    let router = routes::router(Arc::clone(&app));
    let addr = format!("{}:{}", args.host, args.port);
    let listener = tokio::net::TcpListener::bind(&addr).await.with_context(|| format!("bind {addr}"))?;
    tracing::info!("pump-chart listening on http://{addr}");
    axum::serve(listener, router).with_graceful_shutdown(shutdown(Arc::clone(&app))).await?;
    Ok(())
}

/// On Ctrl-C: stop the feed and every live session (each trader runs its
/// emergency close), then let the server exit.
async fn shutdown(app: Arc<AppState>) {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutting down: stopping autofeed and live sessions");
    app.autofeed.stop().await;
    let sessions: Vec<_> = state::lock(&app.sessions).values().cloned().collect();
    for s in &sessions {
        s.stop("server_shutdown");
    }
    for _ in 0..240 {
        if state::lock(&app.sessions).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
