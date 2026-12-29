use super::{e, Db, DbResult};
use rusqlite::params;
use serde::Serialize;
use std::collections::HashMap;

pub const BUCKET_MS: i64 = 15 * 60_000;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub total: i64,
    pub focused: i64,
}

pub type RuntimeBuckets = HashMap<(i64, String), Usage>;

#[derive(Debug, Serialize)]
pub struct RuntimeRow {
    pub app: String,
    pub display: String,
    pub total: i64,
    pub focused: i64,
}

impl Db {
    pub fn add_runtime(&self, buckets: &RuntimeBuckets) -> DbResult<()> {
        let tx = self.conn.unchecked_transaction().map_err(e)?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO runtime_buckets(bucket, app, total, focused) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(bucket, app) DO UPDATE SET total = total + excluded.total, focused = focused + excluded.focused",
                )
                .map_err(e)?;
            for ((bucket, app), usage) in buckets {
                stmt.execute(params![bucket, app, usage.total, usage.focused]).map_err(e)?;
            }
        }
        tx.commit().map_err(e)
    }

    pub fn delete_runtime(&self, start: i64, end: i64, app_key: Option<&str>) -> DbResult<usize> {
        self.conn
            .execute(
                "DELETE FROM runtime_buckets WHERE bucket < ?2 AND bucket + ?4 > ?1 AND (?3 IS NULL OR app = ?3)",
                params![start, end, app_key.map(crate::tracker::runtime_group), BUCKET_MS],
            )
            .map_err(e)
    }

    pub fn runtime_day(&self, start: i64, end: i64) -> DbResult<Vec<RuntimeRow>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT r.app, SUM(r.total), SUM(r.focused), a.display_name
                 FROM runtime_buckets r LEFT JOIN apps a ON a.key = r.app
                 WHERE r.bucket >= ?1 AND r.bucket < ?2
                 GROUP BY r.app ORDER BY 2 DESC, r.app",
            )
            .map_err(e)?;
        let rows = stmt
            .query_map(params![start, end], |r| {
                let app: String = r.get(0)?;
                let display = r
                    .get::<_, Option<String>>(3)?
                    .or_else(|| crate::seed::display_name(&app).map(str::to_owned))
                    .unwrap_or_else(|| crate::model::prettify(&app));
                Ok(RuntimeRow { app, display, total: r.get(1)?, focused: r.get(2)? })
            })
            .map_err(e)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(e)
    }
}
