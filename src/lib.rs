//! Tessera: a shared pixel wall. Paints are plain inserts into Postgres; every read goes through an embedded
//! Streamgres, which answers from memory and keeps its answers live from Postgres's change feed.

pub mod db;
pub mod reads;
pub mod swarm;
pub mod wall;
pub mod xray;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Json, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use deadpool_postgres::Pool;
use serde::Deserialize;
use serde_json::{Value, json};
use streamgres::{Config, Streamgres};

use crate::db::Painted;
use crate::reads::{CHUNK_SQL, Count, LEADERS_SQL, Leader, Pixel, RECENT_SQL, Reader, Recent, TOTAL_SQL};
use crate::wall::Paint;
use crate::xray::Source;

/// How the app is set up.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The Postgres to write to and follow; it needs `wal_level = logical`.
    pub database_url: String,
    /// How long a painter waits between two paints.
    pub cooldown: Duration,
}

/// Everything a request needs; cloning it is cheap.
#[derive(Clone)]
pub struct App(Arc<Inner>);

struct Inner {
    sg: Streamgres,
    pool: Pool,
    reader: Reader,
    cooldown_ms: i64,
}

impl App {
    /// Creates the tables, then starts Streamgres.
    pub async fn start(settings: Settings) -> Result<App, String> {
        let pool = db::pool(&settings.database_url)?;
        db::install(&pool).await?;
        let config = Config::new(&settings.database_url)
            .schemas(["public"])
            .max_connections(8)
            .max_memory(128 << 20)
            .start_timeout(Duration::from_secs(20));
        let sg = Streamgres::start(config).await.map_err(|e| format!("starting Streamgres: {e}"))?;
        let reader = Reader::new(sg.clone(), pool.clone());
        let cooldown_ms = i64::try_from(settings.cooldown.as_millis()).unwrap_or(i64::MAX);
        Ok(App(Arc::new(Inner { sg, pool, reader, cooldown_ms })))
    }

    pub fn router(self) -> axum::Router {
        axum::Router::new()
            .route("/", get(|| async { Html(include_str!("index.html")) }))
            .route("/mark.svg", get(|| async { svg(include_str!("../assets/mark.svg")) }))
            .route("/api/config", get(config))
            .route("/api/chunks", get(chunks))
            .route("/api/paint", post(paint))
            .route("/api/feed", get(feed))
            .route("/api/xray", get(xray))
            .route("/api/bypass", post(bypass))
            .route("/api/chaos", post(chaos))
            .with_state(self)
    }

    /// Stops Streamgres, which drops its replication slot.
    pub async fn shutdown(&self) {
        self.0.sg.shutdown().await;
    }
}

/// Serves the wall on `listener` until Ctrl-C, then shuts Streamgres down.
pub async fn serve(settings: Settings, listener: tokio::net::TcpListener) -> Result<(), String> {
    let app = App::start(settings).await?;
    println!("the wall is on http://{}", listener.local_addr().map_err(|e| e.to_string())?);
    let stop = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    axum::serve(listener, app.clone().router()).with_graceful_shutdown(stop).await.map_err(|e| e.to_string())?;
    app.shutdown().await;
    Ok(())
}

/// The wall's shape, so the page draws what the server enforces.
async fn config(State(app): State<App>) -> Json<Value> {
    Json(json!({
        "size": wall::SIZE,
        "chunk": wall::CHUNK,
        "chunks_per_side": wall::CHUNKS_PER_SIDE,
        "colors": wall::COLORS,
        "cooldown_ms": app.0.cooldown_ms,
    }))
}

#[derive(Deserialize)]
struct ChunksParams {
    /// Chunk ids with the version the client has, such as `0.ab12,1.`.
    ids: String,
}

/// The chunks the client asked for whose pixels changed since the version it has.
async fn chunks(State(app): State<App>, Query(params): Query<ChunksParams>) -> Response {
    let have = match wall::parse_have(&params.ids) {
        Ok(have) => have,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, e),
    };
    let mut changed = Vec::new();
    let mut served = Tally::default();
    for (id, version) in have {
        let answer = match app.0.reader.read::<Pixel>(CHUNK_SQL, Some(id)).await {
            Ok(answer) => answer,
            Err(e) => return refuse(StatusCode::SERVICE_UNAVAILABLE, e),
        };
        served.add(answer.source);
        let pixels: Vec<(i32, i32)> = answer.rows.iter().map(|p| (wall::index_in_chunk(p.x, p.y), p.color)).collect();
        let now = wall::version(&pixels);
        if now != version {
            changed.push(json!({"id": id, "version": now, "pixels": pixels}));
        }
    }
    Json(json!({"chunks": changed, "served": served})).into_response()
}

/// Paints one pixel, if the painter's cooldown has passed.
async fn paint(State(app): State<App>, Json(paint): Json<Paint>) -> Response {
    let chunk = match paint.check() {
        Ok(chunk) => chunk,
        Err(e) => return refuse(StatusCode::BAD_REQUEST, e),
    };
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    match db::paint(&app.0.pool, &paint, chunk, now_ms, app.0.cooldown_ms).await {
        Ok(Painted::Done(id)) => Json(json!({"id": id, "wait_ms": app.0.cooldown_ms})).into_response(),
        Ok(Painted::Wait(wait_ms)) => {
            (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": "cooling down", "wait_ms": wait_ms}))).into_response()
        }
        Err(e) => refuse(StatusCode::SERVICE_UNAVAILABLE, e),
    }
}

/// The side panels: the leaderboard, the latest paints and the total.
async fn feed(State(app): State<App>) -> Response {
    let reader = &app.0.reader;
    let result = async {
        let leaders = reader.read::<Leader>(LEADERS_SQL, None).await?;
        let recent = reader.read::<Recent>(RECENT_SQL, None).await?;
        let total = reader.read::<Count>(TOTAL_SQL, None).await?;
        let mut served = Tally::default();
        [leaders.source, recent.source, total.source].into_iter().for_each(|s| served.add(s));
        let total = total.rows.first().map_or(0, |c| c.0);
        Ok::<_, String>(json!({"leaders": leaders.rows, "recent": recent.rows, "total": total, "served": served}))
    };
    result.await.map_or_else(|e| refuse(StatusCode::SERVICE_UNAVAILABLE, e), |v| Json(v).into_response())
}

/// Who answered the reads, how fast, the engine's health and Postgres's own transaction count.
async fn xray(State(app): State<App>) -> Json<Value> {
    let status = app.0.sg.status();
    Json(json!({
        "reads": app.0.reader.xray.report(),
        "bypass": app.0.reader.bypassed(),
        "engine": {
            "running": status.running,
            "lag_ms": status.lag.map(|lag| lag.as_secs_f64() * 1000.0),
            "queries": status.queries,
            "memory_bytes": status.memory_bytes,
            "restarts": status.restarts,
        },
        "postgres_transactions": db::transactions(&app.0.pool).await.ok(),
    }))
}

#[derive(Deserialize)]
struct Switch {
    on: bool,
}

/// Turns the bypass switch on or off: reads go straight to Postgres while it is on.
async fn bypass(State(app): State<App>, Json(switch): Json<Switch>) -> Json<Value> {
    app.0.reader.set_bypass(switch.on);
    Json(json!({"on": switch.on}))
}

/// Cuts Streamgres's change feed; it should reconnect on its own.
async fn chaos(State(app): State<App>) -> Response {
    db::cut_change_feed(&app.0.pool)
        .await
        .map_or_else(|e| refuse(StatusCode::SERVICE_UNAVAILABLE, e), |cut| Json(json!({"cut": cut})).into_response())
}

/// How many reads of one response each source answered.
#[derive(Default, serde::Serialize)]
struct Tally {
    memory: u32,
    postgres: u32,
    direct: u32,
    failed: u32,
}

impl Tally {
    fn add(&mut self, source: Source) {
        match source {
            Source::Memory => self.memory += 1,
            Source::Postgres => self.postgres += 1,
            Source::Direct => self.direct += 1,
            Source::Failed => self.failed += 1,
        }
    }
}

/// An SVG image from the assets, cached by the browser for a day.
fn svg(body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "image/svg+xml"), (header::CACHE_CONTROL, "public, max-age=86400")], body).into_response()
}

fn refuse(code: StatusCode, error: String) -> Response {
    (code, Json(json!({"error": error}))).into_response()
}
