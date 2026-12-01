//! What the app sends to Postgres itself: the schema, the paint, the chaos button and Postgres's own counters.

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use tokio_postgres::NoTls;

use crate::wall::Paint;

/// The tables. `paints` is the history; `pixels` and `painters` are its current state.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS painters (
    id      bigserial UNIQUE,
    name    text   PRIMARY KEY,
    paints  bigint NOT NULL,
    last_ms bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS pixels (
    x       int  NOT NULL,
    y       int  NOT NULL,
    chunk   int  NOT NULL,
    color   int  NOT NULL,
    painter text NOT NULL,
    PRIMARY KEY (x, y)
);
CREATE INDEX IF NOT EXISTS pixels_by_chunk ON pixels (chunk);
CREATE TABLE IF NOT EXISTS paints (
    id      bigserial PRIMARY KEY,
    x       int    NOT NULL,
    y       int    NOT NULL,
    color   int    NOT NULL,
    painter text   NOT NULL,
    at_ms   bigint NOT NULL
);
";

/// The publication Streamgres follows; creating it needs rights the app may not have, so a failure only warns.
const PUBLICATION: &str = "
DO $$ BEGIN
    CREATE PUBLICATION streamgres FOR TABLES IN SCHEMA public;
EXCEPTION WHEN duplicate_object THEN NULL;
END $$;
";

/// One paint as one statement: take the painter's turn if the cooldown has passed, then set the pixel and log it.
/// When the turn is refused, the later inserts select nothing and no row comes back.
const PAINT: &str = "
WITH turn AS (
    INSERT INTO painters (name, paints, last_ms) VALUES ($1, 1, $5)
    ON CONFLICT (name) DO UPDATE SET paints = painters.paints + 1, last_ms = $5
        WHERE painters.last_ms <= $5 - $6
    RETURNING name
), pixel AS (
    INSERT INTO pixels (x, y, chunk, color, painter)
    SELECT $2, $3, $7, $4, name FROM turn
    ON CONFLICT (x, y) DO UPDATE SET color = EXCLUDED.color, painter = EXCLUDED.painter
)
INSERT INTO paints (x, y, color, painter, at_ms)
SELECT $2, $3, $4, name, $5 FROM turn
RETURNING id
";

/// A pool of the app's own connections, for writes and for reads that bypass Streamgres.
pub fn pool(database_url: &str) -> Result<Pool, String> {
    let config: tokio_postgres::Config = database_url.parse().map_err(|e| format!("DATABASE_URL: {e}"))?;
    let manager = Manager::from_config(config, NoTls, ManagerConfig { recycling_method: RecyclingMethod::Fast });
    Pool::builder(manager).max_size(16).build().map_err(|e| e.to_string())
}

/// Creates the tables and, when allowed, the publication.
pub async fn install(pool: &Pool) -> Result<(), String> {
    let client = pool.get().await.map_err(|e| format!("connecting to Postgres: {e}"))?;
    client.batch_execute(SCHEMA).await.map_err(|e| format!("creating the tables: {e}"))?;
    if let Err(e) = client.batch_execute(PUBLICATION).await {
        eprintln!("could not create the publication ({e}); Streamgres will say what to run");
    }
    Ok(())
}

/// What became of a paint.
#[derive(Debug, PartialEq, Eq)]
pub enum Painted {
    /// Written; the id of its row in `paints`.
    Done(i64),
    /// Refused: the painter must wait this many more milliseconds.
    Wait(i64),
}

/// Writes a checked paint at time `now_ms`, if the painter's cooldown has passed.
pub async fn paint(pool: &Pool, paint: &Paint, chunk: i32, now_ms: i64, cooldown_ms: i64) -> Result<Painted, String> {
    let client = pool.get().await.map_err(|e| e.to_string())?;
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); 7] =
        [&paint.name, &paint.x, &paint.y, &paint.color, &now_ms, &cooldown_ms, &chunk];
    if let Some(row) = client.query_opt(PAINT, &params).await.map_err(|e| e.to_string())? {
        return Ok(Painted::Done(row.get(0)));
    }
    let last: i64 = client
        .query_one("SELECT last_ms FROM painters WHERE name = $1", &[&paint.name])
        .await
        .map_err(|e| e.to_string())?
        .get(0);
    Ok(Painted::Wait((last + cooldown_ms - now_ms).max(1)))
}

/// Cuts Streamgres's change feed by ending every replication connection to this database; returns how many it ended.
pub async fn cut_change_feed(pool: &Pool) -> Result<i64, String> {
    let client = pool.get().await.map_err(|e| e.to_string())?;
    let sql = "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
               WHERE backend_type = 'walsender' AND datname = current_database()";
    Ok(client.query_one(sql, &[]).await.map_err(|e| e.to_string())?.get(0))
}

/// How many transactions Postgres has committed in this database, so the page can show its load.
pub async fn transactions(pool: &Pool) -> Result<i64, String> {
    let client = pool.get().await.map_err(|e| e.to_string())?;
    let sql = "SELECT xact_commit FROM pg_stat_database WHERE datname = current_database()";
    Ok(client.query_one(sql, &[]).await.map_err(|e| e.to_string())?.get(0))
}
