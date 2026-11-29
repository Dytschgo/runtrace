use anyhow::{Context, Result};
use rusqlite::{Connection, Row, params_from_iter};
use std::{collections::HashMap, sync::mpsc::sync_channel, time::Instant};

use super::{Options, ThreadMap, open_source};
use crate::config::Config;

const RANGE_ROWS: usize = 16;

pub(super) struct Projection<'a> {
    pub columns: &'a str,
    /// The table being read has alias `p`, even when it joins another table.
    pub from: &'a str,
    pub filter: &'a str,
    pub order: &'a str,
}

impl Projection<'_> {
    pub(super) fn visit<T: Send>(
        &self,
        source: &Connection,
        snapshot: Option<(&Config, &Options)>,
        threads: &ThreadMap,
        map: impl Fn(&Row<'_>) -> rusqlite::Result<T> + Sync,
        mut visit: impl FnMut(&str, T) -> Result<()>,
    ) -> Result<()> {
        let by_thread = format!(
            "FROM {} WHERE p.thread_id=?{}{}",
            self.from, self.filter, self.order
        );
        let Some((config, workers)) = snapshot.and_then(|(c, o)| {
            o.immutable_source_readers
                .filter(|&n| n > 1)
                .map(|n| (c, usize::from(n)))
        }) else {
            let mut stmt = source.prepare(&format!("SELECT {} {by_thread}", self.columns))?;
            for tid in threads.keys() {
                for row in stmt.query_map([tid], &map)? {
                    visit(tid, row?)?;
                }
            }
            return Ok(());
        };

        let start = Instant::now();
        // Plan from the thread indexes without materializing overflow payloads.
        // Both paths use the same observation order, including across batches.
        let mut ids = source.prepare(&format!("SELECT p.rowid {by_thread}"))?;
        let mut wanted = Vec::new();
        for tid in threads.keys() {
            for row in ids.query_map([tid], |row| row.get::<_, i64>(0))? {
                wanted.push((tid.as_str(), row?));
            }
        }
        let ranges: Vec<_> = wanted.chunks(RANGE_ROWS).collect();
        let workers = workers.min(ranges.len());
        let placeholders = vec!["?"; RANGE_ROWS].join(",");
        let sql = format!(
            "SELECT {},p.rowid FROM {} WHERE p.rowid BETWEEN ? AND ? AND p.rowid IN ({placeholders}) ORDER BY p.rowid",
            self.columns, self.from
        );
        std::thread::scope(|scope| -> Result<()> {
            let mut receivers = Vec::with_capacity(workers);
            for index in 0..workers {
                // Each worker can retain one range at a time. The consumer
                // drains ranges in source order, regardless of completion order.
                let (send, receive) = sync_channel(0);
                receivers.push(receive);
                let ranges = &ranges;
                let sql = &sql;
                let map = &map;
                scope.spawn(move || {
                    let result = (|| -> Result<()> {
                        let reader = open_source(config, true)?;
                        let mut stmt = reader.prepare(sql)?;
                        let rowid_column = stmt.column_count() - 1;
                        for range in ranges.iter().skip(index).step_by(workers) {
                            let ids = range.iter().map(|(_, id)| *id);
                            let lower = ids.clone().min().context("Empty SQLite range")?;
                            let upper = ids.clone().max().context("Empty SQLite range")?;
                            let args = [Some(lower), Some(upper)]
                                .into_iter()
                                .chain(ids.map(Some))
                                .chain(std::iter::repeat_n(None, RANGE_ROWS - range.len()));
                            let mut rows = stmt
                                .query_map(params_from_iter(args), |row| {
                                    Ok((row.get::<_, i64>(rowid_column)?, map(row)?))
                                })?
                                .collect::<rusqlite::Result<HashMap<_, _>>>()?;
                            let ordered = range
                                .iter()
                                .map(|(_, id)| {
                                    rows.remove(id)
                                        .context("Missing SQLite row in immutable source")
                                })
                                .collect::<Result<Vec<_>>>()?;
                            if send.send(Ok(ordered)).is_err() {
                                break;
                            }
                        }
                        Ok(())
                    })();
                    if let Err(error) = result {
                        let _ = send.send(Err(error));
                    }
                });
            }
            for (index, range) in ranges.iter().enumerate() {
                let rows = receivers[index % workers]
                    .recv()
                    .context("SQLite range reader stopped")??;
                for ((tid, _), row) in range.iter().zip(rows) {
                    visit(tid, row)?;
                }
            }
            Ok(())
        })?;
        tracing::debug!(
            target: "runtrace_import_profile",
            operation = "sqlite_ranges",
            projection = self.from,
            workers,
            rows = wanted.len(),
            elapsed_ms = start.elapsed().as_millis() as u64,
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_preserve_filtered_observation_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("history #1%.sqlite");
        let source = Connection::open(&path)?;
        source.execute_batch(
            "CREATE TABLE items(thread_id TEXT, ordinal INTEGER, selected BOOLEAN, payload TEXT)",
        )?;
        for i in -30i64..150 {
            source.execute(
                "INSERT INTO items(rowid,thread_id,ordinal,selected,payload) VALUES (?,?,?,?,?)",
                rusqlite::params![
                    i * 3,
                    if i % 2 == 0 { "a" } else { "b" },
                    -i,
                    i % 7 != 0,
                    format!("synthetic row {i}"),
                ],
            )?;
        }
        drop(source);
        let mut config: Config = toml::from_str(include_str!("../../../../config/default.toml"))?;
        config.source.sqlite_path = path.to_string_lossy().into_owned();
        let mut threads = ThreadMap::new();
        threads.insert("a".into(), serde_json::Value::Null);
        threads.insert("b".into(), serde_json::Value::Null);
        let projection = Projection {
            columns: "p.payload",
            from: "items p",
            filter: " AND p.selected",
            order: " ORDER BY p.ordinal",
        };
        let read = |readers| -> Result<_> {
            let options = Options {
                immutable_source_readers: Some(readers),
                ..Default::default()
            };
            let source = open_source(&config, true)?;
            let mut seen = Vec::new();
            projection.visit(
                &source,
                Some((&config, &options)),
                &threads,
                |row| row.get::<_, String>(0),
                |thread, payload| {
                    seen.push((thread.to_owned(), payload));
                    Ok(())
                },
            )?;
            Ok(seen)
        };
        let serial = read(1)?;
        assert!(serial.len() > RANGE_ROWS * 8);
        assert_eq!(read(4)?, serial);
        assert_eq!(read(8)?, serial);
        assert_eq!(read(12)?, serial);
        Ok(())
    }
}
