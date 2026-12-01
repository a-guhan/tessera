//! Every read the page makes. Each one goes through Streamgres, or straight to Postgres while the bypass switch is on.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Instant;

use deadpool_postgres::Pool;
use serde::Serialize;
use streamgres::{Row, Served, Sql, Streamgres, Ttl};

use crate::xray::{Source, Xray};

/// One chunk's painted pixels; unpainted pixels have no row.
pub const CHUNK_SQL: &str = "SELECT x, y, color FROM pixels WHERE chunk = $1";
/// The ten busiest painters.
pub const LEADERS_SQL: &str = "SELECT name, paints FROM painters ORDER BY paints DESC, id LIMIT 10";
/// The latest twenty paints.
pub const RECENT_SQL: &str = "SELECT id, x, y, color, painter, at_ms FROM paints ORDER BY id DESC LIMIT 20";
/// Every paint ever made.
pub const TOTAL_SQL: &str = "SELECT COUNT(*) FROM paints";

/// A row type the page reads, decoded from either source.
pub trait Record: Sized {
    /// From a Streamgres row, whose cells are in Postgres's binary format.
    fn from_cells(row: Cells<'_>) -> Option<Self>;
    /// From a row of the app's own connection.
    fn from_pg(row: &tokio_postgres::Row) -> Self;
}

/// A Streamgres row with typed getters.
pub struct Cells<'a>(Row<'a>);

impl Cells<'_> {
    /// An integer column of any width (int2, int4 or int8), big-endian.
    pub fn int(&self, column: usize) -> Option<i64> {
        self.0.bytes(column).and_then(big_endian_int)
    }

    /// A text column.
    pub fn text(&self, column: usize) -> Option<String> {
        self.0.bytes(column).map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }
}

/// A signed big-endian integer of 2, 4 or 8 bytes, as Postgres sends int2, int4 and int8.
pub fn big_endian_int(bytes: &[u8]) -> Option<i64> {
    Some(match bytes.len() {
        2 => i64::from(i16::from_be_bytes(bytes.try_into().ok()?)),
        4 => i64::from(i32::from_be_bytes(bytes.try_into().ok()?)),
        8 => i64::from_be_bytes(bytes.try_into().ok()?),
        _ => return None,
    })
}

/// A painted pixel: where it is and its color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Pixel {
    pub x: i32,
    pub y: i32,
    pub color: i32,
}

impl Record for Pixel {
    fn from_cells(row: Cells<'_>) -> Option<Self> {
        Some(Pixel { x: row.int(0)? as i32, y: row.int(1)? as i32, color: row.int(2)? as i32 })
    }
    fn from_pg(row: &tokio_postgres::Row) -> Self {
        Pixel { x: row.get(0), y: row.get(1), color: row.get(2) }
    }
}

/// A painter and how many pixels they have painted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Leader {
    pub name: String,
    pub paints: i64,
}

impl Record for Leader {
    fn from_cells(row: Cells<'_>) -> Option<Self> {
        Some(Leader { name: row.text(0)?, paints: row.int(1)? })
    }
    fn from_pg(row: &tokio_postgres::Row) -> Self {
        Leader { name: row.get(0), paints: row.get(1) }
    }
}

/// One paint from the history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Recent {
    pub id: i64,
    pub x: i32,
    pub y: i32,
    pub color: i32,
    pub painter: String,
    pub at_ms: i64,
}

impl Record for Recent {
    fn from_cells(row: Cells<'_>) -> Option<Self> {
        Some(Recent {
            id: row.int(0)?,
            x: row.int(1)? as i32,
            y: row.int(2)? as i32,
            color: row.int(3)? as i32,
            painter: row.text(4)?,
            at_ms: row.int(5)?,
        })
    }
    fn from_pg(row: &tokio_postgres::Row) -> Self {
        Recent {
            id: row.get(0),
            x: row.get(1),
            y: row.get(2),
            color: row.get(3),
            painter: row.get(4),
            at_ms: row.get(5),
        }
    }
}

/// A count.
pub struct Count(pub i64);

impl Record for Count {
    fn from_cells(row: Cells<'_>) -> Option<Self> {
        row.int(0).map(Count)
    }
    fn from_pg(row: &tokio_postgres::Row) -> Self {
        Count(row.get(0))
    }
}

/// A read's rows and who answered it.
pub struct Answer<T> {
    pub rows: Vec<T>,
    pub source: Source,
}

/// Sends each read to Streamgres or, while bypassed, to Postgres, and records every read in the X-ray.
pub struct Reader {
    sg: Streamgres,
    pool: Pool,
    bypass: AtomicBool,
    pub xray: Xray,
}

impl Reader {
    pub fn new(sg: Streamgres, pool: Pool) -> Self {
        Reader { sg, pool, bypass: AtomicBool::new(false), xray: Xray::default() }
    }

    pub fn bypassed(&self) -> bool {
        self.bypass.load(Relaxed)
    }

    pub fn set_bypass(&self, on: bool) {
        self.bypass.store(on, Relaxed);
    }

    /// Runs `sql` with an optional integer bind, from memory when Streamgres can answer.
    pub async fn read<T: Record>(&self, sql: &'static str, bind: Option<i32>) -> Result<Answer<T>, String> {
        if self.bypassed() {
            return self.read_postgres(sql, bind).await;
        }
        let mut query = Sql::new(sql);
        if let Some(value) = bind {
            query = query.bind(value);
        }
        // The wall is small, so its queries stay in memory for good.
        let (rows, trace) = self.sg.load_and_sync(query).ttl(Ttl::Forever).with_trace().await;
        let source = match trace.served {
            Served::Memory => Source::Memory,
            Served::Postgres => Source::Postgres,
            _ => Source::Failed,
        };
        self.xray.record(source, trace.took);
        let rows = rows.map_err(|e| e.to_string())?;
        Ok(Answer { rows: rows.iter().filter_map(|row| T::from_cells(Cells(row))).collect(), source })
    }

    /// The same read on the app's own connection, as an app without Streamgres would make it.
    async fn read_postgres<T: Record>(&self, sql: &'static str, bind: Option<i32>) -> Result<Answer<T>, String> {
        let started = Instant::now();
        let result = async {
            let client = self.pool.get().await.map_err(|e| e.to_string())?;
            match bind {
                Some(value) => client.query(sql, &[&value]).await,
                None => client.query(sql, &[]).await,
            }
            .map_err(|e| e.to_string())
        }
        .await;
        let source = if result.is_ok() { Source::Direct } else { Source::Failed };
        self.xray.record(source, started.elapsed());
        Ok(Answer { rows: result?.iter().map(T::from_pg).collect(), source })
    }
}

#[cfg(test)]
mod tests {
    use super::big_endian_int;

    /// Each integer width decodes, negatives included, and other widths are refused.
    #[test]
    fn integers_decode_at_every_width() {
        assert_eq!(big_endian_int(&7i16.to_be_bytes()), Some(7));
        assert_eq!(big_endian_int(&(-2i16).to_be_bytes()), Some(-2));
        assert_eq!(big_endian_int(&(-300i32).to_be_bytes()), Some(-300));
        assert_eq!(big_endian_int(&i64::MAX.to_be_bytes()), Some(i64::MAX));
        assert_eq!(big_endian_int(&[1, 2, 3]), None);
    }
}
