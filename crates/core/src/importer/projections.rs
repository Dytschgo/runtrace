use anyhow::{Context, Result};
use rusqlite::{Connection, Row, params_from_iter};
use std::{
    collections::HashMap,
    sync::mpsc::sync_channel,
    time::{Duration, Instant},
};

use super::ThreadMap;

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
        readers: Option<&mut [Connection]>,
        threads: &ThreadMap,
        map: impl Fn(&str, &Row<'_>) -> Result<T> + Sync,
        mut visit: impl FnMut(&str, T) -> Result<()>,
    ) -> Result<()> {
        let by_thread = format!(
            "FROM {} WHERE p.thread_id=?{}{}",
            self.from, self.filter, self.order
        );
        let Some(readers) = readers.filter(|readers| !readers.is_empty()) else {
            let mut stmt = source.prepare(&format!("SELECT {} {by_thread}", self.columns))?;
            for tid in threads.keys() {
                let mut rows = stmt.query([tid])?;
                while let Some(row) = rows.next()? {
                    visit(tid, map(tid, row)?)?;
                }
            }
            return Ok(());
        };

        let start = Instant::now();
        let profile = tracing::enabled!(target: "runtrace_import_profile", tracing::Level::TRACE);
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
        let workers = readers.len().min(ranges.len());
        let placeholders = vec!["?"; RANGE_ROWS].join(",");
        let sql = format!(
            "SELECT {},p.rowid FROM {} WHERE p.rowid BETWEEN ? AND ? AND p.rowid IN ({placeholders}) ORDER BY p.rowid",
            self.columns, self.from
        );
        let planned = start.elapsed();
        let mut wait = Duration::ZERO;
        std::thread::scope(|scope| -> Result<()> {
            let mut receivers = Vec::with_capacity(workers);
            for (index, reader) in readers.iter_mut().take(workers).enumerate() {
                // Each worker can retain one range at a time. The consumer
                // drains ranges in source order, regardless of completion order.
                let (send, receive) = sync_channel(0);
                receivers.push(receive);
                let ranges = &ranges;
                let sql = &sql;
                let map = &map;
                scope.spawn(move || {
                    let started = Instant::now();
                    let mut normalize = Duration::ZERO;
                    let mut send_wait = Duration::ZERO;
                    let mut count = 0;
                    let result = (|| -> Result<()> {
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
                            let tids: HashMap<_, _> =
                                range.iter().map(|&(tid, id)| (id, tid)).collect();
                            let mut result = HashMap::with_capacity(range.len());
                            let mut rows = stmt.query(params_from_iter(args))?;
                            while let Some(row) = rows.next()? {
                                let id = row.get::<_, i64>(rowid_column)?;
                                let mapped = profile.then(Instant::now);
                                result.insert(id, map(tids[&id], row)?);
                                if let Some(mapped) = mapped {
                                    normalize += mapped.elapsed();
                                }
                            }
                            let ordered = range
                                .iter()
                                .map(|(_, id)| {
                                    result
                                        .remove(id)
                                        .context("Missing SQLite row in pinned source")
                                })
                                .collect::<Result<Vec<_>>>()?;
                            count += ordered.len();
                            let sending = profile.then(Instant::now);
                            let sent = send.send(Ok(ordered));
                            if let Some(sending) = sending {
                                send_wait += sending.elapsed();
                            }
                            if sent.is_err() {
                                break;
                            }
                        }
                        Ok(())
                    })();
                    if let Err(error) = result {
                        let _ = send.send(Err(error));
                    }
                    let elapsed = started.elapsed();
                    tracing::trace!(
                        target: "runtrace_import_profile",
                        operation = "sqlite_range_worker",
                        projection = self.from,
                        worker = index,
                        rows = count,
                        elapsed_us = elapsed.as_micros() as u64,
                        read_and_order_us = elapsed.saturating_sub(normalize + send_wait).as_micros() as u64,
                        normalize_us = normalize.as_micros() as u64,
                        send_wait_us = send_wait.as_micros() as u64,
                    );
                });
            }
            for (index, range) in ranges.iter().enumerate() {
                let receiving = profile.then(Instant::now);
                let rows = receivers[index % workers]
                    .recv()
                    .context("SQLite range reader stopped")??;
                if let Some(receiving) = receiving {
                    wait += receiving.elapsed();
                }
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
            plan_us = planned.as_micros() as u64,
            receive_wait_us = wait.as_micros() as u64,
            elapsed_ms = start.elapsed().as_millis() as u64,
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config,
        importer::{Options, SourceSnapshot},
    };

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
            let mut snapshot = SourceSnapshot::open(&config, &options)?;
            let mut seen = Vec::new();
            projection.visit(
                &snapshot.catalog,
                (readers > 1).then_some(snapshot.readers.as_mut_slice()),
                &threads,
                |_, row| Ok(row.get::<_, String>(0)?),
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

    #[test]
    fn live_reader_group_keeps_its_wal_view_after_commit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("live.sqlite");
        let writer = Connection::open(&path)?;
        writer.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE items(value INTEGER);
             INSERT INTO items VALUES (1)",
        )?;
        let mut config: Config = toml::from_str(include_str!("../../../../config/default.toml"))?;
        config.source.sqlite_path = path.to_string_lossy().into_owned();
        let snapshot = SourceSnapshot::open(&config, &Options::default())?;
        assert!(!snapshot.readers.is_empty());
        writer.execute_batch("UPDATE items SET value=2; INSERT INTO items VALUES (3)")?;
        for reader in std::iter::once(&snapshot.catalog).chain(&snapshot.readers) {
            let value: i64 = reader.query_row("SELECT sum(value) FROM items", [], |r| r.get(0))?;
            assert_eq!(value, 1);
        }
        drop(snapshot);
        let fresh = SourceSnapshot::open(&config, &Options::default())?;
        let value: i64 = fresh
            .catalog
            .query_row("SELECT sum(value) FROM items", [], |r| r.get(0))?;
        assert_eq!(value, 5);
        Ok(())
    }
}
