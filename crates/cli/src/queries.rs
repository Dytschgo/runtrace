use anyhow::Result;
use axum::body::Bytes;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};
use t3ui_core::{
    analytics::{self, Filter},
    storage::{AnalyticsRevision, Store},
};
use tokio::sync::Semaphore;

use crate::memory::{Memory, RequestUse};

// Each query has its own connection and snapshot. Bound concurrent heavy
// scans so they share the existing DuckDB budget with the collector.
const MAX_READERS: usize = 5;
const CACHE_ENTRIES: usize = 128;
const CACHE_VALUE_BYTES: usize = 64 * 1024;

pub struct Queries {
    memory: Arc<Memory>,
    stores: Mutex<Vec<Store>>,
    permits: Arc<Semaphore>,
    revision: AnalyticsRevision,
    cache: Mutex<HashMap<(String, Filter), Entry>>,
}

struct Entry {
    revision: u64,
    bytes: Bytes,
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
    pub fn new(memory: Arc<Memory>) -> Result<Self> {
        let revision = memory.connect()?.analytics_revision();
        let readers =
            std::thread::available_parallelism().map_or(1, |cores| cores.get().min(MAX_READERS));
        Ok(Self {
            memory,
            stores: Mutex::new(Vec::with_capacity(readers)),
            permits: Arc::new(Semaphore::new(readers)),
            revision,
            cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn release(&self) {
        self.stores.lock().unwrap().clear();
        *self.cache.lock().unwrap() = HashMap::new();
    }

    pub async fn get(
        self: Arc<Self>,
        name: String,
        filter: Filter,
        usage: RequestUse,
    ) -> Result<Bytes> {
        let received = Instant::now();
        let key = cache_key(&name, &filter);
        if let Some(key) = &key
            && let Some(entry) = self.cache.lock().unwrap().get_mut(key)
            && let Some(revision) = self
                .revision
                .reusable_through(entry.revision, &name, &filter)
        {
            entry.revision = revision;
            tracing::debug!(operation = "analytics", route = %name, cache = "hit",
                queue_us = 0, query_us = 0, encode_us = 0,
                total_us = received.elapsed().as_micros() as u64);
            return Ok(entry.bytes.clone());
        }
        let permit = self.permits.clone().acquire_owned().await?;
        let admitted = Instant::now();
        tokio::task::spawn_blocking(move || {
            let _usage = usage;
            let _permit = permit;
            let store = self.stores.lock().unwrap().pop();
            let reader = Reader {
                pool: &self.stores,
                store: Some(match store {
                    Some(store) => store,
                    None => self.memory.connect()?,
                }),
            };
            let store = reader.store.as_ref().expect("permit reserves a reader");
            let revision = key.as_ref().and_then(|_| self.revision.try_current());
            let started = Instant::now();
            let result = analytics::query(store, &name, &filter)?;
            let queried = Instant::now();
            let bytes = Bytes::from(serde_json::to_vec(&result)?);
            tracing::debug!(
                operation = "analytics",
                route = %name,
                cache = if key.is_some() { "miss" } else { "bypass" },
                queue_us = (admitted - received).as_micros() as u64,
                worker_us = (started - admitted).as_micros() as u64,
                query_us = (queried - started).as_micros() as u64,
                encode_us = queried.elapsed().as_micros() as u64,
                total_us = received.elapsed().as_micros() as u64,
            );
            if let Some(key) = key
                && bytes.len() <= CACHE_VALUE_BYTES
                && let Some(revision) = revision
                && let Some(revision) = self.revision.reusable_through(revision, &name, &filter)
            {
                let mut cache = self.cache.lock().unwrap();
                if cache.len() >= CACHE_ENTRIES
                    && !cache.contains_key(&key)
                    && let Some(oldest) = cache
                        .iter()
                        .min_by_key(|(_, entry)| entry.revision)
                        .map(|(key, _)| key.clone())
                {
                    cache.remove(&oldest);
                }
                cache.insert(
                    key,
                    Entry {
                        revision,
                        bytes: bytes.clone(),
                    },
                );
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
            | "data-quality/fields"
            | "cost/coverage"
    ) {
        return None;
    }
    let mut normalized = filter.clone();
    normalized.limit = Some(filter.limit.unwrap_or(100));
    normalized.offset = Some(filter.offset.unwrap_or(0));
    Some((name.to_string(), normalized))
}
