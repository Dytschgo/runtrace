use anyhow::{Context, Result};
use rusqlite::{Connection, Row, params_from_iter};
use std::{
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
                            let mut ordered = [const { None }; RANGE_ROWS];
                            let mut rows = stmt.query(params_from_iter(args))?;
                            while let Some(row) = rows.next()? {
                                let id = row.get::<_, i64>(rowid_column)?;
                                let index = range
                                    .iter()
                                    .position(|&(_, wanted)| wanted == id)
                                    .context("Unexpected SQLite row outside planned range")?;
                                let mapped = profile.then(Instant::now);
                                ordered[index] = Some(map(range[index].0, row)?);
                                if let Some(mapped) = mapped {
                                    normalize += mapped.elapsed();
                                }
                            }
                            let ordered = ordered
                                .into_iter()
                                .take(range.len())
                                .map(|row| row.context("Missing SQLite row in pinned source"))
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
