use crate::analytics::Filter;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

const HISTORY: usize = 64;

#[derive(Clone, Default)]
pub struct AnalyticsRevision(Arc<Mutex<History>>);

#[derive(Default)]
struct History {
    revision: u64,
    changes: VecDeque<Option<Vec<ChangedRecord>>>,
}

pub(crate) struct ChangedRecord {
    pub kind: String,
    pub instance: String,
    pub project: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub at: Option<i64>,
}

impl AnalyticsRevision {
    pub fn release_history(&self) {
        self.0.lock().unwrap().changes = VecDeque::new();
    }

    pub fn try_current(&self) -> Option<u64> {
        Some(self.0.try_lock().ok()?.revision)
    }

    pub fn reusable_through(&self, revision: u64, route: &str, filter: &Filter) -> Option<u64> {
        let history = self.0.try_lock().ok()?;
        let age = history.revision.saturating_sub(revision) as usize;
        if age > history.changes.len() {
            return None;
        }
        let reusable = history.changes.iter().rev().take(age).all(|change| {
            change
                .as_ref()
                .is_some_and(|records| records.iter().all(|record| !record.affects(route, filter)))
        });
        reusable.then_some(history.revision)
    }

    pub(crate) fn commit(
        &self,
        changes: Option<Vec<ChangedRecord>>,
        commit: impl FnOnce() -> duckdb::Result<()>,
    ) -> duckdb::Result<()> {
        // Readers bypass the cache while commit and revision publication are in flight.
        let mut history = self.0.lock().unwrap();
        commit()?;
        history.publish(changes);
        Ok(())
    }
}

impl History {
    fn publish(&mut self, change: Option<Vec<ChangedRecord>>) {
        if change.as_ref().is_some_and(Vec::is_empty) {
            return;
        }
        if self.changes.len() == HISTORY {
            self.changes.pop_front();
        }
        self.revision += 1;
        self.changes.push_back(change);
    }
}

impl ChangedRecord {
    fn affects(&self, route: &str, filter: &Filter) -> bool {
        if filter
            .instance
            .as_ref()
            .is_some_and(|id| id != &self.instance)
        {
            return false;
        }
        if (filter.harness.is_some() || filter.status.is_some())
            && matches!(self.kind.as_str(), "run" | "model_turn")
        {
            return true;
        }
        let relevant = match route {
            "models" => matches!(
                self.kind.as_str(),
                "run" | "model_turn" | "thread" | "agent"
            ),
            "activity/hourly" => matches!(self.kind.as_str(), "prompt" | "model_turn"),
            "usage/tool-summary" | "usage/tool-hours" => self.kind == "tool",
            "usage/efficiency" => matches!(self.kind.as_str(), "run" | "model_turn" | "tool"),
            "data-quality/fields" => matches!(self.kind.as_str(), "tool" | "agent"),
            "cost/coverage" => self.kind == "model_turn",
            _ => true,
        };
        let instant = |value: Option<&str>| {
            value
                .and_then(crate::storage::parse_time)
                .map(|t| t.timestamp_micros())
        };
        relevant
            && filter
                .project
                .as_ref()
                .is_none_or(|p| self.project.as_ref() == Some(p))
            && filter
                .model
                .as_ref()
                .is_none_or(|m| self.model.as_ref() == Some(m))
            && filter
                .provider
                .as_ref()
                .is_none_or(|p| self.provider.as_ref() == Some(p))
            && instant(filter.since.as_deref()).is_none_or(|t| self.at.is_some_and(|at| at >= t))
            && instant(filter.until.as_deref()).is_none_or(|t| self.at.is_some_and(|at| at <= t))
    }
}
