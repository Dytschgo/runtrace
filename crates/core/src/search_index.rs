//! A necessary-condition filter for substring search over redacted text.
//! Every trigram sets a bit. A hit is always checked with the original LIKE
//! predicate because unrelated trigrams can share bits or appear out of order.
use crate::analytics::Filter;
use anyhow::Result;
use duckdb::{
    Connection,
    core::{DataChunkHandle, Inserter, LogicalTypeHandle, LogicalTypeId},
    ffi::{duckdb_string_t, duckdb_uhugeint},
    types::DuckString,
    vscalar::{ScalarFunctionSignature, VScalar},
    vtab::arrow::WritableVector,
};
use std::collections::HashSet;

pub(crate) mod import;

fn postings(filter: &str) -> String {
    format!(
        "SELECT bucket,instance_id,project_id,model,provider_family,kind,
                unnest(runtrace_search_tokens(search_text)) AS token,
                struct_pack(at_us := at_us,id := id) AS document
         FROM analytics_records a WHERE search_text IS NOT NULL AND {filter}"
    )
}

fn grouped_postings(filter: &str) -> String {
    format!(
        "SELECT bucket,token,instance_id,project_id,model,provider_family,kind,list(document) documents
         FROM ({}) GROUP BY ALL ORDER BY bucket,token",
        postings(filter),
    )
}

pub(crate) fn rebuild(conn: &Connection) -> Result<()> {
    import::clear(conn)?;
    create_postings(conn)?;
    // Keep the token expansion bounded to one day at a time during a backfill.
    let mut groups = conn.prepare(
        "SELECT min(bucket),max(bucket) FROM analytics_records WHERE search_text IS NOT NULL
         GROUP BY bucket // 24 ORDER BY min(bucket) NULLS LAST",
    )?;
    let groups = groups
        .query_map([], |row| {
            Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?))
        })?
        .collect::<duckdb::Result<Vec<_>>>()?;
    for (first, last) in groups {
        let filter = first.zip(last).map_or_else(
            || "bucket IS NULL".to_string(),
            |(first, last)| format!("bucket BETWEEN {first} AND {last}"),
        );
        conn.execute_batch(&format!(
            "INSERT INTO analytics_search_postings {}",
            grouped_postings(&filter),
        ))?;
    }
    Ok(())
}

pub(crate) fn create_postings(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TABLE analytics_search_postings AS {}",
        grouped_postings("false"),
    ))?;
    Ok(())
}

/// The offline writer has exclusive access and publishes the read model only
/// after this returns. Commit each slice so nested list blocks from previous
/// slices can be evicted. A resumed build starts with an empty postings table.
pub(crate) fn rebuild_import(conn: &Connection) -> Result<()> {
    const SLICE_BYTES: u64 = 16 * 1024 * 1024;
    const SLICE_ROWS: i64 = 16 * 1024;
    import::clear(conn)?;
    create_postings(conn)?;
    let mut sizes = conn.prepare(
        "SELECT rowid,strlen(search_text) FROM analytics_records
         WHERE search_text IS NOT NULL ORDER BY rowid",
    )?;
    let mut slices = Vec::new();
    let mut current = None;
    for row in sizes.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, u64>(1)?)))? {
        let (id, size) = row?;
        current = Some(match current {
            Some((first, last, bytes))
                if bytes + size > SLICE_BYTES || id - first >= SLICE_ROWS =>
            {
                slices.push((first, last));
                (id, id, size)
            }
            Some((first, _, bytes)) => (first, id, bytes + size),
            None => (id, id, size),
        });
    }
    if let Some((first, last, _)) = current {
        slices.push((first, last));
    }
    // Disjoint slices may emit multiple lists for a bucket and token. Search
    // deduplicates documents after unnesting, and refresh replaces whole buckets.
    let mut insert = conn.prepare(&format!(
        "INSERT INTO analytics_search_postings {}",
        grouped_postings("a.rowid BETWEEN ? AND ?"),
    ))?;
    for (first, last) in slices {
        insert_slice(&mut insert, first, last)?;
    }
    Ok(())
}

fn insert_slice(insert: &mut duckdb::Statement<'_>, first: i64, last: i64) -> Result<()> {
    match insert.execute([first, last]) {
        Ok(_) => Ok(()),
        Err(error) if first < last && error.to_string().contains("Out of Memory") => {
            // A slice of very diverse text can expand to many more posting
            // groups than other slices of the same size. Retry the rolled-back
            // statement with two smaller ranges.
            let middle = first + (last - first) / 2;
            insert_slice(insert, first, middle)?;
            insert_slice(insert, middle + 1, last)
        }
        Err(error) => Err(error.into()),
    }
}

// Keep this projection in step with postings(), including the scope and sort
// columns that exact searches read directly from the index.
const CHANGED_DOCUMENTS: &str =
    "SELECT bucket,instance_id,project_id,model,provider_family,kind,at_us,id,search_text
     FROM analytics_records
     WHERE search_text IS NOT NULL AND id IN (SELECT id FROM analytics_changes)";

pub(crate) fn stage(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE analytics_search_before AS {CHANGED_DOCUMENTS}",
    ))?;
    Ok(())
}

pub(crate) fn refresh(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE analytics_dirty_search AS
         WITH updated AS ({CHANGED_DOCUMENTS})
         SELECT DISTINCT bucket FROM (
             (SELECT * FROM analytics_search_before EXCEPT SELECT * FROM updated)
             UNION ALL
             (SELECT * FROM updated EXCEPT SELECT * FROM analytics_search_before)
         );
         DROP TABLE analytics_search_before",
    ))?;
    let mut stmt = conn.prepare("SELECT DISTINCT bucket FROM analytics_dirty_search")?;
    let buckets = stmt
        .query_map([], |row| row.get::<_, Option<i64>>(0))?
        .collect::<duckdb::Result<Vec<_>>>()?;
    if !buckets.is_empty() {
        let filter = if let [Some(bucket)] = buckets.as_slice() {
            format!("bucket={bucket}")
        } else {
            "EXISTS(FROM analytics_dirty_search d WHERE d.bucket IS NOT DISTINCT FROM a.bucket)"
                .to_string()
        };
        conn.execute_batch(&format!(
            "DELETE FROM analytics_search_postings a WHERE {filter};
             DELETE FROM analytics_import_search_postings a WHERE {filter};
             DELETE FROM analytics_import_search_documents a WHERE {filter};
             INSERT INTO analytics_search_postings {}",
            grouped_postings(&filter),
        ))?;
    }
    Ok(())
}

fn matching_documents(range: &str, scope: &str) -> String {
    format!(
        "SELECT kind,unnest(documents) AS document FROM analytics_search_postings
         WHERE ({range}) AND contains(token,?) AND {scope}
         UNION ALL
         SELECT d.kind,struct_pack(at_us := d.at_us,id := d.id)
         FROM (SELECT segment,unnest(runtrace_import_matches(postings,?)) AS ordinal
               FROM analytics_import_search_postings WHERE ({range})) indexed
         JOIN analytics_import_search_documents d USING(segment,ordinal)
         WHERE {scope}"
    )
}

// An ASCII word fragment in a LIKE query must occur in one indexed token.
// The original predicate still checks phrases, wildcards, scopes and expiry.
fn fragment(query: &str) -> Option<String> {
    query
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .max_by_key(|part| part.len())
        .map(str::to_ascii_lowercase)
}

/// The block index stores the union of the signatures in each hour. Search
/// only opens a range whose signature can contain the term, and always checks
/// the actual text. Block order is the same as record order, including nulls.
pub(crate) fn page(
    conn: &Connection,
    predicate: &str,
    args: &[&dyn duckdb::ToSql],
    filters: &Filter,
    bounds: (Option<i64>, Option<i64>),
    expiry: i64,
) -> Result<Vec<String>> {
    let query = filters.q.as_deref().expect("search page has a query");
    let signature = needle(query);
    let fragment = fragment(query);
    let exact = filters.harness.is_none()
        && filters.status.is_none()
        && fragment
            .as_deref()
            .is_some_and(|term| term.eq_ignore_ascii_case(query));
    let (limit, mut offset) = (filters.limit.unwrap_or(100), filters.offset.unwrap_or(0));
    let (first, last) = (
        bounds.0.map(|at| at / crate::rollups::HOUR),
        bounds.1.map(|at| at / crate::rollups::HOUR),
    );
    let mut stmt = conn.prepare(
        "SELECT DISTINCT bucket FROM analytics_storage WHERE search_bits IS NOT NULL
         AND (? IS NULL OR (search_bits & CAST(? AS UHUGEINT))=CAST(? AS UHUGEINT))
         AND (? IS NULL OR bucket>=?) AND (? IS NULL OR bucket<=?)
         ORDER BY bucket DESC NULLS LAST",
    )?;
    let buckets: Vec<Option<i64>> = stmt
        .query_map(
            duckdb::params![signature, signature, signature, first, first, last, last],
            |row| row.get(0),
        )?
        .collect::<duckdb::Result<_>>()?;
    let mut ids = Vec::new();
    // Use larger ranges once the newest hours have been tried. This limits
    // query setup for sparse terms while keeping the common first page small.
    let mut start = 0;
    let mut width = 4;
    while start < buckets.len() && ids.len() < limit as usize {
        let end = (start + width).min(buckets.len());
        let chunk = &buckets[start..end];
        let numeric = chunk
            .iter()
            .flatten()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let range = match (
            chunk.first().copied().flatten(),
            chunk.last().copied().flatten(),
        ) {
            (Some(high), Some(low)) => {
                format!("bucket BETWEEN {low} AND {high} AND bucket IN ({numeric})")
            }
            (Some(_), None) => format!("bucket IN ({numeric}) OR bucket IS NULL"),
            _ => "bucket IS NULL".to_string(),
        };
        let filter = format!("FROM records WHERE ({range}) AND {predicate}");
        let remaining = limit - ids.len() as u32;
        if let Some(fragment) = &fragment {
            if exact {
                // A literal contained in an indexed token is necessarily in
                // the document. Use the posting dimensions to apply ordinary
                // scopes and the record time for expiry and pagination.
                let exact = ExactPage {
                    filters,
                    bounds,
                    expiry,
                    fragment,
                };
                if offset <= 256 {
                    for id in exact.read(conn, &range, remaining + offset, 0)? {
                        if offset == 0 {
                            ids.push(id);
                        } else {
                            offset -= 1;
                        }
                    }
                    start = end;
                    width = 32;
                    continue;
                }
                let matched = exact.read(conn, &range, remaining, offset)?;
                let skipped = if matched.is_empty() && offset != 0 {
                    exact.count(conn, &range)?
                } else {
                    offset
                };
                offset -= skipped;
                ids.extend(matched);
                start = end;
                width = 32;
                continue;
            }
            let mut verify = PostingPage {
                predicate,
                args,
                remaining,
                offset: &mut offset,
                ids: &mut ids,
            };
            read_postings(conn, &range, fragment, &mut verify)?;
            start = end;
            width = 4;
            continue;
        }
        // Small offsets fit in the same bounded TopN as the page. Consume
        // them while reading IDs instead of running the LIKE filter twice.
        if offset <= 256 {
            let take = offset + remaining;
            let mut params = args.to_vec();
            params.push(&take);
            for id in conn
                .prepare(&format!(
                    "SELECT id {filter} ORDER BY at_us DESC NULLS LAST,id LIMIT ?"
                ))?
                .query_map(params.as_slice(), |row| row.get(0))?
            {
                let id = id?;
                if offset == 0 {
                    ids.push(id);
                } else {
                    offset -= 1;
                }
            }
            start = end;
            width = 64;
            continue;
        }
        let count = conn.query_row(&format!("SELECT count(*) {filter}"), args, |row| {
            row.get::<_, u64>(0)
        })?;
        if count > u64::from(offset) {
            let mut params = args.to_vec();
            params.extend([&remaining as &dyn duckdb::ToSql, &offset]);
            for id in conn
                .prepare(&format!(
                    "SELECT id {filter} ORDER BY at_us DESC NULLS LAST,id LIMIT ? OFFSET ?"
                ))?
                .query_map(params.as_slice(), |row| row.get(0))?
            {
                ids.push(id?);
            }
            offset = 0;
        } else {
            offset -= count as u32;
        }
        start = end;
        width = 64;
    }
    Ok(ids)
}

struct ExactPage<'a> {
    filters: &'a Filter,
    bounds: (Option<i64>, Option<i64>),
    expiry: i64,
    fragment: &'a str,
}

impl ExactPage<'_> {
    fn matches(&self, range: &str) -> Result<(String, Vec<&dyn duckdb::ToSql>)> {
        let f = self.filters;
        let mut scoped = Vec::new();
        let mut args = vec![&self.fragment as &dyn duckdb::ToSql];
        for (dimension, value) in [
            ("instance_id", &f.instance),
            ("project_id", &f.project),
            ("model", &f.model),
            ("provider_family", &f.provider),
        ] {
            if let Some(value) = value {
                scoped.push(format!("{dimension}=?"));
                args.push(value);
            }
        }
        let scope = if scoped.is_empty() {
            "true".to_string()
        } else {
            scoped.join(" AND ")
        };
        let mut conditions = vec![format!(
            "(kind IN ('prompt','answer','tool','agent') AND at_us<{}) IS NOT TRUE",
            self.expiry,
        )];
        for (op, bound) in [(" >= ", self.bounds.0), (" <= ", self.bounds.1)] {
            if let Some(bound) = bound {
                conditions.push(format!("at_us{op}{bound}"));
            }
        }
        if let Some((at, id)) = f.page_boundary()? {
            // The filter parser permits only hexadecimal cursor IDs.
            let key = "coalesce(at_us,CAST('-9223372036854775808' AS BIGINT))";
            conditions.push(format!("({key}<{at} OR ({key}={at} AND id>'{id}'))"));
        }
        let condition = conditions.join(" AND ");
        let documents = matching_documents(range, &scope);
        args.extend_from_within(..);
        Ok((
            format!(
                "SELECT DISTINCT document.id AS id,document.at_us AS at_us
             FROM ({documents}) WHERE {condition}"
            ),
            args,
        ))
    }

    fn read(&self, conn: &Connection, range: &str, limit: u32, offset: u32) -> Result<Vec<String>> {
        let (page, args) = self.matches(range)?;
        Ok(conn.prepare(&format!(
            "SELECT id FROM ({page}) ORDER BY at_us DESC NULLS LAST,id LIMIT {limit} OFFSET {offset}"
        ))?.query_map(args.as_slice(), |r| r.get(0))?.collect::<duckdb::Result<_>>()?)
    }

    fn count(&self, conn: &Connection, range: &str) -> Result<u32> {
        let (page, args) = self.matches(range)?;
        Ok(conn.query_row(
            &format!("SELECT count(*) FROM ({page})"),
            args.as_slice(),
            |r| r.get(0),
        )?)
    }
}

struct PostingPage<'a, 'sql> {
    predicate: &'sql str,
    args: &'sql [&'sql dyn duckdb::ToSql],
    remaining: u32,
    offset: &'a mut u32,
    ids: &'a mut Vec<String>,
}

fn read_postings(
    conn: &Connection,
    range: &str,
    fragment: &str,
    page: &mut PostingPage<'_, '_>,
) -> Result<()> {
    let documents = matching_documents(range, "true");
    let mut matches = conn.prepare(&format!(
        "SELECT DISTINCT document.id,document.at_us
         FROM ({documents})
         ORDER BY document.at_us DESC NULLS LAST,document.id"
    ))?;
    let mut candidates = matches.query_map([fragment, fragment], |row| row.get::<_, String>(0))?;
    while page.remaining > 0 {
        let batch = candidates
            .by_ref()
            .take(256)
            .collect::<duckdb::Result<Vec<_>>>()?;
        if batch.is_empty() {
            break;
        }
        let params = std::iter::repeat_n("?", batch.len())
            .collect::<Vec<_>>()
            .join(",");
        let mut args = batch
            .iter()
            .map(|id| id as &dyn duckdb::ToSql)
            .collect::<Vec<_>>();
        args.extend_from_slice(page.args);
        // Probe the ID index before checking all secondary filters. No
        // unrelated record in these time buckets participates in the query.
        let mut checked = conn.prepare(&format!(
            "SELECT id FROM (SELECT * FROM records WHERE id IN ({params}) OFFSET 0)
             WHERE {} ORDER BY at_us DESC NULLS LAST,id",
            page.predicate,
        ))?;
        for id in checked.query_map(args.as_slice(), |row| row.get::<_, String>(0))? {
            let id = id?;
            if *page.offset > 0 {
                *page.offset -= 1;
            } else {
                page.ids.push(id);
                page.remaining -= 1;
                if page.remaining == 0 {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn signature(text: &[u8]) -> u128 {
    let mut bits = 0;
    for gram in text.windows(3) {
        let key = u32::from_le_bytes([gram[0], gram[1], gram[2], 0]);
        bits |= 1u128 << (key.wrapping_mul(0x9e37_79b1) >> 25);
        if bits == u128::MAX {
            break;
        }
    }
    bits
}

pub(crate) fn needle(text: &str) -> Option<String> {
    (text.len() >= 3 && text.is_ascii() && !text.contains(['%', '_']))
        .then(|| signature(text.to_ascii_lowercase().as_bytes()).to_string())
}

pub(crate) fn register(conn: &Connection) -> duckdb::Result<()> {
    conn.register_scalar_function::<Signature>("runtrace_trigrams")?;
    conn.register_scalar_function::<Tokens>("runtrace_search_tokens")?;
    import::register(conn)
}

struct Tokens;

fn distinct_tokens<'a>(
    text: &'a [u8],
    distinct: &mut HashSet<&'a [u8]>,
    mut emit: impl FnMut(&'a [u8]),
) {
    // Match [a-z0-9]+ and deduplicate within one document before emitting.
    for token in text.split(|b| !(b.is_ascii_lowercase() || b.is_ascii_digit())) {
        if !token.is_empty() && distinct.insert(token) {
            emit(token);
        }
    }
    distinct.clear();
}

impl VScalar for Tokens {
    type State = ();

    fn invoke(
        _: &(),
        input: &mut DataChunkHandle,
        output: &mut dyn WritableVector,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let source = input.flat_vector(0);
        let mut lists = output.list_vector();
        let mut distinct = HashSet::new();
        let mut tokens = Vec::new();
        for row in 0..input.len() {
            if source.row_is_null(row as u64) {
                lists.set_null(row);
                continue;
            }
            // The signature guarantees VARCHAR and each slot lives for the
            // duration of the call, including strings stored inline.
            let value = unsafe { &mut *source.as_mut_ptr::<duckdb_string_t>().add(row) };
            let first = tokens.len();
            distinct_tokens(DuckString::new(value).as_bytes(), &mut distinct, |token| {
                tokens.push(token);
            });
            lists.set_entry(row, first, tokens.len() - first);
        }
        let child = lists.child(tokens.len());
        for (index, token) in tokens.iter().enumerate() {
            child.insert(index, *token);
        }
        lists.try_set_len(tokens.len())?;
        Ok(())
    }

    fn signatures() -> Vec<ScalarFunctionSignature> {
        let text = LogicalTypeId::Varchar.into();
        let tokens = LogicalTypeHandle::list(&text);
        vec![ScalarFunctionSignature::exact(vec![text], tokens)]
    }
}

struct Signature;

impl VScalar for Signature {
    type State = ();

    fn invoke(
        _: &(),
        input: &mut DataChunkHandle,
        output: &mut dyn WritableVector,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let source = input.flat_vector(0);
        let mut target = output.flat_vector();
        for row in 0..input.len() {
            if source.row_is_null(row as u64) {
                target.set_null(row);
                continue;
            }
            // The signature guarantees VARCHAR input and UHUGEINT output.
            let mut value = unsafe { source.as_mut_ptr::<duckdb_string_t>().add(row).read() };
            let bits = signature(DuckString::new(&mut value).as_str().as_bytes());
            let value = duckdb_uhugeint {
                lower: bits as u64,
                upper: (bits >> 64) as u64,
            };
            unsafe { target.as_mut_ptr::<duckdb_uhugeint>().add(row).write(value) };
        }
        Ok(())
    }

    fn signatures() -> Vec<ScalarFunctionSignature> {
        vec![ScalarFunctionSignature::exact(
            vec![LogicalTypeId::Varchar.into()],
            LogicalTypeId::UHugeint.into(),
        )]
    }
}
