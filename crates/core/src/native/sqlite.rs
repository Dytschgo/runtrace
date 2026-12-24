//! Reads another program's SQLite file, and the few protobuf fields kept inside one.
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

pub(super) fn wal(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    name.into()
}

/// Opens read-only. With no pending log the file is opened as immutable, so not even SQLite's own helper files are made
/// or touched beside it.
pub(super) fn open(path: &Path) -> Result<Connection> {
    let pending = std::fs::metadata(wal(path)).is_ok_and(|m| m.len() > 0);
    let text = path.to_str().context("Path is not UTF-8")?;
    let db = if pending {
        Connection::open_with_flags(text, OpenFlags::SQLITE_OPEN_READ_ONLY)?
    } else {
        let mut uri = String::from("file:");
        let text = if cfg!(windows) {
            format!("/{}", text.trim_start_matches(r"\\?\").replace('\\', "/"))
        } else {
            text.to_string()
        };
        for byte in text.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
                uri.push(char::from(byte));
            } else {
                uri.push_str(&format!("%{byte:02X}"));
            }
        }
        uri.push_str("?mode=ro&immutable=1");
        Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?
    };
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(db)
}

pub(super) fn has_table(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [name],
        |r| r.get(0),
    )?)
}

#[derive(Clone, Copy)]
pub(super) enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

/// The fields of one protobuf message. Damaged data ends the list early.
pub(super) fn fields(mut data: &[u8]) -> Vec<(u64, Field<'_>)> {
    fn number(data: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (byte, rest) = data.split_first()?;
            *data = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    fn take<'a>(data: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        let (head, rest) = data.split_at_checked(n)?;
        *data = rest;
        Some(head)
    }
    let mut out = Vec::new();
    while let Some(key) = number(&mut data) {
        let value = match key & 7 {
            0 => number(&mut data).map(Field::Number),
            1 => take(&mut data, 8).map(Field::Bytes),
            2 => number(&mut data)
                .and_then(|n| take(&mut data, usize::try_from(n).ok()?))
                .map(Field::Bytes),
            5 => take(&mut data, 4).map(Field::Bytes),
            _ => None,
        };
        let Some(value) = value else { break };
        out.push((key >> 3, value));
    }
    out
}

fn at<'a>(data: &'a [u8], path: &[u64]) -> Option<Field<'a>> {
    let (last, parents) = path.split_last()?;
    let mut data = data;
    for step in parents {
        data = bytes(data, &[*step])?;
    }
    fields(data)
        .into_iter()
        .find_map(|(id, value)| (id == *last).then_some(value))
}
pub(super) fn bytes<'a>(data: &'a [u8], path: &[u64]) -> Option<&'a [u8]> {
    match at(data, path)? {
        Field::Bytes(bytes) => Some(bytes),
        Field::Number(_) => None,
    }
}
pub(super) fn text<'a>(data: &'a [u8], path: &[u64]) -> Option<&'a str> {
    std::str::from_utf8(bytes(data, path)?).ok()
}
pub(super) fn number(data: &[u8], path: &[u64]) -> Option<i64> {
    match at(data, path)? {
        Field::Number(n) => i64::try_from(n).ok(),
        Field::Bytes(_) => None,
    }
}
