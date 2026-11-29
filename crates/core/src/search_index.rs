//! A necessary-condition filter for substring search over redacted text.
//! Every trigram sets a bit. A hit is always checked with the original LIKE
//! predicate because unrelated trigrams can share bits or appear out of order.
use anyhow::Result;
use duckdb::{
    Connection,
    core::{DataChunkHandle, LogicalTypeId},
    ffi::{duckdb_string_t, duckdb_uhugeint},
    types::DuckString,
    vscalar::{ScalarFunctionSignature, VScalar},
    vtab::arrow::WritableVector,
};

/// The block index stores the union of the signatures in each hour. Search
/// only opens a range whose signature can contain the term, and always checks
/// the actual text. Block order is the same as record order, including nulls.
pub(crate) fn page(
    conn: &Connection,
    predicate: &str,
    args: &[&dyn duckdb::ToSql],
    signature: Option<&str>,
    bounds: (Option<i64>, Option<i64>),
    page: (u32, u32),
) -> Result<Vec<String>> {
    let (limit, mut offset) = page;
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
    conn.register_scalar_function::<Signature>("runtrace_trigrams")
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
