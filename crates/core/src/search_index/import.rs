//! Sorted posting runs written with the records and revisions they index.
use anyhow::{Context, Result};
use duckdb::{
    Connection,
    core::{DataChunkHandle, LogicalTypeHandle, LogicalTypeId},
    ffi::duckdb_string_t,
    params,
    types::DuckString,
    vscalar::{ScalarFunctionSignature, VScalar},
    vtab::arrow::WritableVector,
};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use memchr::memmem::Finder;
use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    time::Instant,
};

const POSTING_TABLE: &str = "analytics_import_search_postings";
const RUN_TEXT_BYTES: usize = 1024 * 1024;

pub(crate) fn open(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS analytics_import_search_postings (
           bucket BIGINT, segment BIGINT, postings BLOB
         );
         CREATE TABLE IF NOT EXISTS analytics_import_search_documents (
           segment BIGINT, ordinal USMALLINT, bucket BIGINT, at_us BIGINT, id VARCHAR,
           kind VARCHAR, instance_id VARCHAR, project_id VARCHAR, model VARCHAR, provider_family VARCHAR
         )",
    )?;
    Ok(())
}

pub(crate) fn clear(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "DELETE FROM analytics_import_search_postings; DELETE FROM analytics_import_search_documents",
    )?;
    Ok(())
}

pub(crate) struct Document {
    id: String,
    bucket: Option<i64>,
    text: String,
}

impl Document {
    pub(crate) fn new(id: &str, date: &str, text: String) -> Self {
        let bucket =
            crate::storage::parse_time(date).map(|at| at.timestamp_micros() / crate::rollups::HOUR);
        Self {
            id: id.to_owned(),
            bucket,
            text,
        }
    }
}

pub(crate) fn append_documents(conn: &Connection, segment: i64) -> Result<()> {
    // Runs assign ordinals by the same ID order. Use the projected dimensions
    // for filtering and only store each document's identity once per segment.
    conn.execute(
        "INSERT INTO analytics_import_search_documents
         SELECT ?, CAST(row_number() OVER (ORDER BY id) - 1 AS USMALLINT),
                bucket,at_us,id,kind,instance_id,project_id,model,provider_family
         FROM import_projected WHERE search_text IS NOT NULL",
        [segment],
    )?;
    Ok(())
}

pub(crate) struct Runs(Vec<Block>);

struct Block {
    bucket: Option<i64>,
    bytes: Vec<u8>,
}

impl Runs {
    pub(crate) fn build(mut documents: Vec<Document>) -> Result<Self> {
        let started = Instant::now();
        let mut first = 0;
        let mut bytes = 0;
        let mut blocks = Vec::new();
        let mut groups = 0;
        if !documents.is_empty() {
            tracing::trace!(target: "runtrace_import_profile", operation = "initial_posting_build_started");
        }
        documents.sort_unstable_by(|left, right| left.id.cmp(&right.id));
        for (index, doc) in documents.iter().enumerate() {
            if index > first && bytes + doc.text.len() > RUN_TEXT_BYTES {
                groups += build_run(&mut blocks, first, &documents[first..index])?;
                first = index;
                bytes = 0;
            }
            bytes += doc.text.len();
        }
        if first < documents.len() {
            groups += build_run(&mut blocks, first, &documents[first..])?;
        }
        tracing::trace!(target: "runtrace_import_profile", operation = "initial_posting_runs",
            documents = documents.len(), groups, blocks = blocks.len(),
            encoded_bytes = blocks.iter().map(|block| block.bytes.len()).sum::<usize>(),
            elapsed_us = started.elapsed().as_micros() as u64);
        Ok(Self(blocks))
    }

    pub(crate) fn append(self, conn: &Connection, segment: i64) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let started = Instant::now();
        tracing::trace!(target: "runtrace_import_profile", operation = "initial_posting_append_started");
        let mut postings = conn.appender(POSTING_TABLE)?;
        for block in self.0 {
            postings.append_row(params![block.bucket, segment, block.bytes])?;
        }
        postings.flush()?;
        tracing::trace!(target: "runtrace_import_profile", operation = "initial_posting_append",
            elapsed_us = started.elapsed().as_micros() as u64);
        Ok(())
    }
}

struct Ordinals {
    first: u16,
    rest: Vec<u16>,
}

fn build_run(blocks: &mut Vec<Block>, first: usize, documents: &[Document]) -> Result<usize> {
    let mut buckets = HashMap::<Option<i64>, HashMap<&[u8], Ordinals>>::new();
    let mut distinct = HashSet::new();
    for (offset, doc) in documents.iter().enumerate() {
        let ordinal = u16::try_from(first + offset)?;
        let groups = buckets.entry(doc.bucket).or_default();
        super::distinct_tokens(doc.text.as_bytes(), &mut distinct, |token| {
            groups
                .entry(token)
                .and_modify(|list| list.rest.push(ordinal))
                .or_insert_with(|| Ordinals {
                    first: ordinal,
                    rest: Vec::new(),
                });
        });
    }
    let mut buckets: Vec<_> = buckets.into_iter().collect();
    buckets.sort_unstable_by_key(|(bucket, _)| *bucket);
    let groups_count = buckets.iter().map(|(_, groups)| groups.len()).sum();
    let mut raw = Vec::new();
    for (bucket, groups) in buckets {
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_unstable_by_key(|(term, _)| *term);
        if groups.is_empty() {
            continue;
        }
        raw.clear();
        // Each term has a 32-bit byte length and 16-bit document count,
        // followed by the ASCII term and its 16-bit ordinals, little-endian.
        for (term, list) in groups {
            raw.extend(u32::try_from(term.len())?.to_le_bytes());
            raw.extend(u16::try_from(list.rest.len() + 1)?.to_le_bytes());
            raw.extend_from_slice(term);
            raw.extend(list.first.to_le_bytes());
            for ordinal in list.rest {
                raw.extend(ordinal.to_le_bytes());
            }
        }
        let size = u32::try_from(raw.len())?.to_le_bytes().to_vec();
        let mut encoder = ZlibEncoder::new(size, Compression::fast());
        encoder.write_all(&raw)?;
        blocks.push(Block {
            bucket,
            bytes: encoder.finish()?,
        });
    }
    Ok(groups_count)
}

pub(super) fn register(conn: &Connection) -> duckdb::Result<()> {
    conn.register_scalar_function::<Matches>("runtrace_import_matches")
}

struct Matches;

impl VScalar for Matches {
    type State = ();

    fn invoke(
        _: &(),
        input: &mut DataChunkHandle,
        output: &mut dyn WritableVector,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let blocks = input.flat_vector(0);
        let fragments = input.flat_vector(1);
        let mut lists = output.list_vector();
        let mut ordinals = Vec::new();
        let mut distinct = HashSet::new();
        let mut bytes = Vec::new();
        for row in 0..input.len() {
            if blocks.row_is_null(row as u64) || fragments.row_is_null(row as u64) {
                lists.set_null(row);
                continue;
            }
            // The signature guarantees a string slot in both independent
            // vectors, valid for the duration of this call.
            let block = unsafe { &mut *blocks.as_mut_ptr::<duckdb_string_t>().add(row) };
            let fragment = unsafe { &mut *fragments.as_mut_ptr::<duckdb_string_t>().add(row) };
            let mut block = DuckString::new(block);
            let mut fragment = DuckString::new(fragment);
            let first = ordinals.len();
            bytes.clear();
            let (size, encoded) = block
                .as_bytes()
                .split_at_checked(4)
                .context("Truncated posting block")?;
            let size = u32::from_le_bytes(size.try_into()?);
            ZlibDecoder::new(encoded)
                .take(u64::from(size) + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() != size as usize {
                return Err("Incorrect posting block length".into());
            }
            let needle = Finder::new(fragment.as_bytes());
            let mut rest = bytes.as_slice();
            while !rest.is_empty() {
                let (header, body) = rest
                    .split_at_checked(6)
                    .context("Truncated posting header")?;
                let length = u32::from_le_bytes(header[..4].try_into()?) as usize;
                let count = u16::from_le_bytes(header[4..].try_into()?) as usize;
                let (term, documents) = body
                    .split_at_checked(length)
                    .context("Truncated posting term")?;
                let (documents, next) = documents
                    .split_at_checked(count * 2)
                    .context("Truncated posting ordinals")?;
                if needle.find(term).is_some() {
                    for ordinal in documents.chunks_exact(2) {
                        let ordinal = u16::from_le_bytes(ordinal.try_into()?);
                        if distinct.insert(ordinal) {
                            ordinals.push(ordinal);
                        }
                    }
                }
                rest = next;
            }
            distinct.clear();
            lists.set_entry(row, first, ordinals.len() - first);
        }
        let mut child = lists.child(ordinals.len());
        // The declared child type and Rust slice both contain unsigned 16-bit integers.
        unsafe { child.copy(&ordinals) };
        lists.try_set_len(ordinals.len())?;
        Ok(())
    }

    fn signatures() -> Vec<ScalarFunctionSignature> {
        vec![ScalarFunctionSignature::exact(
            vec![LogicalTypeId::Blob.into(), LogicalTypeId::Varchar.into()],
            LogicalTypeHandle::list(&LogicalTypeId::USmallint.into()),
        )]
    }
}
