use super::{e, Db, DbResult};
use rusqlite::params;
use serde::Serialize;
use std::collections::HashSet;

#[derive(Debug, Serialize)]
pub struct RuntimeRow {
    pub app: String,
    pub display: String,
    pub total: i64,
    pub focused: i64,
}

impl Db {
    // One transaction per sample, including both sides of a minute boundary.
    pub fn record_runtime(
        &self,
        mut start: i64,
        end: i64,
        apps: &HashSet<String>,
        focus: Option<&str>,
    ) -> DbResult<()> {
        if apps.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction().map_err(e)?;
        {
            let mut stmt=tx.prepare_cached("INSERT INTO runtime_minutes(bucket,app,total,focused) VALUES (?1,?2,?3,?4)
 ON CONFLICT(bucket,app) DO UPDATE SET total=total+excluded.total, focused=focused+excluded.focused").map_err(e)?;
            while start < end {
                let bucket = start.div_euclid(60000) * 60000;
                let next = end.min(bucket + 60000);
                for key in apps {
                    let ms = next - start;
                    stmt.execute(params![
                        bucket,
                        key,
                        ms,
                        if Some(key.as_str()) == focus { ms } else { 0 }
                    ])
                    .map_err(e)?;
                }
                start = next;
            }
        }
        tx.commit().map_err(e)
    }

    pub fn runtime_day(&self, start: i64, end: i64) -> DbResult<Vec<RuntimeRow>> {
        let mut stmt=self.conn.prepare("SELECT app,SUM(total),SUM(focused),display_name FROM runtime_minutes
 LEFT JOIN apps ON apps.key=app WHERE bucket>=?1 AND bucket<?2 GROUP BY app ORDER BY SUM(total) DESC,app").map_err(e)?;
        let rows = stmt
            .query_map(params![start, end], |r| {
                let app: String = r.get(0)?;
                let display = r
                    .get::<_, Option<String>>(3)?
                    .or_else(|| crate::seed::display_name(&app).map(str::to_owned))
                    .unwrap_or_else(|| crate::model::prettify(&app));
                Ok(RuntimeRow {
                    app,
                    display,
                    total: r.get(1)?,
                    focused: r.get(2)?,
                })
            })
            .map_err(e)?;
        rows.collect::<Result<_, _>>().map_err(e)
    }
}

#[test]
fn concurrent_midnight_persistence_and_deletion() {
    let path = std::env::temp_dir().join(format!(
        "ztally-runtime-{}-{}.sqlite",
        std::process::id(),
        chrono::Utc::now().timestamp_millis()
    ));
    let midnight = 86400000;
    let apps = HashSet::from(["chrome".into(), "steam".into()]);
    {
        let db = Db::open(&path).unwrap();
        db.record_runtime(midnight - 500, midnight + 500, &apps, Some("chrome"))
            .unwrap();
        db.record_runtime(midnight + 500, midnight + 1000, &apps, Some("steam"))
            .unwrap();
        assert!(db.spans_in(0, midnight * 2).unwrap().is_empty());
    }
    let db = Db::open(&path).unwrap();
    let rows = db.runtime_day(midnight, midnight * 2).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.total == 1000 && r.focused == 500));
    db.delete_spans(midnight, midnight * 2, Some("chrome"))
        .unwrap();
    assert_eq!(
        db.runtime_day(midnight, midnight * 2).unwrap()[0].app,
        "steam"
    );
    db.delete_spans(midnight, midnight * 2, None).unwrap();
    assert!(db.runtime_day(midnight, midnight * 2).unwrap().is_empty());
    assert_eq!(db.runtime_day(0, midnight).unwrap()[0].total, 500);
    db.wipe().unwrap();
    assert!(db.runtime_day(0, midnight * 2).unwrap().is_empty());
    drop(db);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn upgrade_v4_keeps_history_and_settings() {
    let old = Db::open_in_memory().unwrap();
    old.insert_span(100, 900, None, "", None, true).unwrap();
    old.set_kv("settings", r#"{"idleThresholdS":420}"#).unwrap();
    old.conn
        .execute_batch("DROP TABLE runtime_minutes; PRAGMA user_version=4;")
        .unwrap();
    let db = Db::init(old.conn).unwrap();
    assert_eq!(db.first_span_start().unwrap(), Some(100));
    assert_eq!(db.settings().idle_threshold_s, 420);
    assert_eq!(db.settings().runtime_mode, "focused");
    assert!(db.runtime_day(0, 60000).unwrap().is_empty());
}
