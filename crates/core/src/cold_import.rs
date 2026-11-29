//! Encode initial cold segments directly from the same fields used by the native appender.
use crate::{
    privacy::hash,
    storage::{Incoming, RECORD_COLUMNS, RecordValues, content_digest, id, now},
};
use anyhow::{Result, bail, ensure};
use duckdb::{
    Connection, Statement, ToSql,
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
    basic::{Compression, ZstdLevel},
    file::properties::WriterProperties,
};
use std::{fs::OpenOptions, path::Path};

pub(crate) struct ImportParquet {
    records: SchemaRef,
    events: SchemaRef,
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
        })
    }

    pub(super) fn write(
        &self,
        conn: &Connection,
        instance: &str,
        rows: &[(Incoming, String)],
        records_path: &Path,
        events_path: &Path,
        level: i32,
    ) -> Result<()> {
        let mut records = Columns::new(&self.records)?;
        let mut events = Columns::new(&self.events)?;
        project_rows(
            conn,
            instance,
            rows,
            |values| records.push(values),
            |values| events.push(values),
        )?;
        let props = WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::try_new(level)?))
            .set_max_row_group_row_count(Some(2048))
            .build();
        records.write(records_path, &self.records, props.clone())?;
        events.write(events_path, &self.events, props)?;
        Ok(())
    }
}

pub(super) fn write_hot(
    conn: &Connection,
    instance: &str,
    rows: &[(Incoming, String)],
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
    rows: Vec<(Incoming, String)>,
    records_generation: i64,
    events_generation: i64,
) -> Result<()> {
    let mut records = conn.appender("cold_record_keys")?;
    let mut events = conn.appender("cold_event_keys")?;
    for (row, _) in rows {
        let key = id(instance, &row.kind, &row.source);
        let digest = content_digest(&row.data, &row.project, &row.thread, &row.run, &row.date)?;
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
        events.append_row(params![hash(&format!("{key}:{digest}")), events_generation])?;
    }
    records.flush()?;
    events.flush()?;
    Ok(())
}

fn project_rows(
    conn: &Connection,
    instance: &str,
    rows: &[(Incoming, String)],
    mut write_record: impl FnMut(&[&dyn ToSql]) -> Result<()>,
    mut write_event: impl FnMut(&[&dyn ToSql]) -> Result<()>,
) -> Result<()> {
    let captured = now();
    let mut lower = conn.prepare_cached("SELECT lower(?)")?;
    for (row, payload) in rows {
        let key = id(instance, &row.kind, &row.source);
        let digest = content_digest(&row.data, &row.project, &row.thread, &row.run, &row.date)?;
        let content = row
            .data
            .get("content_redacted")
            .unwrap_or(&serde_json::Value::Null);
        ensure!(
            content.is_string() || content.is_null(),
            "Unexpected initial search document type"
        );
        let search_text = content
            .as_str()
            .map(|s| lower_search(&mut lower, s))
            .transpose()?;
        RecordValues {
            row,
            key: &key,
            digest: &digest,
            instance,
            captured: &captured,
            payload,
            search_text: search_text.as_deref(),
        }
        .with_params(&mut write_record)?;
        write_event(params![
            hash(&format!("{key}:{digest}")),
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

fn lower_search(stmt: &mut Statement<'_>, mut text: &str) -> Result<String> {
    if text.is_ascii() {
        return Ok(text.to_ascii_lowercase());
    }
    // Match DuckDB's Unicode case mapping in a narrow projection. The function
    // maps code points independently, so UTF-8 boundaries preserve the result.
    let mut output = String::with_capacity(text.len());
    while !text.is_empty() {
        let mut end = text.len().min(32 * 1024);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let lowered = stmt.query_row([&text[..end]], |r| r.get::<_, String>(0))?;
        output.push_str(&lowered);
        text = &text[end..];
    }
    Ok(output)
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
        writer.write(&batch)?;
        writer.close()?;
        Ok(())
    }
}
