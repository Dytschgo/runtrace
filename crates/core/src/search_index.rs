//! A necessary-condition filter for substring search over redacted text.
//! Every trigram sets a bit. A hit is always checked with the original LIKE
//! predicate because unrelated trigrams can share bits or appear out of order.
use duckdb::{
    Connection,
    core::{DataChunkHandle, LogicalTypeId},
    ffi::{duckdb_string_t, duckdb_uhugeint},
    types::DuckString,
    vscalar::{ScalarFunctionSignature, VScalar},
    vtab::arrow::WritableVector,
};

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
