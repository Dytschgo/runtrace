use super::Store;
use crate::config::Config;
use anyhow::{Context, Result};
use duckdb::Connection;

const DEFERRED: &str = "cold:frozen_primary_indexes";
const KEYS: [(&str, &str); 3] = [
    ("cold_record_keys", "id"),
    ("cold_event_keys", "event_id"),
    ("source_revisions", "instance_id,kind,source_id"),
];

impl Store {
    pub(crate) fn frozen_indexes_deferred(&self) -> bool {
        self.setting(DEFERRED).is_some()
    }

    pub(crate) fn defer_frozen_indexes(&self) -> Result<()> {
        if self.frozen_indexes_deferred() {
            return Ok(());
        }
        let txn = self.conn.unchecked_transaction()?;
        for (table, _) in KEYS {
            // These tables are maintained by the exclusive writer's identity
            // sets until their primary keys can be constructed in bulk.
            txn.execute_batch(&format!(
                "ALTER TABLE {table} RENAME TO frozen_index_original;
                 CREATE TABLE {table} AS SELECT * FROM frozen_index_original;
                 DROP TABLE frozen_index_original"
            ))?;
        }
        for table in ["cold_record_keys", "cold_event_keys"] {
            txn.execute_batch(&format!(
                "ALTER TABLE {table} ALTER COLUMN generation SET NOT NULL"
            ))?;
        }
        txn.execute_batch("ALTER TABLE source_revisions ALTER COLUMN revision SET NOT NULL")?;
        self.set(DEFERRED, "loading")?;
        txn.commit()?;
        Ok(())
    }

    pub(crate) fn finish_frozen_indexes(&mut self, c: &Config) -> Result<()> {
        if !self.frozen_indexes_deferred() {
            return Ok(());
        }
        for (table, columns) in KEYS {
            let ready: bool = self.conn.query_row(
                "SELECT EXISTS(FROM duckdb_constraints() WHERE table_name=? AND constraint_type='PRIMARY KEY')",
                [table], |row| row.get(0),
            )?;
            if !ready {
                let started = std::time::Instant::now();
                self.reopen_import_writer(c)?;
                self.conn
                    .execute_batch(&format!("ALTER TABLE {table} ADD PRIMARY KEY ({columns})"))
                    .with_context(|| format!("Build primary index for {table}"))?;
                tracing::debug!(
                    target: "runtrace_import_profile",
                    operation = "initial_primary_index",
                    table,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                );
            }
        }
        // The native build retains each ART's buffers for the life of the
        // connection. Reopen before taking the one explicit final checkpoint.
        self.reopen_import_writer(c)?;
        self.conn
            .execute("DELETE FROM settings WHERE key=?", [DEFERRED])?;
        Ok(())
    }

    pub(crate) fn reopen_import_writer(&mut self, c: &Config) -> Result<()> {
        let (threads, compression, order): (u64, String, bool) = self.conn.query_row(
            "SELECT current_setting('threads'), current_setting('force_compression'), current_setting('preserve_insertion_order')",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        self.conn
            .execute_batch("PRAGMA disable_checkpoint_on_shutdown")?;
        let placeholder = Connection::open_in_memory()?;
        drop(std::mem::replace(&mut self.conn, placeholder));
        self.conn = Connection::open_with_flags(
            &c.storage.duckdb_path,
            duckdb::Config::default()
                .with("autoinstall_known_extensions", "false")?
                .with("autoload_known_extensions", "false")?
                .with("memory_limit", format!("{}MB", c.storage.memory_limit_mb))?
                .with("threads", threads.to_string())?,
        )?;
        crate::time_sql::register(&self.conn)?;
        crate::search_index::register(&self.conn)?;
        self.conn.execute_batch(&format!(
            "SET force_compression='{}'; SET preserve_insertion_order={order}",
            compression.replace('\'', "''"),
        ))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_writer_keeps_its_lease_and_restores_catalog_keys_on_reopen() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config: Config = toml::from_str(&crate::config::default_config(directory.path()))?;
        config.storage.memory_limit_mb = 112;
        let store = Store::open_frozen_import(&config)?;
        assert!(Store::open(&config).is_err());
        store.defer_frozen_indexes()?;
        store.conn.execute_batch(
            "INSERT INTO cold_record_keys (id,generation) VALUES ('record',1);
             INSERT INTO cold_event_keys VALUES ('event',2);
             INSERT INTO source_revisions VALUES ('instance','tool','source','revision')",
        )?;
        drop(store);

        let store = Store::open(&config)?;
        assert!(!store.frozen_indexes_deferred());
        for (table, _) in KEYS {
            let rows: i64 =
                store
                    .conn
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
            assert_eq!(rows, 1);
            let constraints: i64 = store.conn.query_row(
                "SELECT count(*) FROM duckdb_constraints() WHERE table_name=? AND constraint_type='PRIMARY KEY'",
                [table], |r| r.get(0),
            )?;
            assert_eq!(constraints, 1);
        }
        Ok(())
    }
}
