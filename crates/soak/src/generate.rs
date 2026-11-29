//! Seeded generators and mutators shared by the components. Every value is synthetic.
use rand::{Rng, rngs::StdRng, seq::SliceRandom};
use serde_json::{Map, Value, json};

/// Strings that tend to break parsers, SQL, time handling and Unicode assumptions.
pub const NASTY: &[&str] = &[
    "",
    " ",
    "0",
    "-1",
    "null",
    "true",
    "NaN",
    "inf",
    "1e309",
    "-0",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775808",
    "18446744073709551616",
    "4294967296",
    "%",
    "_",
    "%_%",
    "\\",
    "'",
    "\"",
    "''",
    "?",
    "$1",
    "'; DROP TABLE records; --",
    "\u{0}",
    "a\u{0}b",
    "\u{202e}rtl",
    "\u{feff}bom",
    "e\u{301}",
    "ü",
    "日本語",
    "😀",
    "\u{10ffff}",
    "\r\n",
    "\t",
    "../..",
    "C:\\Users\\synthetic\\file.txt",
    "/home/synthetic/x",
    "provider:codex",
    "provider-thread:provider:claudeAgent:native-thread:abc",
    ":provider:",
    "provider:",
    "sk-ant-SYNTHETICSYNTHETICSYNTHETIC",
    "PASSWORD=synthetic-not-a-secret",
    "Bearer abcdefghijklmnop",
    "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----",
    "-----BEGIN PRIVATE KEY-----",
    "eyJabc.eyJdef.ghi",
    "postgres://user:pw@host/db",
    "Qk9HVVNCQVNFNjRibG9iMTIzNDU2Nzg5MGFiY2RlZmdoaWprbG1ub3Bx",
];

/// Times in and around the formats the code parses.
pub const TIMES: &[&str] = &[
    "2026-01-01T00:00:00Z",
    "2026-01-01T00:00:00.123456Z",
    "2026-01-01T00:00:00.123456789Z",
    "2026-01-01T01:00:00+01:00",
    "2026-01-01T00:00:00-23:59",
    "2026-01-01T00:00:00+23:59",
    "1970-01-01T00:00:00Z",
    "1969-12-31T23:59:59.999999Z",
    "0000-01-01T00:00:00Z",
    "0001-01-01T00:00:00Z",
    "9999-12-31T23:59:59.999999999Z",
    "9999-12-31T23:59:59+14:00",
    "2016-12-31T23:59:60Z",
    "2026-02-30T00:00:00Z",
    "2026-13-01T00:00:00Z",
    "2026-01-01",
    "2026-01-01 00:00:00",
    "2026-01-01T00:00:00",
    "2026-01-01 00:00:00.5",
    "2026-01-01t00:00:00z",
    "+275760-09-13T00:00:00Z",
    "2026-1-1T0:0:0Z",
    "not a time",
    "",
];

pub fn pick<'a, T>(rng: &mut StdRng, items: &'a [T]) -> &'a T {
    items.choose(rng).expect("a non-empty list")
}

/// A time near now, in the past year, as RFC 3339.
pub fn recent_time(rng: &mut StdRng) -> String {
    let base = chrono::DateTime::parse_from_rfc3339("2026-11-01T00:00:00Z").unwrap();
    let t = base - chrono::Duration::seconds(rng.gen_range(0..400 * 86_400));
    if rng.gen_bool(0.2) {
        t.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
    } else {
        t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }
}

pub fn time(rng: &mut StdRng) -> String {
    if rng.gen_bool(0.7) {
        recent_time(rng)
    } else {
        pick(rng, TIMES).to_string()
    }
}

pub fn integer(rng: &mut StdRng) -> Value {
    match rng.gen_range(0..10) {
        0 => json!(i64::MAX),
        1 => json!(i64::MIN),
        2 => json!(u64::MAX),
        3 => json!(-1),
        4 => json!(0),
        5 => json!(rng.gen_range(-1000..1000)),
        6 => json!(rng.gen_range(0..10_000_000_000u64)),
        7 => json!(u32::MAX as u64 + 1),
        8 => json!(i64::MAX as u64 + 1),
        _ => json!(rng.gen_range(0..100_000)),
    }
}

pub fn string(rng: &mut StdRng) -> String {
    match rng.gen_range(0..10) {
        0..=3 => pick(rng, NASTY).to_string(),
        4 => time(rng),
        5 => {
            let n = rng.gen_range(0..40);
            (0..n)
                .map(|_| char::from_u32(rng.gen_range(0..0x3000)).unwrap_or('?'))
                .collect()
        }
        6 => "x".repeat(rng.gen_range(500..5000)),
        7 => format!("synthetic-{}", rng.gen_range(0..20)),
        _ => {
            let n = rng.gen_range(1..12);
            (0..n)
                .map(|_| *pick(rng, b"abcdefghijklmnopqrstuvwxyz0123456789-_:/") as char)
                .collect()
        }
    }
}

/// Any JSON value, with keys drawn from `keys` most of the time so the code under test sees fields it reads.
pub fn value(rng: &mut StdRng, keys: &[&str], depth: u32) -> Value {
    let leaf = depth == 0 || rng.gen_bool(0.6);
    match rng.gen_range(0..if leaf { 6 } else { 8 }) {
        0 => Value::Null,
        1 => json!(rng.gen_bool(0.5)),
        2 => integer(rng),
        3 => json!(*pick(
            rng,
            &[0.5, -0.0, 1e300, -1e300, f64::MIN_POSITIVE, 3.25]
        )),
        4 | 5 => json!(string(rng)),
        6 => Value::Array(
            (0..rng.gen_range(0..5))
                .map(|_| value(rng, keys, depth - 1))
                .collect(),
        ),
        _ => {
            let mut m = Map::new();
            for _ in 0..rng.gen_range(0..6) {
                let k = if rng.gen_bool(0.8) && !keys.is_empty() {
                    pick(rng, keys).to_string()
                } else {
                    string(rng)
                };
                m.insert(k, value(rng, keys, depth - 1));
            }
            Value::Object(m)
        }
    }
}

/// A value nested `depth` levels deep, for recursion limits.
pub fn deep(depth: usize, array: bool) -> String {
    if array {
        format!("{}{}", "[".repeat(depth), "]".repeat(depth))
    } else {
        format!("{}1{}", "{\"a\":".repeat(depth), "}".repeat(depth))
    }
}

/// Changes one place in a JSON document: replaces a value, drops or adds a key, or changes a type.
pub fn mutate_value(rng: &mut StdRng, v: &mut Value, keys: &[&str]) {
    match v {
        Value::Object(m) if !m.is_empty() && rng.gen_bool(0.7) => {
            let k = m.keys().nth(rng.gen_range(0..m.len())).unwrap().clone();
            match rng.gen_range(0..5) {
                0 => {
                    m.remove(&k);
                }
                1 => {
                    m.insert(k, value(rng, keys, 2));
                }
                2 => {
                    let key = pick(rng, keys).to_string();
                    m.insert(key, value(rng, keys, 2));
                }
                _ => mutate_value(rng, m.get_mut(&k).unwrap(), keys),
            }
        }
        Value::Array(a) if !a.is_empty() && rng.gen_bool(0.7) => {
            let i = rng.gen_range(0..a.len());
            if rng.gen_bool(0.2) {
                a.remove(i);
            } else {
                mutate_value(rng, &mut a[i], keys);
            }
        }
        _ => *v = value(rng, keys, 2),
    }
}

/// Byte-level damage to a text input: flips, insertions, deletions, duplications and truncation.
pub fn mutate_bytes(rng: &mut StdRng, bytes: &mut Vec<u8>) {
    let len = bytes.len();
    match rng.gen_range(0..7) {
        0 if len > 0 => {
            let i = rng.gen_range(0..len);
            bytes[i] ^= 1 << rng.gen_range(0..8);
        }
        1 => {
            let i = rng.gen_range(0..=len);
            let token = pick(rng, NASTY).as_bytes().to_vec();
            bytes.splice(i..i, token);
        }
        2 if len > 0 => {
            let i = rng.gen_range(0..len);
            let j = (i + rng.gen_range(1..32)).min(len);
            bytes.drain(i..j);
        }
        3 if len > 0 => {
            let i = rng.gen_range(0..len);
            let j = (i + rng.gen_range(1..64)).min(len);
            let copy = bytes[i..j].to_vec();
            let at = rng.gen_range(0..=bytes.len());
            bytes.splice(at..at, copy);
        }
        4 if len > 0 => bytes.truncate(rng.gen_range(0..len)),
        5 => {
            let i = rng.gen_range(0..=len);
            let b = *pick(rng, b"{}[]\":,=\n'\\#.0");
            bytes.insert(i, b);
        }
        _ => {
            let i = rng.gen_range(0..=len);
            let b: u8 = rng.r#gen();
            bytes.insert(i, b);
        }
    }
}

/// Percent-encodes a query component, so any generated text reaches the server as that text.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
