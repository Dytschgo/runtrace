include!("projection_reader.rs");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config,
        importer::{Options, SourceSnapshot},
    };

    #[test]
    fn ranges_preserve_filtered_observation_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("history #1%.sqlite");
        let source = Connection::open(&path)?;
        source.execute_batch(
            "CREATE TABLE items(thread_id TEXT, ordinal INTEGER, selected BOOLEAN, payload TEXT)",
        )?;
        for i in -30i64..150 {
            source.execute(
                "INSERT INTO items(rowid,thread_id,ordinal,selected,payload) VALUES (?,?,?,?,?)",
                rusqlite::params![
                    i * 3,
                    if i % 2 == 0 { "a" } else { "b" },
                    -i,
                    i % 7 != 0,
                    format!("synthetic row {i}"),
                ],
            )?;
        }
        drop(source);
        let mut config: Config = toml::from_str(include_str!("../../../../config/default.toml"))?;
        config.source.sqlite_path = path.to_string_lossy().into_owned();
        let mut threads = ThreadMap::new();
        threads.insert("a".into(), serde_json::Value::Null);
        threads.insert("b".into(), serde_json::Value::Null);
        let projection = Projection {
            columns: "p.payload",
            from: "items p",
            filter: " AND p.selected",
            order: " ORDER BY p.ordinal",
        };
        let read = |readers| -> Result<_> {
            let options = Options {
                immutable_source_readers: Some(readers),
                ..Default::default()
            };
            let mut snapshot = SourceSnapshot::open(&config, &options)?;
            let mut seen = Vec::new();
            projection.visit(
                &snapshot.catalog,
                (readers > 1).then_some(snapshot.readers.as_mut_slice()),
                &threads,
                |_, row| Ok(row.get::<_, String>(0)?),
                |thread, payload| {
                    seen.push((thread.to_owned(), payload));
                    Ok(())
                },
            )?;
            Ok(seen)
        };
        let serial = read(1)?;
        assert!(serial.len() > RANGE_ROWS * 8);
        assert_eq!(read(4)?, serial);
        assert_eq!(read(8)?, serial);
        assert_eq!(read(12)?, serial);
        Ok(())
    }

    #[test]
    fn live_reader_group_keeps_its_wal_view_after_commit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("live.sqlite");
        let writer = Connection::open(&path)?;
        writer.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE items(value INTEGER);
             INSERT INTO items VALUES (1)",
        )?;
        let mut config: Config = toml::from_str(include_str!("../../../../config/default.toml"))?;
        config.source.sqlite_path = path.to_string_lossy().into_owned();
        let snapshot = SourceSnapshot::open(&config, &Options::default())?;
        assert!(!snapshot.readers.is_empty());
        writer.execute_batch("UPDATE items SET value=2; INSERT INTO items VALUES (3)")?;
        for reader in std::iter::once(&snapshot.catalog).chain(&snapshot.readers) {
            let value: i64 = reader.query_row("SELECT sum(value) FROM items", [], |r| r.get(0))?;
            assert_eq!(value, 1);
        }
        drop(snapshot);
        let fresh = SourceSnapshot::open(&config, &Options::default())?;
        let value: i64 = fresh
            .catalog
            .query_row("SELECT sum(value) FROM items", [], |r| r.get(0))?;
        assert_eq!(value, 5);
        Ok(())
    }
}
