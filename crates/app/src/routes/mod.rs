//! The HTTP surface (paths preserved from the original server).

pub mod autofeed;
pub mod backtests;
pub mod live;
pub mod newpairs;
pub mod recordings;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::set_header::SetResponseHeaderLayer;

use crate::state::AppState;
use crate::ws;

pub type AppState_ = State<Arc<AppState>>;

/// `{"error": msg}` with a status.
pub fn err(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, axum::Json(json!({"error": msg.to_string()}))).into_response()
}

pub fn ok(v: Value) -> Response {
    axum::Json(v).into_response()
}

pub fn router(app: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/api/token/{mint}", get(token_info))
        .route("/api/engine/defaults", get(engine_defaults))
        .merge(recordings::routes())
        .merge(backtests::routes())
        .merge(live::routes())
        .merge(autofeed::routes())
        .merge(newpairs::routes())
        .route("/ws/autofeed", get(ws::autofeed))
        .route("/ws/live/{mint}", get(ws::live))
        .route("/ws/newpairs/feed", get(ws::newpairs_feed))
        .route("/ws/newpairs/{mint}", get(ws::newpairs_session))
        .route("/ws/{mint}", get(ws::chart));
    let index = app.frontend.join("index.html");
    let no_cache = SetResponseHeaderLayer::overriding(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, must-revalidate"),
    );
    let assets = Router::new()
        .route_service("/", ServeFile::new(&index))
        .nest_service("/static", ServeDir::new(&app.frontend))
        .fallback_service(ServeDir::new(&app.frontend).fallback(ServeFile::new(&index)))
        .layer(no_cache);
    api.merge(assets).layer(CorsLayer::permissive()).with_state(app)
}

async fn token_info(Path(mint): Path<String>, State(app): AppState_) -> Response {
    match crate::create::resolve(&app, &mint).await {
        (_, Some(mut info), source) => {
            // Python's /api/token carries the resolved live source
            // (`_live_source`: solana_rpc | pumpportal | dexscreener);
            // the dashboard and recorder branch on it.
            if let Some(obj) = info.as_object_mut() {
                obj.insert("_live_source".into(), json!(source));
            }
            ok(info)
        }
        _ => err(StatusCode::NOT_FOUND, "not found"),
    }
}

#[derive(serde::Deserialize)]
struct VersionQ {
    version: Option<u8>,
}

/// Every engine knob with its default: the frontend's parameter forms are
/// generated from this (never hand-copied).
async fn engine_defaults(Query(q): Query<VersionQ>) -> Response {
    let versions: Vec<u8> = q.version.map_or_else(|| engines::VERSIONS.to_vec(), |v| vec![v]);
    let mut out = serde_json::Map::new();
    for v in versions {
        match engines::defaults(v) {
            Ok(d) => {
                out.insert(v.to_string(), d);
            }
            Err(e) => return err(StatusCode::BAD_REQUEST, e),
        }
    }
    ok(json!({
        "default_version": engines::DEFAULT_VERSION,
        "engines": out,
        "costs": simulate::Costs::default(),
    }))
}
