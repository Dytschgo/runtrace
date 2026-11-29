use anyhow::Result;
use axum::body::Bytes;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use t3ui_core::{
    analytics::{self, Filter},
    storage::{AnalyticsRevision, Store},
};
use tokio::sync::Semaphore;

// Each query has its own connection and snapshot. Bound concurrent heavy
// scans so they share the existing DuckDB budget with the collector.
const READERS: usize = 2;
const CACHE_ENTRIES: usize = 128;
const CACHE_VALUE_BYTES: usize = 64 * 1024;

pub struct Queries {
    stores: Mutex<Vec<Store>>,
    permits: Arc<Semaphore>,
    revision: AnalyticsRevision,
    cache: Mutex<Cache>,
}

#[derive(Default)]
struct Cache {
    revision: u64,
    entries: HashMap<(String, Filter), Bytes>,
}

impl Cache {
    fn advance(&mut self, revision: u64) {
        if revision > self.revision {
            self.entries.clear();
            self.revision = revision;
        }
    }
}

struct Reader<'a> {
    pool: &'a Mutex<Vec<Store>>,
    store: Option<Store>,
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        if let Some(store) = self.store.take() {
            self.pool.lock().unwrap().push(store);
        }
    }
}

impl Queries {
    pub fn new(store: Store) -> Result<Self> {
        let revision = store.analytics_revision();
        let mut stores = (1..READERS)
            .map(|_| store.try_clone())
            .collect::<Result<Vec<_>>>()?;
        stores.push(store);
        Ok(Self {
            stores: Mutex::new(stores),
            permits: Arc::new(Semaphore::new(READERS)),
            revision,
            cache: Mutex::new(Cache::default()),
        })
    }

    pub async fn get(self: Arc<Self>, name: String, filter: Filter) -> Result<Bytes> {
        let revision = self.revision.current();
        let key = cache_key(&name, &filter);
        if let Some(key) = &key {
            let mut cache = self.cache.lock().unwrap();
            cache.advance(revision);
            if cache.revision == revision
                && self.revision.current() == revision
                && let Some(bytes) = cache.entries.get(key)
            {
                return Ok(bytes.clone());
            }
        }
        let permit = self.permits.clone().acquire_owned().await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let reader = Reader {
                pool: &self.stores,
                store: self.stores.lock().unwrap().pop(),
            };
            let store = reader.store.as_ref().expect("permit reserves a reader");
            let started = std::time::Instant::now();
            let result = analytics::query(store, &name, &filter)?;
            tracing::debug!(
                operation = "analytics",
                route = %name,
                elapsed_ms = started.elapsed().as_millis()
            );
            let bytes = Bytes::from(serde_json::to_vec(&result)?);
            if let Some(key) = key
                && bytes.len() <= CACHE_VALUE_BYTES
                && self.revision.current() == revision
            {
                let mut cache = self.cache.lock().unwrap();
                cache.advance(revision);
                if cache.revision == revision && cache.entries.len() < CACHE_ENTRIES {
                    cache.entries.insert(key, bytes.clone());
                }
            }
            Ok(bytes)
        })
        .await?
    }
}

fn cache_key(name: &str, filter: &Filter) -> Option<(String, Filter)> {
    // Results with wall-clock retention, forecast or file-size fields bypass
    // the revision cache because their values can change without an import.
    if !matches!(
        name,
        "overview"
            | "activity/hourly"
            | "models"
            | "usage/projects"
            | "usage/machines"
            | "usage/tool-summary"
            | "usage/tool-hours"
            | "usage/efficiency"
            | "cost/coverage"
    ) {
        return None;
    }
    let mut normalized = filter.clone();
    normalized.limit = Some(filter.limit.unwrap_or(100));
    normalized.offset = Some(filter.offset.unwrap_or(0));
    Some((name.to_string(), normalized))
}
