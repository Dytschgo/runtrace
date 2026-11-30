//! Encode initial cold segments directly from the same fields used by the native appender.
use super::{Publication, TABLES, segment_name};
use crate::{
    privacy::hash,
    search_index::import::Document as SearchDocument,
    storage::{Incoming, RECORD_COLUMNS, RecordValues, Store, content_digest, id, now},
};
use anyhow::{Result, bail, ensure};
use duckdb::{
    Connection, ToSql, appender_params_from_iter,
    arrow::{
        array::{ArrayRef, BooleanBuilder, Int32Builder, Int64Builder, StringBuilder},
        datatypes::{DataType, SchemaRef},
        record_batch::RecordBatch,
    },
    params,
    types::{ToSqlOutput, ValueRef},
};
use parquet::{
    arrow::ArrowWriter,
    arrow::arrow_writer::{ArrowColumnChunk, ArrowColumnWriter, compute_leaves},
    basic::{Compression, ZstdLevel},
    file::properties::WriterProperties,
    schema::types::ColumnPath,
};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::{self, Write},
    path::Path,
    time::Instant,
};

const ROW_GROUP_ROWS: usize = 2048;
const RESERVATION_BATCHES: usize = 32;
const COMMIT_BATCHES: usize = 4;
const COMMIT_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

pub(super) struct PreparedRecord {
    pub row: Incoming,
    pub payload: String,
    key: String,
    digest: String,
    event: String,
}

impl PreparedRecord {
    pub fn new(instance: &str, row: Incoming, payload: String) -> Result<Self> {
        let key = id(instance, &row.kind, &row.source);
        let digest = content_digest(&row.data, &row.project, &row.thread, &row.run, &row.date)?;
        let event = hash(&format!("{key}:{digest}"));
        Ok(Self {
            row,
            payload,
            key,
            digest,
            event,
        })
    }

    pub(super) fn release_payload(&mut self) {
        self.row.data = serde_json::Value::Null;
        self.payload = String::new();
    }
}

pub(crate) struct ImportParquet<'a> {
    conn: &'a Connection,
    records: SchemaRef,
    events: SchemaRef,
    lowercase: RefCell<HashMap<char, char>>,
    reservations: VecDeque<[Publication; 2]>,
    pending: Option<duckdb::Transaction<'a>>,
    pending_batches: usize,
    pending_payload_bytes: usize,
    pub(crate) group_commits: bool,
}

pub(super) struct PreparedParquet {
    records: Columns,
    events: Columns,
    records_schema: SchemaRef,
    events_schema: SchemaRef,
}

impl<'a> ImportParquet<'a> {
    pub fn open(conn: &'a Connection) -> Result<Self> {
        fn schema(conn: &Connection, sql: &str) -> Result<SchemaRef> {
            Ok(conn.prepare(sql)?.stream_arrow([])?.get_schema())
        }
        Ok(Self {
            conn,
            records: schema(
                conn,
                &format!("SELECT {RECORD_COLUMNS} FROM records LIMIT 0"),
            )?,
            events: schema(conn, "SELECT * FROM events LIMIT 0")?,
            lowercase: Default::default(),
            reservations: VecDeque::new(),
            pending: None,
            pending_batches: 0,
            pending_payload_bytes: 0,
            group_commits: false,
        })
    }

    pub(crate) fn flush(&mut self, store: &Store) -> Result<()> {
        if let Some(transaction) = self.pending.take() {
            let started = Instant::now();
            store.commit_read_model(transaction)?;
            tracing::trace!(
                target: "runtrace_import_profile",
                operation = "initial_commit_group",
                batches = self.pending_batches,
                elapsed_us = started.elapsed().as_micros() as u64,
            );
            self.pending_batches = 0;
            self.pending_payload_bytes = 0;
        }
        Ok(())
    }

    pub(crate) fn discard_pending(&mut self) -> bool {
        let pending = self.pending.take().is_some() || self.pending_batches != 0;
        self.pending_batches = 0;
        self.pending_payload_bytes = 0;
        pending
    }

    pub(super) fn flush_for_batch(&mut self, store: &Store, payload_bytes: usize) -> Result<()> {
        if self.pending_payload_bytes.saturating_add(payload_bytes) > COMMIT_PAYLOAD_BYTES {
            self.flush(store)?;
        }
        Ok(())
    }

    pub(super) fn begin_batch(&mut self) -> Result<()> {
        if self.pending.is_none() {
            self.pending = Some(self.conn.unchecked_transaction()?);
        }
        Ok(())
    }

    pub(super) fn finish_batch(&mut self, store: &Store, payload_bytes: usize) -> Result<()> {
        self.pending_batches += 1;
        self.pending_payload_bytes = self.pending_payload_bytes.saturating_add(payload_bytes);
        if self.pending_batches >= COMMIT_BATCHES
            || self.pending_payload_bytes >= COMMIT_PAYLOAD_BYTES
        {
            self.flush(store)?;
        }
        Ok(())
    }

    pub(super) fn reserve(
        &mut self,
        store: &Store,
        directory: &Path,
        offline_stream: bool,
    ) -> Result<[Publication; 2]> {
        if self.reservations.is_empty() {
            // Reservations must survive a failed or interrupted publication.
            self.flush(store)?;
            // File names are cheap to hold. Durably reserve a window at once
            // so each data batch needs only its publication commit.
            let intent = store.conn.unchecked_transaction()?;
            let count = if offline_stream {
                RESERVATION_BATCHES
            } else {
                1
            };
            let reservations = (0..count)
                .map(|_| {
                    Ok([
                        Publication::reserve(&intent, directory, segment_name(TABLES[0]))?,
                        Publication::reserve(&intent, directory, segment_name(TABLES[1]))?,
                    ])
                })
                .collect::<Result<_>>()?;
            intent.commit()?;
            self.reservations = reservations;
        }
        let next = self.reservations.front().expect("reserved import paths");
        ensure!(
            next[0].final_path.parent() == Some(directory),
            "Archive directory changed during import"
        );
        Ok(self
            .reservations
            .pop_front()
            .expect("reserved import paths"))
    }

    pub(crate) fn invalidate_reservations(&mut self) {
        self.reservations.clear();
    }

    pub(crate) fn release_reservations(self, conn: &Connection) -> Result<()> {
        if self.reservations.is_empty() {
            return Ok(());
        }
        let tx = conn.unchecked_transaction()?;
        for unused in self.reservations.iter().flatten() {
            unused.complete(&tx)?;
        }
        Ok(tx.commit()?)
    }

    pub(super) fn prepare(
        &self,
        conn: &Connection,
        instance: &str,
        rows: &[PreparedRecord],
        stream_analytics: bool,
    ) -> Result<(PreparedParquet, Vec<SearchDocument>)> {
        let mut records = Columns::new(&self.records)?;
        let mut events = Columns::new(&self.events)?;
        let mut documents = Vec::new();
        let mut analytics = stream_analytics
            .then(|| conn.appender("import_records"))
            .transpose()?;
        let data_column = RECORD_COLUMNS
            .split(',')
            .position(|name| name == "data")
            .unwrap();
        project_rows(
            conn,
            instance,
            rows,
            &mut self.lowercase.borrow_mut(),
            |data, values| {
                if let Some(appender) = &mut analytics {
                    if let Some(data) = data.as_object().filter(|data| {
                        data.contains_key("content_redacted")
                            || data.contains_key("content_ciphertext")
                    }) {
                        // Projection only reads data to measure the document
                        // after removing these two fields. Keep the original
                        // JSON characters and search text in their own columns.
                        let retained: BTreeMap<_, _> = data
                            .iter()
                            .filter(|(key, _)| {
                                !matches!(key.as_str(), "content_redacted" | "content_ciphertext")
                            })
                            .collect();
                        let metadata = serde_json::to_string(&retained)?;
                        let (before, rest) = values.split_at(data_column);
                        appender.append_row(appender_params_from_iter(
                            before
                                .iter()
                                .copied()
                                .chain([&metadata as &dyn ToSql])
                                .chain(rest[1..].iter().copied()),
                        ))?;
                    } else {
                        appender.append_row(values)?;
                    }
                }
                records.push(values)
            },
            |values| events.push(values),
            |key, date, text| {
                if stream_analytics {
                    documents.push(SearchDocument::new(key, date, text));
                }
            },
        )?;
        if let Some(appender) = &mut analytics {
            appender.flush()?;
        }
        Ok((
            PreparedParquet {
                records,
                events,
                records_schema: self.records.clone(),
                events_schema: self.events.clone(),
            },
            documents,
        ))
    }
}

impl PreparedParquet {
    pub(super) fn publish(
        self,
        [records, events]: [&Publication; 2],
        level: i32,
        count: i64,
        parallel: bool,
    ) -> Result<[String; 2]> {
        let props = WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::try_new(level)?))
            .set_max_row_group_row_count(Some(ROW_GROUP_ROWS))
            // These wide columns usually have a distinct document per row.
            // Compress them directly without filling a dictionary first.
            .set_column_dictionary_enabled(ColumnPath::from("data"), false)
            .set_column_dictionary_enabled(ColumnPath::from("search_text"), false)
            .build();
        let record_props = props.clone();
        let write = |columns: Columns, schema: SchemaRef, file: &Publication, props, table| {
            let started = Instant::now();
            let digest = columns.write(&file.temporary, &schema, props)?;
            let encoded = started.elapsed();
            file.publish()?;
            tracing::trace!(
                target: "runtrace_import_profile",
                operation = "initial_parquet_worker",
                table,
                rows = count,
                encode_us = encoded.as_micros() as u64,
                file_sync_us = (started.elapsed() - encoded).as_micros() as u64,
            );
            Ok::<_, anyhow::Error>(digest)
        };
        let write_records = || {
            write(
                self.records,
                self.records_schema,
                records,
                record_props,
                "records",
            )
        };
        let write_events = || write(self.events, self.events_schema, events, props, "events");
        if parallel {
            std::thread::scope(|scope| {
                let events_worker = scope.spawn(write_events);
                let records = write_records();
                let events = events_worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("Initial event Parquet writer stopped"))?;
                Ok([records?, events?])
            })
        } else {
            Ok([write_records()?, write_events()?])
        }
    }
}

pub(super) fn write_hot(
    conn: &Connection,
    parquet: &ImportParquet<'_>,
    instance: &str,
    rows: &[PreparedRecord],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let names = RECORD_COLUMNS.split(',').collect::<Vec<_>>();
    let mut records = conn.appender_with_columns("records", &names)?;
    let mut events = conn.appender("events")?;
    project_rows(
        conn,
        instance,
        rows,
        &mut parquet.lowercase.borrow_mut(),
        |_, values| Ok(records.append_row(values)?),
        |values| Ok(events.append_row(values)?),
        |_, _, _| {},
    )?;
    records.flush()?;
    events.flush()?;
    Ok(())
}

pub(super) fn append_keys(
    conn: &Connection,
    instance: &str,
    rows: &[PreparedRecord],
    records_generation: i64,
    events_generation: i64,
) -> Result<()> {
    let mut records = conn.appender("cold_record_keys")?;
    let mut events = conn.appender("cold_event_keys")?;
    for PreparedRecord {
        row,
        key,
        digest,
        event,
        ..
    } in rows
    {
        records.append_row(params![
            key,
            records_generation,
            instance,
            row.kind,
            row.source,
            row.project,
            row.thread,
            row.date,
            digest,
            row.updated,
            row.version,
        ])?;
        events.append_row(params![event, events_generation])?;
    }
    records.flush()?;
    events.flush()?;
    Ok(())
}

pub(super) fn append_bounds(
    conn: &Connection,
    rows: &[PreparedRecord],
    generation: i64,
    digest: &str,
) -> Result<()> {
    let mut bounds = BTreeMap::<&str, (Option<i64>, Option<i64>)>::new();
    for PreparedRecord { row, .. } in rows {
        let (first, last) = bounds.entry(&row.kind).or_default();
        if let Some(at) = crate::storage::parse_time(&row.date) {
            let at = at.timestamp_micros();
            *first = Some(first.map_or(at, |x| x.min(at)));
            *last = Some(last.map_or(at, |x| x.max(at)));
        }
    }
    let mut appender = conn.appender("cold_record_bounds")?;
    for (kind, (first, last)) in bounds {
        appender.append_row(params![generation, digest, kind, first, last])?;
    }
    Ok(appender.flush()?)
}

fn project_rows(
    conn: &Connection,
    instance: &str,
    rows: &[PreparedRecord],
    lowercase: &mut HashMap<char, char>,
    mut write_record: impl FnMut(&serde_json::Value, &[&dyn ToSql]) -> Result<()>,
    mut write_event: impl FnMut(&[&dyn ToSql]) -> Result<()>,
    mut write_search: impl FnMut(&str, &str, String),
) -> Result<()> {
    let captured = now();
    let mut search = |text: &str| -> Result<String> {
        if text.is_ascii() {
            return Ok(text.to_ascii_lowercase());
        }
        let mut output = String::with_capacity(text.len());
        for ch in text.chars() {
            output.push(if ch.is_ascii() {
                ch.to_ascii_lowercase()
            } else {
                match lowercase.entry(ch) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        // DuckDB lower() applies a one-to-one UTF-8 mapping.
                        // Cache distinct code points, independent of the document.
                        let mut buffer = [0; 4];
                        let input: &str = ch.encode_utf8(&mut buffer);
                        let converted: String = conn
                            .prepare_cached("SELECT lower(?)")?
                            .query_row([input], |row| row.get(0))?;
                        let mut chars = converted.chars();
                        let lower = chars
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("Empty lowercase mapping"))?;
                        ensure!(chars.next().is_none(), "Expanded lowercase mapping");
                        *entry.insert(lower)
                    }
                }
            });
        }
        Ok(output)
    };
    for PreparedRecord {
        row,
        payload,
        key,
        digest,
        event,
    } in rows
    {
        let content = row
            .data
            .get("content_redacted")
            .unwrap_or(&serde_json::Value::Null);
        ensure!(
            content.is_string() || content.is_null(),
            "Unexpected initial search document type"
        );
        let search_text = content.as_str().map(&mut search).transpose()?;
        RecordValues {
            row,
            key,
            digest,
            instance,
            captured: &captured,
            payload,
            search_text: search_text.as_deref(),
        }
        .with_params(|values| write_record(&row.data, values))?;
        if let Some(search_text) = search_text {
            write_search(key, &row.date, search_text);
        }
        write_event(params![
            event,
            key,
            format!("{}.observed", row.kind),
            row.date,
            captured,
            digest,
            instance,
            row.project,
            row.thread,
            row.quality,
            row.capture_source,
            row.version,
            row.updated,
        ])?;
    }
    Ok(())
}

struct Columns(Vec<Column>);

enum Column {
    Text(StringBuilder),
    Integer(Int32Builder),
    Bigint(Int64Builder),
    Boolean(BooleanBuilder),
}

impl Columns {
    fn new(schema: &SchemaRef) -> Result<Self> {
        let columns = schema
            .fields()
            .iter()
            .map(|field| {
                Ok(match field.data_type() {
                    DataType::Utf8 => Column::Text(StringBuilder::new()),
                    DataType::Int32 => Column::Integer(Int32Builder::new()),
                    DataType::Int64 => Column::Bigint(Int64Builder::new()),
                    DataType::Boolean => Column::Boolean(BooleanBuilder::new()),
                    other => bail!("Unsupported initial Parquet field type: {other}"),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self(columns))
    }

    fn push(&mut self, values: &[&dyn ToSql]) -> Result<()> {
        ensure!(
            self.0.len() == values.len(),
            "Initial Parquet column count mismatch"
        );
        for (column, value) in self.0.iter_mut().zip(values) {
            let output = value.to_sql()?;
            let value = match &output {
                ToSqlOutput::Borrowed(value) => *value,
                ToSqlOutput::Owned(value) => ValueRef::from(value),
                _ => bail!("Unsupported initial Parquet value"),
            };
            match (column, value) {
                (Column::Text(b), ValueRef::Text(v)) => b.append_value(std::str::from_utf8(v)?),
                (Column::Text(b), ValueRef::Null) => b.append_null(),
                (Column::Integer(b), ValueRef::Int(v)) => b.append_value(v),
                (Column::Integer(b), ValueRef::BigInt(v)) => b.append_value(v.try_into()?),
                (Column::Integer(b), ValueRef::Null) => b.append_null(),
                (Column::Bigint(b), ValueRef::BigInt(v)) => b.append_value(v),
                (Column::Bigint(b), ValueRef::Int(v)) => b.append_value(i64::from(v)),
                (Column::Bigint(b), ValueRef::Null) => b.append_null(),
                (Column::Boolean(b), ValueRef::Boolean(v)) => b.append_value(v),
                (Column::Boolean(b), ValueRef::Null) => b.append_null(),
                _ => bail!("Initial Parquet column type mismatch"),
            }
        }
        Ok(())
    }

    fn write(mut self, path: &Path, schema: &SchemaRef, props: WriterProperties) -> Result<String> {
        let arrays = self
            .0
            .iter_mut()
            .map(|column| -> ArrayRef {
                match column {
                    Column::Text(b) => std::sync::Arc::new(b.finish()),
                    Column::Integer(b) => std::sync::Arc::new(b.finish()),
                    Column::Bigint(b) => std::sync::Arc::new(b.finish()),
                    Column::Boolean(b) => std::sync::Arc::new(b.finish()),
                }
            })
            .collect();
        let batch = RecordBatch::try_new(schema.clone(), arrays)?;
        let mut file = DigestFile {
            file: OpenOptions::new().write(true).create_new(true).open(path)?,
            digest: Sha256::new(),
        };
        let mut writer = ArrowWriter::try_new(&mut file, schema.clone(), Some(props))?;
        let wide = |index: usize| {
            matches!(schema.field(index).name().as_str(), "data" | "search_text")
                && batch.column(index).get_array_memory_size() >= 64 * 1024
        };
        if (0..batch.num_columns()).any(wide) && batch.num_rows() <= ROW_GROUP_ROWS {
            let (mut file, factory) = writer.into_serialized_writer()?;
            let columns = factory.create_column_writers(0)?;
            ensure!(
                columns.len() == batch.num_columns(),
                "Unexpected initial Parquet fields"
            );
            let mut group = file.next_row_group()?;
            std::thread::scope(|scope| -> Result<()> {
                let mut pending = Vec::new();
                let mut chunks = Vec::with_capacity(columns.len());
                for (index, column) in columns.into_iter().enumerate() {
                    let field = schema.field(index);
                    let array = batch.column(index);
                    let parallel = wide(index);
                    let encode = move || encode_column(column, field, array, parallel);
                    if parallel {
                        pending.push((index, scope.spawn(encode)));
                    } else {
                        chunks.push((index, encode()?));
                    }
                }
                for (index, worker) in pending {
                    let chunk = worker
                        .join()
                        .map_err(|_| anyhow::anyhow!("Initial Parquet encoder stopped"))??;
                    chunks.push((index, chunk));
                }
                chunks.sort_unstable_by_key(|(index, _)| *index);
                for (_, chunk) in chunks {
                    chunk.append_to_row_group(&mut group)?;
                }
                Ok(())
            })?;
            group.close()?;
            file.close()?;
        } else {
            writer.write(&batch)?;
            writer.close()?;
        }
        Ok(hex::encode(file.digest.finalize()))
    }
}

struct DigestFile {
    file: File,
    digest: Sha256,
}

impl Write for DigestFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.digest.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn encode_column(
    mut writer: ArrowColumnWriter,
    field: &duckdb::arrow::datatypes::Field,
    array: &ArrayRef,
    parallel: bool,
) -> Result<ArrowColumnChunk> {
    let started = parallel.then(Instant::now);
    for leaf in compute_leaves(field, array)? {
        writer.write(&leaf)?;
    }
    let chunk = writer.close()?;
    if let Some(started) = started {
        tracing::trace!(
            target: "runtrace_import_profile",
            operation = "initial_parquet_column",
            column = field.name().as_str(),
            elapsed_us = started.elapsed().as_micros() as u64,
        );
    }
    Ok(chunk)
}
