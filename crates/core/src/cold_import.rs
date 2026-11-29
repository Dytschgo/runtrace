//! Encode initial cold segments directly from the same fields used by the native appender.
use crate::{
    privacy::hash,
    storage::{Incoming, RECORD_COLUMNS, RecordValues, content_digest, id, now},
};
use anyhow::{Result, bail, ensure};
use duckdb::{
    Connection, ToSql,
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
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    fs::OpenOptions,
    path::Path,
};

const ROW_GROUP_ROWS: usize = 2048;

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

pub(crate) struct ImportParquet {
    records: SchemaRef,
    events: SchemaRef,
    lowercase: RefCell<HashMap<char, char>>,
}

pub(super) struct PreparedParquet {
    records: Columns,
    events: Columns,
    records_schema: SchemaRef,
    events_schema: SchemaRef,
}

impl ImportParquet {
    pub fn open(conn: &Connection) -> Result<Self> {
        fn schema(conn: &Connection, sql: &str) -> Result<SchemaRef> {
            Ok(conn.prepare(sql)?.stream_arrow([])?.get_schema())
        }
        Ok(Self {
            records: schema(
                conn,
                &format!("SELECT {RECORD_COLUMNS} FROM records LIMIT 0"),
            )?,
            events: schema(conn, "SELECT * FROM events LIMIT 0")?,
            lowercase: Default::default(),
        })
    }

    pub(super) fn prepare(
        &self,
        conn: &Connection,
        instance: &str,
        rows: &[PreparedRecord],
        stream_analytics: bool,
    ) -> Result<PreparedParquet> {
        let mut records = Columns::new(&self.records)?;
        let mut events = Columns::new(&self.events)?;
        let mut analytics = stream_analytics
            .then(|| conn.appender("import_records"))
            .transpose()?;
        project_rows(
            conn,
            instance,
            rows,
            &mut self.lowercase.borrow_mut(),
            |values| {
                if let Some(appender) = &mut analytics {
                    appender.append_row(values)?;
                }
                records.push(values)
            },
            |values| events.push(values),
        )?;
        if let Some(appender) = &mut analytics {
            appender.flush()?;
        }
        Ok(PreparedParquet {
            records,
            events,
            records_schema: self.records.clone(),
            events_schema: self.events.clone(),
        })
    }
}

impl PreparedParquet {
    pub(super) fn write(self, paths: [&Path; 2], level: i32) -> Result<()> {
        let props = WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::try_new(level)?))
            .set_max_row_group_row_count(Some(ROW_GROUP_ROWS))
            .build();
        self.records
            .write(paths[0], &self.records_schema, props.clone())?;
        self.events.write(paths[1], &self.events_schema, props)?;
        Ok(())
    }
}

pub(super) fn write_hot(
    conn: &Connection,
    parquet: &ImportParquet,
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
        |values| Ok(records.append_row(values)?),
        |values| Ok(events.append_row(values)?),
    )?;
    records.flush()?;
    events.flush()?;
    Ok(())
}

pub(super) fn append_keys(
    conn: &Connection,
    instance: &str,
    rows: Vec<PreparedRecord>,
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
    mut write_record: impl FnMut(&[&dyn ToSql]) -> Result<()>,
    mut write_event: impl FnMut(&[&dyn ToSql]) -> Result<()>,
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
        .with_params(&mut write_record)?;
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

    fn write(mut self, path: &Path, schema: &SchemaRef, props: WriterProperties) -> Result<()> {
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
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        let mut writer = ArrowWriter::try_new(file, schema.clone(), Some(props))?;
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
                    let encode = move || encode_column(column, field, array);
                    if wide(index) {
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
        Ok(())
    }
}

fn encode_column(
    mut writer: ArrowColumnWriter,
    field: &duckdb::arrow::datatypes::Field,
    array: &ArrayRef,
) -> Result<ArrowColumnChunk> {
    for leaf in compute_leaves(field, array)? {
        writer.write(&leaf)?;
    }
    Ok(writer.close()?)
}
