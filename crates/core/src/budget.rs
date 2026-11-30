mod policy;
pub use policy::{Amount, Limit, Period, Policy, Resource};
use policy::{RESOURCES, identifier, provider_key};

use crate::{
    analytics,
    quota_forecast::History,
    storage::{Store, clock, parse_time},
};
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use duckdb::{OptionalExt, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{Arc, RwLock},
};

const SETTINGS: &str = "budget:policy";
const QUOTA_CACHE_US: i64 = 1_000_000;
const SPEND_CACHE_US: i64 = 3_000_000;
const CALIBRATION_US: i64 = 24 * 60 * 60 * 1_000_000;
pub const MAX_RECENT_DECISIONS: usize = 100;
const PROVIDER_SQL: &str = "CASE lower(agent_provider) WHEN 'openai' THEN 'codex' WHEN 'anthropic' THEN 'claude' WHEN 'claudeagent' THEN 'claude' ELSE lower(agent_provider) END";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub provider: String,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub estimate: Amount,
    pub thread_id: Option<String>,
    pub session_id: Option<String>,
    pub purpose: Option<String>,
}

impl Check {
    pub fn validate(&self) -> Result<()> {
        ensure!(identifier(&self.provider), "Invalid provider");
        for value in [
            &self.agent,
            &self.model,
            &self.thread_id,
            &self.session_id,
            &self.purpose,
        ]
        .into_iter()
        .flatten()
        {
            ensure!(identifier(value), "Invalid identifier or purpose");
        }
        self.estimate.validate(true)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finish {
    pub reservation_id: String,
    /// Omit actual only when releasing a reservation for work that never ran.
    pub actual: Option<Amount>,
    pub record_id: Option<String>,
}

#[derive(Debug)]
pub struct InvalidSettlement(&'static str);

impl std::fmt::Display for InvalidSettlement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for InvalidSettlement {}

impl Finish {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            uuid::Uuid::parse_str(&self.reservation_id).is_ok(),
            "Invalid reservation_id"
        );
        if let Some(actual) = self.actual {
            actual.validate(false)?;
        }
        ensure!(
            self.record_id
                .as_ref()
                .is_none_or(|id| self.actual.is_some()
                    && id.len() == 64
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())),
            "record_id requires actual amounts and a normalized model-turn ID"
        );
        Ok(())
    }
}

/// A single service-owned instance serializes all decisions and ledger writes.
pub struct Budget {
    connections: Option<(Store, Store)>,
    fallback: Policy,
    instance: String,
    saved_policy: Option<Policy>,
    entries: Option<HashMap<String, Entry>>,
    sampled_quota: Option<QuotaCache>,
    readings: HashMap<String, Cached<QuotaSnapshot>>,
    recorded: HashMap<SpendScope, Cached<Option<(f64, i64)>>>,
    checkpoint: Option<Cached<Option<DateTime<Utc>>>>,
    recent_decisions: VecDeque<Value>,
}

/// Publish quota readings and their history together after a sampling pass.
#[derive(Clone, Default)]
pub struct QuotaCache(Arc<RwLock<Option<Arc<QuotaSnapshot>>>>);

impl QuotaCache {
    pub fn refresh(&self, store: &Store) -> Result<()> {
        let result = QuotaSnapshot::load(store, clock(), None).map(Arc::new);
        *self.0.write().expect("quota cache lock") = result.as_ref().ok().cloned();
        result.map(|_| ())
    }
}

struct QuotaSnapshot {
    readings: HashMap<String, Vec<Value>>,
    history: History,
}

impl QuotaSnapshot {
    fn load(store: &Store, now: DateTime<Utc>, provider: Option<&str>) -> Result<Self> {
        let _snapshot = crate::cold::read_snapshot_for(store, "quota_samples")?;
        let mut readings: HashMap<String, Vec<Value>> = HashMap::new();
        for row in analytics::current_quota_rows(store, now, provider)? {
            if let Some(provider) = row["provider"].as_str() {
                readings.entry(provider.into()).or_default().push(row);
            }
        }
        let mut harnesses = analytics::live_quota_rows(store)?;
        if let Some(provider) = provider {
            harnesses.retain(|row| row["quota_key"].as_str() == Some(provider));
        }
        harnesses.sort_by_key(|r| r["checked_at"].as_str().and_then(parse_time));
        for mut harness in harnesses {
            let Some(provider) = harness["quota_key"].as_str().map(str::to_owned) else {
                continue;
            };
            let sampled_at = harness["checked_at"].take();
            let mut windows: Vec<Value> =
                serde_json::from_value(harness["windows"].take()).unwrap_or_default();
            for window in &mut windows {
                window["provider"] = json!(provider);
                window["sampled_at"] = sampled_at.clone();
            }
            readings.insert(provider, windows);
        }
        let history = History::load_for(store, now, provider)?;
        Ok(Self { readings, history })
    }

    fn project(
        &self,
        provider: &str,
        entries: &[Entry],
        now: DateTime<Utc>,
        seconds: i64,
    ) -> Result<Vec<Value>> {
        let Some(rows) = self.readings.get(provider) else {
            return Ok(vec![]);
        };
        let mut reported: Vec<_> = entries
            .iter()
            .filter(|entry| entry.provider == provider && rows.len() == 1)
            .filter_map(|entry| {
                Some((
                    entry.finished_us?.div_euclid(1000),
                    entry.actual?.quota_pct?,
                ))
            })
            .collect();
        reported.sort_unstable_by_key(|(at, _)| *at);
        let mut rows = rows.clone();
        for row in &mut rows {
            let sampled = row["sampled_at"].as_str().and_then(parse_time);
            let forecast = self
                .history
                .for_reading(row, provider, sampled, now, &reported);
            if let Some(projection) = forecast {
                row["forecast"] = serde_json::to_value(projection.summary())?;
                row["budget_forecast"] = serde_json::to_value(
                    projection.point(now.timestamp_millis() + seconds * 1000),
                )?;
                row["budget_unattributed_burst_pct"] =
                    json!(projection.unattributed_burst(seconds * 1000, &reported));
            }
        }
        Ok(rows)
    }
}

struct Cached<T> {
    read_us: i64,
    value: T,
}

impl<T> Cached<T> {
    fn fresh(&self, now: i64, max_age: i64) -> bool {
        (0..max_age).contains(&(now - self.read_us))
    }
}

#[derive(PartialEq, Eq, Hash)]
struct SpendScope {
    provider: Option<String>,
    thread: Option<String>,
    since: i64,
    resource: Resource,
}

#[derive(Clone, Deserialize, Serialize)]
struct Entry {
    provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    #[serde(default)]
    model: Option<String>,
    thread_id: Option<String>,
    session_id: Option<String>,
    estimate: Amount,
    multiplier: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    calibrated: Option<[f64; 3]>,
    expires_us: i64,
    finished_us: Option<i64>,
    actual: Option<Amount>,
    record_id: Option<String>,
}

impl Resource {
    fn index(self) -> usize {
        match self {
            Self::Tokens => 0,
            Self::Usd => 1,
            Self::QuotaPct => 2,
        }
    }
}

impl Entry {
    fn hold(&self, resource: Resource) -> Option<f64> {
        let multiplier = self
            .calibrated
            .map_or(self.multiplier, |m| m[resource.index()]);
        Some(padded(resource, self.estimate.get(resource)?, multiplier))
    }
}

impl Budget {
    pub fn new(store: Store, fallback: Policy, instance: String) -> Result<Self> {
        Ok(Self {
            connections: Some((store.try_clone()?, store)),
            fallback,
            instance,
            saved_policy: None,
            entries: None,
            sampled_quota: None,
            readings: HashMap::new(),
            recorded: HashMap::new(),
            checkpoint: None,
            recent_decisions: VecDeque::new(),
        })
    }

    pub fn with_quota_cache(mut self, cache: QuotaCache) -> Self {
        self.sampled_quota = Some(cache);
        self
    }

    pub fn release_caches(&mut self) {
        self.saved_policy = None;
        self.entries = None;
        self.readings = HashMap::new();
        self.recorded = HashMap::new();
        self.checkpoint = None;
        self.connections = None;
    }

    pub fn connect(&mut self, open: impl FnOnce() -> Result<Store>) -> Result<()> {
        if self.connections.is_none() {
            let store = open()?;
            self.connections = Some((store.try_clone()?, store));
        }
        Ok(())
    }

    fn reader(&self) -> &Store {
        &self
            .connections
            .as_ref()
            .expect("budget connection was opened")
            .0
    }

    fn store(&self) -> &Store {
        &self
            .connections
            .as_ref()
            .expect("budget connection was opened")
            .1
    }

    pub fn policy(&mut self) -> Result<Policy> {
        if let Some(policy) = &self.saved_policy {
            return Ok(policy.clone());
        }
        let persisted: Option<String> = self
            .store()
            .conn
            .query_row("SELECT value FROM settings WHERE key=?", [SETTINGS], |r| {
                r.get(0)
            })
            .optional()?;
        let policy = match persisted {
            Some(value) => serde_json::from_str(&value)?,
            None => self.fallback.clone(),
        };
        policy.validate()?;
        self.saved_policy = Some(policy.clone());
        Ok(policy)
    }

    pub fn set_policy(&mut self, policy: Policy) -> Result<Policy> {
        policy.validate()?;
        self.store()
            .set(SETTINGS, &serde_json::to_string(&policy)?)?;
        self.saved_policy = Some(policy.clone());
        self.readings.clear();
        self.recorded.clear();
        self.checkpoint = None;
        Ok(policy)
    }

    /// Commit overlapping admissions together before releasing any decisions.
    pub fn check_batch(&mut self, requests: Vec<Check>) -> Result<Vec<Value>> {
        self.reserve(requests.into_iter().map(|request| (request, clock())))
    }

    pub fn status(
        &mut self,
        thread_id: Option<String>,
        session_id: Option<String>,
        limit: usize,
    ) -> Result<Value> {
        self.status_at(thread_id, session_id, limit, clock())
    }

    fn status_at(
        &mut self,
        thread_id: Option<String>,
        session_id: Option<String>,
        limit: usize,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let now_us = now.timestamp_micros();
        let policy = self.policy()?;
        let entries = self.active_entries(now_us)?;
        let mut reservations = self.entries.as_ref().expect("loaded ledger").iter()
            .filter(|(_, e)| e.finished_us.is_none() && e.expires_us > now_us)
            .map(|(id, e)| json!({
                "reservation_id": id, "provider": e.provider, "agent": e.agent.as_ref().unwrap_or(&e.provider),
                "thread_id": e.thread_id, "session_id": e.session_id, "model": e.model,
                "estimate": e.estimate, "expires_at": DateTime::<Utc>::from_timestamp_micros(e.expires_us),
                "held": {"tokens":e.hold(Resource::Tokens), "usd":e.hold(Resource::Usd), "quota_pct":e.hold(Resource::QuotaPct)},
            }))
            .collect::<Vec<_>>();
        reservations.sort_unstable_by(|a, b| {
            a["reservation_id"]
                .as_str()
                .cmp(&b["reservation_id"].as_str())
        });

        let scope = Check {
            thread_id,
            session_id,
            provider: String::new(),
            agent: None,
            model: None,
            estimate: Amount::default(),
            purpose: None,
        };
        let limits = policy.limits.iter().collect::<Vec<_>>();
        let (budgets, age) = self.budget_constraints(&scope, &policy, &limits, &entries, now)?;
        let snapshot = match &self.sampled_quota {
            Some(cache) => cache.0.read().expect("quota cache lock").clone(),
            None => Some(Arc::new(QuotaSnapshot::load(self.reader(), now, None)?)),
        };
        let mut providers = BTreeSet::new();
        if let Some(snapshot) = &snapshot {
            providers.extend(snapshot.readings.keys().cloned());
        }
        providers.extend(
            limits
                .iter()
                .filter_map(|limit| limit.provider.as_deref().map(provider_key)),
        );
        providers.extend(
            entries
                .iter()
                .filter(|entry| entry.finished_us.is_none())
                .map(|entry| entry.provider.clone()),
        );
        let mut quota_windows = Vec::new();
        for provider in providers {
            let rows = match &snapshot {
                Some(snapshot) => {
                    snapshot.project(&provider, &entries, now, policy.reservation_seconds)?
                }
                None => vec![],
            };
            let limits = limits
                .iter()
                .copied()
                .filter(|l| {
                    l.provider
                        .as_deref()
                        .is_some_and(|p| provider_key(p) == provider)
                })
                .collect::<Vec<_>>();
            let (constraints, rows) = Self::quota_constraints(
                rows,
                &provider,
                &policy,
                &limits,
                &entries,
                now,
                scope.session_id.as_deref(),
            )?;
            for constraint in constraints {
                let reading = rows
                    .iter()
                    .find(|r| r["window"].as_str() == constraint.window.as_deref());
                let mut row = serde_json::to_value(constraint)?;
                for key in [
                    "used_percentage",
                    "sampled_at",
                    "reset_at",
                    "age_seconds",
                    "budget_projected_used_percentage",
                    "budget_peer_hold_pct",
                ] {
                    row[key] = reading.map_or(Value::Null, |reading| reading[key].clone());
                }
                quota_windows.push(row);
            }
        }
        Ok(json!({
            "as_of": now, "thread_id": scope.thread_id, "session_id": scope.session_id,
            "spend_data_age_seconds": age, "reservations": reservations,
            "budgets": budgets, "quota_windows": quota_windows,
            "decisions": self.recent_decisions.iter().rev().take(limit).collect::<Vec<_>>(),
        }))
    }

    fn reserve(
        &mut self,
        requests: impl Iterator<Item = (Check, DateTime<Utc>)>,
    ) -> Result<Vec<Value>> {
        let result = (|| {
            let mut pending = Vec::new();
            let mut recent = Vec::new();
            let decisions = requests
                .map(|(request, now)| {
                    let mut entry = json!({
                        "at": now, "provider": provider_key(&request.provider), "agent": request.agent.as_ref().unwrap_or(&request.provider),
                        "thread_id": request.thread_id, "session_id": request.session_id, "estimate": request.estimate,
                    });
                    let decision = self.evaluate_check(request, now, &mut pending)?;
                    for key in ["allowed", "reason", "reservation_id"] {
                        entry[key] = decision[key].clone();
                    }
                    recent.push(entry);
                    Ok(decision)
                })
                .collect::<Result<Vec<_>>>()?;
            if !pending.is_empty() {
                self.store()
                    .conn
                    .prepare_cached(
                        "INSERT INTO spend_reservations
                     SELECT json_extract_string(value,'$[0]'),
                            json_extract_string(value,'$[1].expires_us')::BIGINT,
                            NULL, NULL, json_extract(value,'$[1]')::VARCHAR
                     FROM json_each(?::JSON)",
                    )?
                    .execute([serde_json::to_string(&pending)?])?;
            }
            self.recent_decisions.extend(recent);
            let excess = self
                .recent_decisions
                .len()
                .saturating_sub(MAX_RECENT_DECISIONS);
            self.recent_decisions.drain(..excess);
            Ok(decisions)
        })();
        if result.is_err() {
            // The single insert is atomic. Discard tentative in-memory holds.
            self.entries = None;
        }
        result
    }

    #[cfg(test)]
    fn check_at(&mut self, request: Check, now: DateTime<Utc>) -> Result<Value> {
        Ok(self.reserve(std::iter::once((request, now)))?.remove(0))
    }

    fn evaluate_check(
        &mut self,
        request: Check,
        now: DateTime<Utc>,
        pending: &mut Vec<(String, Entry)>,
    ) -> Result<Value> {
        request.validate()?;
        let policy = self.policy()?;
        let provider = provider_key(&request.provider);
        let entries = self.active_entries(now.timestamp_micros())?;
        let Evaluation {
            mut constraints,
            live,
            spend_age,
        } = self.evaluate(&request, &policy, &provider, &entries, now)?;
        let margin = 1.0 + policy.estimate_margin_pct / 100.0;
        let mut calibrated = [margin; 3];
        for entry in &entries {
            if entry.provider != provider
                || entry.model != request.model
                || !entry
                    .finished_us
                    .is_some_and(|at| (0..CALIBRATION_US).contains(&(now.timestamp_micros() - at)))
            {
                continue;
            }
            for resource in RESOURCES {
                if let (Some(estimate), Some(actual)) = (
                    entry.estimate.get(resource),
                    entry.actual.and_then(|a| a.get(resource)),
                ) && estimate > 0.0
                {
                    let factor = &mut calibrated[resource.index()];
                    *factor = factor.max((actual / estimate).min(f64::MAX));
                }
            }
        }
        let mut binding = None;
        let mut ratio = f64::INFINITY;
        let mut missing = false;
        for (index, c) in constraints.iter_mut().enumerate() {
            if let (Some(headroom), Some(amount)) = (c.headroom, request.estimate.get(c.resource)) {
                let margin = calibrated[c.resource.index()];
                let reserved = padded(c.resource, amount, margin);
                c.remaining = Some(headroom - reserved);
                let fraction = if amount == 0.0 {
                    if headroom < 0.0 {
                        f64::NEG_INFINITY
                    } else {
                        f64::INFINITY
                    }
                } else {
                    let available = if c.resource == Resource::Tokens {
                        headroom.floor()
                    } else {
                        headroom
                    };
                    available / (amount * margin)
                };
                if fraction < ratio && !missing {
                    ratio = fraction;
                    binding = Some(index);
                }
            } else if !missing {
                missing = true;
                binding = Some(index);
            }
        }
        let binding = binding.map(|i| &constraints[i]);
        let allowed = !missing && ratio >= 1.0;
        let reason = if let Some(c) = binding {
            if let Some(problem) = &c.problem {
                problem.clone()
            } else if missing {
                format!(
                    "Supply an estimate in {} for {}.",
                    resource_name(c.resource),
                    c.label()
                )
            } else if !allowed {
                format!(
                    "This estimate would exceed {} after recorded usage and reservations.",
                    c.label()
                )
            } else {
                "The estimate fits the applicable budgets and quota.".into()
            }
        } else {
            "The estimate fits the applicable budgets and quota.".into()
        };
        let (reservation_id, expires_at) = if allowed {
            let id = uuid::Uuid::now_v7().to_string();
            let expires = now + chrono::Duration::seconds(policy.reservation_seconds);
            let entry = Entry {
                provider,
                agent: request.agent,
                model: request.model,
                thread_id: request.thread_id,
                session_id: request.session_id,
                estimate: request.estimate,
                multiplier: calibrated.into_iter().fold(margin, f64::max),
                calibrated: Some(calibrated),
                expires_us: expires.timestamp_micros(),
                finished_us: None,
                actual: None,
                record_id: None,
            };
            if let Some(entries) = &mut self.entries {
                entries.insert(id.clone(), entry.clone());
            }
            pending.push((id.clone(), entry));
            (Some(id), Some(expires))
        } else {
            (None, None)
        };
        let smaller = if !allowed && !missing && ratio >= 0.0 {
            let mut scaled = request.estimate;
            scaled.tokens = scaled.tokens.map(|v| (v as f64 * ratio).floor() as u64);
            scaled.usd = scaled.usd.map(|v| v * ratio);
            scaled.quota_pct = scaled.quota_pct.map(|v| v * ratio);
            Some(scaled)
        } else {
            None
        };
        Ok(json!({
            "allowed": allowed, "reason": reason, "binding_constraint": binding,
            "constraints": constraints, "quota": live, "spend_data_age_seconds": spend_age,
            "suggested_smaller_estimate": smaller, "reservation_id": reservation_id,
            "expires_at": expires_at,
            "estimate_multipliers": {"tokens": calibrated[0], "usd": calibrated[1], "quota_pct": calibrated[2]},
        }))
    }

    pub fn finish(&mut self, request: Finish) -> Result<Option<Value>> {
        self.finish_at(request, clock())
    }

    fn finish_at(&mut self, request: Finish, at: DateTime<Utc>) -> Result<Option<Value>> {
        request.validate()?;
        let cached = self
            .entries
            .as_ref()
            .and_then(|entries| entries.get(&request.reservation_id));
        let entry = match cached {
            Some(entry) => Some(entry.clone()),
            None => {
                let payload: Option<String> = self
                    .store()
                    .conn
                    .prepare_cached("SELECT payload FROM spend_reservations WHERE id=?")?
                    .query_row([&request.reservation_id], |r| r.get(0))
                    .optional()?;
                payload
                    .map(|value| serde_json::from_str(&value))
                    .transpose()?
            }
        };
        let Some(mut entry) = entry else {
            return Ok(None);
        };
        let attach_record = entry.record_id.is_none() && request.record_id.is_some();
        if entry.finished_us.is_some() {
            ensure!(
                entry.actual == request.actual
                    && (request.record_id.is_none()
                        || entry.record_id == request.record_id
                        || attach_record),
                InvalidSettlement("Reservation already finalized with different amounts")
            );
        }
        if entry.finished_us.is_none() || attach_record {
            if let Some(record_id) = &request.record_id {
                let used: bool = self.store().conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM spend_reservations WHERE record_id=?)",
                    [record_id],
                    |row| row.get(0),
                )?;
                ensure!(
                    entry.thread_id.is_some() && !used,
                    InvalidSettlement(
                        "A record can be linked to one reservation that supplied its thread_id"
                    )
                );
            }
            if let Some(actual) = request.actual {
                ensure!(
                    RESOURCES
                        .iter()
                        .all(|r| entry.estimate.get(*r).is_none() || actual.get(*r).is_some()),
                    InvalidSettlement("Report actual amounts for every estimated resource")
                );
            }
            let finished = *entry
                .finished_us
                .get_or_insert_with(|| at.timestamp_micros());
            entry.actual = request.actual;
            entry.record_id = request.record_id;
            self.store()
                .conn
                .prepare_cached(
                    "UPDATE spend_reservations SET finished_us=?,record_id=?,payload=? WHERE id=?",
                )?
                .execute(params![
                    finished,
                    entry.record_id,
                    serde_json::to_string(&entry)?,
                    request.reservation_id
                ])?;
            if entry.record_id.is_some() {
                self.recorded.clear();
            }
            if let Some(entries) = &mut self.entries {
                entries.insert(request.reservation_id.clone(), entry.clone());
            }
        }
        Ok(Some(json!({"reservation_id": request.reservation_id,
                       "state": if entry.actual.is_some() { "reported" } else { "released" },
                       "finished_at": entry.finished_us.and_then(DateTime::from_timestamp_micros)})))
    }
}

fn padded(resource: Resource, estimate: f64, multiplier: f64) -> f64 {
    let amount = estimate * multiplier;
    if resource == Resource::Tokens {
        amount.ceil()
    } else {
        amount
    }
}

fn resource_name(resource: Resource) -> &'static str {
    match resource {
        Resource::Tokens => "tokens",
        Resource::Usd => "USD",
        Resource::QuotaPct => "quota percentage points",
    }
}

#[derive(Serialize)]
struct Constraint {
    period: Period,
    resource: Resource,
    provider: Option<String>,
    window: Option<String>,
    limit: f64,
    headroom: Option<f64>,
    remaining: Option<f64>,
    problem: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_cost_turns: Option<i64>,
}

struct Evaluation {
    constraints: Vec<Constraint>,
    live: Vec<Value>,
    spend_age: Option<f64>,
}

impl Constraint {
    fn new(limit: &Limit) -> Self {
        Self {
            period: limit.period,
            resource: limit.resource,
            provider: limit.provider.clone(),
            window: limit.window.clone(),
            limit: limit.limit,
            headroom: None,
            remaining: None,
            problem: None,
            estimated_cost_turns: None,
        }
    }

    fn label(&self) -> String {
        if let Some(window) = &self.window {
            return format!("the {window} quota window");
        }
        let scope = match self.period {
            Period::Day => "daily",
            Period::Thread => "thread",
            Period::Session => "session",
            Period::QuotaWindow => "quota",
        };
        format!("the {scope} {} budget", resource_name(self.resource))
    }
}

fn age(now: DateTime<Utc>, at: DateTime<Utc>) -> f64 {
    (now.timestamp_millis() - at.timestamp_millis()) as f64 / 1000.0
}

impl Budget {
    fn evaluate(
        &mut self,
        request: &Check,
        policy: &Policy,
        provider: &str,
        entries: &[Entry],
        now: DateTime<Utc>,
    ) -> Result<Evaluation> {
        let limits: Vec<_> = policy
            .limits
            .iter()
            .filter(|l| {
                l.provider
                    .as_deref()
                    .is_none_or(|p| provider_key(p) == provider)
            })
            .collect();
        let rows = self.quota_readings(provider, entries, now, policy.reservation_seconds)?;
        let (mut constraints, live) = Self::quota_constraints(
            rows,
            provider,
            policy,
            &limits,
            entries,
            now,
            request.session_id.as_deref(),
        )?;
        let (budgets, spend_age) =
            self.budget_constraints(request, policy, &limits, entries, now)?;
        constraints.extend(budgets);
        Ok(Evaluation {
            constraints,
            live,
            spend_age,
        })
    }

    fn budget_constraints(
        &mut self,
        request: &Check,
        policy: &Policy,
        limits: &[&Limit],
        entries: &[Entry],
        now: DateTime<Utc>,
    ) -> Result<(Vec<Constraint>, Option<f64>)> {
        let day = now
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_micros();
        let mut constraints = Vec::new();
        let mut spend_age = None;
        if limits
            .iter()
            .any(|l| matches!(l.period, Period::Day | Period::Thread))
        {
            spend_age = self
                .checkpoint(now.timestamp_micros())?
                .map(|at| age(now, at));
        }
        for &limit in limits {
            if limit.period == Period::QuotaWindow {
                continue;
            }
            let mut c = Constraint::new(limit);
            if (limit.period == Period::Thread && request.thread_id.is_none())
                || (limit.period == Period::Session && request.session_id.is_none())
            {
                c.problem = Some(format!(
                    "Supply {}_id to check {}.",
                    if limit.period == Period::Thread {
                        "thread"
                    } else {
                        "session"
                    },
                    c.label()
                ));
            } else if limit.period != Period::Session
                && !spend_age
                    .is_some_and(|v| (0.0..=policy.max_spend_age_seconds as f64).contains(&v))
            {
                c.problem = Some("No fresh recorded spend data for the local collector.".into());
            } else if let Some((spend, estimated_cost_turns)) =
                self.spend(limit, request, entries, day, now.timestamp_micros())?
            {
                c.headroom = Some(limit.limit - spend);
                if limit.resource == Resource::Usd {
                    c.estimated_cost_turns = Some(estimated_cost_turns);
                }
            } else {
                c.problem = Some(format!(
                    "No complete {} data for {}.",
                    resource_name(c.resource),
                    c.label()
                ));
            }
            constraints.push(c);
        }
        Ok((constraints, spend_age))
    }

    fn checkpoint(&mut self, now: i64) -> Result<Option<DateTime<Utc>>> {
        if let Some(value) = &self.checkpoint
            && value.fresh(now, SPEND_CACHE_US)
        {
            return Ok(value.value);
        }
        let watermark: Option<String> = self
            .store()
            .conn
            .prepare_cached("SELECT last_successful_sync_at FROM checkpoints WHERE instance_id=?")?
            .query_row([&self.instance], |r| r.get(0))
            .optional()?;
        let value = watermark.as_deref().and_then(parse_time);
        self.checkpoint = Some(Cached {
            read_us: now,
            value,
        });
        Ok(value)
    }

    fn active_entries(&mut self, now: i64) -> Result<Vec<Entry>> {
        if self.entries.is_none() {
            let mut stmt = self.store().conn.prepare(
                "SELECT id,payload FROM spend_reservations WHERE finished_us IS NOT NULL OR expires_us>?",
            )?;
            let rows = stmt.query_map([now], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?;
            let entries = rows
                .map(|row| {
                    let (id, payload) = row?;
                    Ok((id, serde_json::from_str(&payload)?))
                })
                .collect::<Result<_>>()?;
            self.entries = Some(entries);
        }
        let entries = self.entries.as_ref().expect("loaded ledger");
        Ok(entries
            .values()
            .filter(|entry| {
                entry.actual.is_some() || (entry.finished_us.is_none() && entry.expires_us > now)
            })
            .cloned()
            .collect())
    }

    fn spend(
        &mut self,
        l: &Limit,
        r: &Check,
        entries: &[Entry],
        day: i64,
        now: i64,
    ) -> Result<Option<(f64, i64)>> {
        let provider = l.provider.as_deref().map(provider_key);
        let mut reserved = 0.0;
        let mut reported = 0.0;
        for entry in entries.iter().filter(|entry| {
            provider.as_ref().is_none_or(|p| *p == entry.provider)
                && match l.period {
                    Period::Day => entry.finished_us.is_none_or(|at| at >= day),
                    Period::Thread => entry.thread_id == r.thread_id,
                    Period::Session => entry.session_id == r.session_id,
                    Period::QuotaWindow => false,
                }
        }) {
            if let Some(actual) = entry.actual {
                let Some(v) = actual.get(l.resource) else {
                    return Ok(None);
                };
                reported += v;
            } else if entry.finished_us.is_none() {
                let Some(v) = entry.hold(l.resource) else {
                    return Ok(None);
                };
                reserved += v;
            }
        }
        if l.period == Period::Session {
            return Ok(Some((reserved + reported, 0)));
        }
        let thread = r
            .thread_id
            .as_deref()
            .filter(|_| l.period == Period::Thread);
        let since = if l.period == Period::Day {
            day
        } else {
            i64::MIN
        };
        let scope = SpendScope {
            provider: provider.clone(),
            thread: thread.map(str::to_owned),
            since,
            resource: l.resource,
        };
        if let Some(value) = self.recorded.get(&scope)
            && value.fresh(now, SPEND_CACHE_US)
        {
            return Ok(value
                .value
                .map(|(v, estimated)| (v + reported + reserved, estimated)));
        }
        let (cost_ctes, input, amount, estimated, actual_path) = match l.resource {
            Resource::Tokens => (
                "",
                "cost_input",
                "CASE WHEN usage_status='complete' THEN total_tokens::DOUBLE END",
                "false",
                "$.actual.tokens",
            ),
            Resource::Usd => (
                crate::read_model::cost_ctes(self.reader()),
                "costed",
                "(units_total * 0.0000000001::DECIMAL(11,10))::DOUBLE",
                "cost_status IN ('estimated_tier','estimated_cache_ttl')",
                "$.actual.usd",
            ),
            Resource::QuotaPct => unreachable!(),
        };
        let separator = if cost_ctes.is_empty() { "" } else { "," };
        let materialized = self.reader().analytics_ready();
        let time_column = if materialized {
            "at_us"
        } else {
            "runtrace_time_us(occurred_at)"
        };
        let sql = format!(
            "WITH cost_input AS (
                SELECT * FROM records WHERE instance_id=? AND kind='model_turn'
                AND (? IS NULL OR thread_id=?) AND {time_column} BETWEEN ? AND ?
            ), {cost_ctes}{separator} turns AS (
                SELECT id,thread_id,{amount} AS amount,{PROVIDER_SQL} AS provider,{estimated} AS estimated
                FROM {input}
            )
            SELECT sum(amount - least(amount, coalesce(try_cast(json_extract_string(s.payload,'{actual_path}') AS DOUBLE), 0))),
                   count(*) FILTER (WHERE amount IS NULL OR amount<0 OR NOT isfinite(amount) OR (? IS NOT NULL AND provider IS NULL)),
                   count(*) FILTER (WHERE estimated)
            FROM turns
            LEFT JOIN spend_reservations s ON s.record_id=turns.id AND s.finished_us>=?
                AND json_extract_string(s.payload,'$.provider')=turns.provider
                AND json_extract_string(s.payload,'$.thread_id')=turns.thread_id
                AND json_extract_string(s.payload,'{actual_path}') IS NOT NULL
            WHERE ? IS NULL OR provider=? OR provider IS NULL"
        );
        let snapshot = crate::cold::read_selected(
            self.reader(),
            &["records"],
            &crate::cold::RecordScope {
                materialized,
                ..Default::default()
            },
        )?;
        let (recorded, unknown, estimated): (Option<f64>, i64, i64) =
            self.reader().conn.prepare_cached(&sql)?.query_row(
                params![
                    self.instance,
                    thread,
                    thread,
                    since,
                    now,
                    provider,
                    since,
                    provider,
                    provider
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
        drop(snapshot);
        // Subtract only the overlap with a linked report. This retains the
        // greater measurement, or both when there is no exact link.
        let value = (unknown == 0).then_some((recorded.unwrap_or(0.0), estimated));
        self.recorded
            .retain(|_, entry| entry.fresh(now, SPEND_CACHE_US));
        self.recorded.insert(
            scope,
            Cached {
                read_us: now,
                value,
            },
        );
        Ok(value.map(|(v, estimated)| (v + reported + reserved, estimated)))
    }

    fn quota_constraints(
        mut rows: Vec<Value>,
        provider: &str,
        policy: &Policy,
        limits: &[&Limit],
        entries: &[Entry],
        now: DateTime<Utc>,
        session: Option<&str>,
    ) -> Result<(Vec<Constraint>, Vec<Value>)> {
        let mut windows: std::collections::BTreeSet<String> = rows
            .iter()
            .filter_map(|r| r["window"].as_str().map(str::to_owned))
            .collect();
        windows.extend(limits.iter().filter_map(|l| l.window.clone()));
        let mut constraints = vec![];
        if windows.is_empty() {
            let mut c = Constraint::new(&Limit {
                provider: Some(provider.into()),
                period: Period::QuotaWindow,
                resource: Resource::QuotaPct,
                window: None,
                limit: 100.0,
            });
            c.problem = Some("No quota data for this provider.".into());
            constraints.push(c);
        }
        for window in windows {
            let limit = limits
                .iter()
                .find(|l| l.window.as_deref() == Some(&window))
                .map_or(100.0, |l| l.limit);
            let mut c = Constraint::new(&Limit {
                provider: Some(provider.into()),
                period: Period::QuotaWindow,
                resource: Resource::QuotaPct,
                window: Some(window.clone()),
                limit,
            });
            let reading = rows
                .iter_mut()
                .find(|r| r["window"].as_str() == Some(&window));
            c.headroom = reading.and_then(|r| {
                let at = parse_time(r["sampled_at"].as_str()?)?;
                let age = age(now, at);
                r["age_seconds"] = json!(age);
                let reset_passed = parse_time(r["reset_at"].as_str()?)? <= now;
                r["reset_passed"] = json!(reset_passed);
                if !(0.0..=policy.max_quota_age_seconds as f64).contains(&age) || reset_passed {
                    return None;
                }
                let used = r["used_percentage"]
                    .as_f64()
                    .filter(|v| (0.0..=100.0).contains(v))?;
                // Hold for forecast background spend while this authorization can be used.
                let forecast = &r["budget_forecast"];
                let expected = forecast["used_percentage"].as_f64()?.max(used);
                let upper = forecast["upper_used_percentage"].as_f64()?.max(expected);
                let band = expected + (upper - expected) * policy.forecast_safety_pct / 100.0;
                let burst = r["budget_unattributed_burst_pct"].as_f64()?;
                let projected = band.max((used + burst).min(100.0));
                r["budget_projected_used_percentage"] = json!(projected);
                let held = entries
                    .iter()
                    .filter(|e| {
                        e.provider == provider
                            && (e.finished_us.is_none()
                                || e.finished_us.is_some_and(|t| t >= at.timestamp_micros()))
                    })
                    .try_fold(0.0, |sum, e| {
                        if let Some(actual) = e.actual {
                            Some(sum + actual.quota_pct?)
                        } else if e.finished_us.is_none() {
                            Some(sum + e.hold(Resource::QuotaPct)?)
                        } else {
                            Some(sum)
                        }
                    })?;
                let headroom = limit - projected - held;
                if let Some(session) = session {
                    let recent = now.timestamp_micros() - policy.reservation_seconds * 1_000_000;
                    let reset = parse_time(r["reset_at"].as_str()?)?.timestamp_micros();
                    let start = r["window_minutes"]
                        .as_i64()
                        .and_then(|minutes| reset.checked_sub(minutes.checked_mul(60_000_000)?))
                        .unwrap_or(recent);
                    let peer_hold =
                        peer_quota_hold(entries, provider, session, recent.max(start), headroom);
                    r["budget_peer_hold_pct"] = json!(peer_hold);
                    return Some(headroom - peer_hold);
                }
                Some(headroom)
            });
            if c.headroom.is_none() {
                c.problem = Some(format!(
                    "No fresh, complete quota and forecast data for the {window} window."
                ));
            }
            constraints.push(c);
        }
        Ok((constraints, rows))
    }

    fn quota_readings(
        &mut self,
        provider: &str,
        entries: &[Entry],
        now: DateTime<Utc>,
        seconds: i64,
    ) -> Result<Vec<Value>> {
        if let Some(cache) = &self.sampled_quota {
            let snapshot = cache.0.read().expect("quota cache lock").clone();
            return snapshot.map_or_else(
                || Ok(vec![]),
                |snapshot| snapshot.project(provider, entries, now, seconds),
            );
        }
        let read_us = now.timestamp_micros();
        if let Some(readings) = self.readings.get(provider)
            && readings.fresh(read_us, QUOTA_CACHE_US)
        {
            return readings.value.project(provider, entries, now, seconds);
        }
        let value = QuotaSnapshot::load(self.reader(), now, Some(provider))?;
        let rows = value.project(provider, entries, now, seconds)?;
        self.readings
            .retain(|_, entry| entry.fresh(read_us, QUOTA_CACHE_US));
        self.readings
            .insert(provider.into(), Cached { read_us, value });
        Ok(rows)
    }
}

fn peer_quota_hold(
    entries: &[Entry],
    provider: &str,
    session: &str,
    since: i64,
    headroom: f64,
) -> f64 {
    if headroom <= 0.0 {
        return 0.0;
    }
    let mut commitments = HashMap::from([(session, 0.0)]);
    for entry in entries.iter().filter(|entry| entry.provider == provider) {
        let Some(id) = entry.session_id.as_deref() else {
            continue;
        };
        let charge = match entry.finished_us {
            Some(at) if at >= since => entry.actual.and_then(|a| a.quota_pct),
            Some(_) => None,
            None => entry.hold(Resource::QuotaPct),
        };
        if let Some(charge) = charge {
            *commitments.entry(id).or_default() += charge;
        }
    }
    let share = (headroom + commitments.values().sum::<f64>()) / commitments.len() as f64;
    // Give a session room for its next indivisible step while it still has
    // some of its share. Borrowing after that preserves active peers' shares.
    if commitments[session] < share {
        return 0.0;
    }
    commitments
        .into_iter()
        .filter(|(id, _)| *id != session)
        .map(|(_, committed)| (share - committed).max(0.0))
        .sum::<f64>()
        .min(headroom)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, default_config};
    use chrono::Duration;

    fn fixture(now: DateTime<Utc>) -> (tempfile::TempDir, Config, Budget) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, default_config(dir.path())).unwrap();
        let config = Config::load_from(&path).unwrap();
        let store = Store::open(&config).unwrap();
        let expiry = now + Duration::minutes(5);
        store.conn.execute("INSERT INTO quota_samples VALUES ('codex','five_hour',?,30,?,300,NULL,'synthetic')",
            params![now.to_rfc3339(), expiry.to_rfc3339()]).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO checkpoints VALUES (?, ?, ?)",
                params![
                    config.source.instance_id,
                    now.to_rfc3339(),
                    now.to_rfc3339()
                ],
            )
            .unwrap();
        let budget =
            Budget::new(store, Policy::default(), config.source.instance_id.clone()).unwrap();
        (dir, config, budget)
    }

    fn spend(tokens: u64) -> Check {
        Check {
            agent: None,
            provider: "openai".into(),
            model: None,
            estimate: Amount {
                tokens: Some(tokens),
                quota_pct: Some(0.1),
                usd: None,
            },
            thread_id: None,
            session_id: Some("example".into()),
            purpose: None,
        }
    }

    fn cap(period: Period, limit: f64) -> Limit {
        Limit {
            provider: None,
            period,
            resource: Resource::Tokens,
            limit,
            window: None,
        }
    }

    #[test]
    fn usd_limits_use_catalog_cost_and_flag_estimated_turns() {
        let now = DateTime::parse_from_rfc3339("2026-11-29T12:00:00Z")
            .unwrap()
            .to_utc();
        let (_dir, config, mut budget) = fixture(now);
        budget
            .set_policy(Policy {
                limits: vec![Limit {
                    resource: Resource::Usd,
                    ..cap(Period::Day, 1.0)
                }],
                ..Policy::default()
            })
            .unwrap();
        budget.store().conn.execute(
            "INSERT INTO records BY NAME SELECT
             'priced-turn' AS id,'model_turn' AS kind,? AS instance_id,'source' AS source_id,'thread' AS thread_id,
             ? AS occurred_at,? AS source_updated_at,'partial' AS capture_quality,
             't3_sqlite_v2' AS capture_source,'v2' AS source_version,? AS captured_at,
             'synthetic' AS payload_hash,'{\"cost_usd\":0.01}'::JSON AS data,
             'codex' AS agent_provider,'gpt-6.2-sol' AS model,
             'complete' AS usage_status,300000 AS input_tokens,0 AS output_tokens",
            params![config.source.instance_id,now.to_rfc3339(),now.to_rfc3339(),now.to_rfc3339()],
        ).unwrap();
        let mut request = spend(1);
        request.estimate.usd = Some(0.1);
        let result = budget.check_at(request, now).unwrap();
        assert_eq!(result["allowed"], false);
        assert_eq!(result["binding_constraint"]["resource"], "usd");
        assert_eq!(result["binding_constraint"]["estimated_cost_turns"], 1);
        assert!(result["binding_constraint"]["headroom"].as_f64().unwrap() < 0.0);
    }

    #[test]
    fn durable_reservation_blocks_other_estimates_and_charges_actual_once() {
        let now = clock();
        let (_dir, config, mut budget) = fixture(now);
        let policy = Policy {
            limits: vec![cap(Period::Session, 100.0)],
            ..Policy::default()
        };
        budget.set_policy(policy).unwrap();
        let first = budget.check_at(spend(60), now).unwrap();
        assert_eq!(first["allowed"], true);
        let id = first["reservation_id"].as_str().unwrap().to_owned();
        drop(budget);
        let mut budget = Budget::new(
            Store::open(&config).unwrap(),
            Policy::default(),
            config.source.instance_id,
        )
        .unwrap();
        assert_eq!(budget.check_at(spend(60), now).unwrap()["allowed"], false);
        let report = || Finish {
            reservation_id: id.clone(),
            record_id: None,
            actual: Some(Amount {
                tokens: Some(35),
                quota_pct: Some(0.06),
                usd: None,
            }),
        };
        assert!(budget.finish_at(report(), now).unwrap().is_some());
        assert!(budget.finish_at(report(), now).unwrap().is_some());
        let next = budget.check_at(spend(50), now).unwrap();
        assert_eq!(next["allowed"], true);
        assert_eq!(next["binding_constraint"]["remaining"], 0.0);
        assert!(
            budget
                .finish_at(
                    Finish {
                        reservation_id: id,
                        actual: None,
                        record_id: None
                    },
                    now
                )
                .is_err()
        );
    }

    #[test]
    fn status_shows_live_holds_scoped_headroom_and_latest_decision() {
        let now = clock();
        let (_dir, config, mut budget) = fixture(now);
        budget
            .set_policy(Policy {
                limits: vec![cap(Period::Session, 100.)],
                reservation_seconds: 30,
                ..Policy::default()
            })
            .unwrap();
        let mut request = spend(60);
        request.agent = Some("codex-cli".into());
        request.purpose = Some("private synthetic purpose".into());
        let accepted = budget.check_at(request, now).unwrap();
        assert_eq!(accepted["allowed"], true);
        let denied = budget.check_at(spend(60), now).unwrap();
        let status = budget
            .status_at(None, Some("example".into()), 1, now)
            .unwrap();
        let reservation = &status["reservations"][0];
        assert_eq!(reservation["agent"], "codex-cli");
        assert_eq!(reservation["session_id"], "example");
        assert_eq!(reservation["reservation_id"], accepted["reservation_id"]);
        assert_eq!(reservation["held"]["tokens"], 78.);
        assert_eq!(status["budgets"][0]["headroom"], 22.);
        assert_eq!(status["quota_windows"][0]["window"], "five_hour");
        assert!(status["quota_windows"][0]["headroom"].as_f64().unwrap() < 70.);
        assert_eq!(status["decisions"].as_array().unwrap().len(), 1);
        assert_eq!(status["decisions"][0]["allowed"], false);
        assert_eq!(status["decisions"][0]["reason"], denied["reason"]);
        assert!(!status.to_string().contains("private synthetic purpose"));

        drop(budget);
        let mut budget = Budget::new(
            Store::open(&config).unwrap(),
            Policy::default(),
            config.source.instance_id,
        )
        .unwrap();
        let status = budget.status_at(None, None, 10, now).unwrap();
        assert_eq!(status["reservations"].as_array().unwrap().len(), 1);
        assert_eq!(status["decisions"], json!([]));
        assert!(status["budgets"][0]["headroom"].is_null());
        let status = budget
            .status_at(None, Some("example".into()), 0, now + Duration::seconds(30))
            .unwrap();
        assert_eq!(status["reservations"], json!([]));
        assert_eq!(status["budgets"][0]["headroom"], 100.);
    }

    #[test]
    fn expired_or_released_holds_free_capacity_and_stale_quota_denies() {
        let now = clock();
        let (_dir, _config, mut budget) = fixture(now);
        budget
            .set_policy(Policy {
                reservation_seconds: 2,
                max_quota_age_seconds: 10,
                limits: vec![cap(Period::Session, 100.0)],
                ..Policy::default()
            })
            .unwrap();
        let initial = budget.check_at(spend(70), now).unwrap();
        assert_eq!(initial["allowed"], true);
        let after_expiry = now + Duration::seconds(3);
        let second = budget.check_at(spend(70), after_expiry).unwrap();
        assert_eq!(second["allowed"], true);
        budget
            .finish_at(
                Finish {
                    reservation_id: second["reservation_id"].as_str().unwrap().into(),
                    actual: None,
                    record_id: None,
                },
                after_expiry,
            )
            .unwrap();
        assert_eq!(
            budget.check_at(spend(70), after_expiry).unwrap()["allowed"],
            true
        );
        let stale = budget
            .check_at(spend(1), now + Duration::seconds(11))
            .unwrap();
        assert_eq!(stale["allowed"], false);
        assert_eq!(stale["binding_constraint"]["period"], "quota_window");
        assert!(stale["quota"][0]["age_seconds"].as_f64().unwrap() >= 11.0);
    }

    #[test]
    fn settled_ratios_raise_only_the_matching_model_and_resource_hold() {
        let now = clock();
        let (_dir, _config, mut budget) = fixture(now);
        budget
            .set_policy(Policy {
                limits: vec![cap(Period::Session, 100.0)],
                ..Policy::default()
            })
            .unwrap();
        let mut request = spend(40);
        request.model = Some("first".into());
        let decision = budget.check_at(request, now).unwrap();
        budget
            .finish_at(
                Finish {
                    reservation_id: decision["reservation_id"].as_str().unwrap().into(),
                    actual: Some(spend(60).estimate),
                    record_id: None,
                },
                now,
            )
            .unwrap();

        let mut request = spend(30);
        request.model = Some("first".into());
        let calibrated = budget.check_at(request, now).unwrap();
        assert_eq!(calibrated["allowed"], false);
        assert_eq!(calibrated["estimate_multipliers"]["tokens"], 1.5);
        assert_eq!(calibrated["estimate_multipliers"]["quota_pct"], 1.3);

        let mut request = spend(30);
        request.model = Some("second".into());
        assert_eq!(budget.check_at(request, now).unwrap()["allowed"], true);
    }

    #[test]
    fn sampled_quota_reserves_a_forecast_band_until_the_hold_expires() {
        let now = clock();
        let (_dir, _config, budget) = fixture(now);
        let cache = QuotaCache::default();
        cache.refresh(budget.store()).unwrap();
        let mut budget = budget.with_quota_cache(cache);
        budget
            .set_policy(Policy {
                reservation_seconds: 60,
                ..Policy::default()
            })
            .unwrap();
        let decision = budget.check_at(spend(1), now).unwrap();
        let row = &decision["quota"][0];
        let hold_at = parse_time(row["budget_forecast"]["at"].as_str().unwrap()).unwrap();
        assert_eq!(
            hold_at.timestamp_millis(),
            (now + Duration::minutes(1)).timestamp_millis()
        );
        let projected = row["budget_projected_used_percentage"].as_f64().unwrap();
        assert!(projected > 30.0);
        assert!(
            projected
                < row["forecast"]["at_reset"]["upper_used_percentage"]
                    .as_f64()
                    .unwrap()
        );
    }

    #[test]
    fn quota_borrowers_preserve_recent_peer_shares() {
        let entry = |id: &str, quota, finished_us| Entry {
            agent: None,
            provider: "codex".into(),
            model: None,
            thread_id: None,
            session_id: Some(id.into()),
            estimate: Amount::default(),
            multiplier: 1.3,
            calibrated: None,
            expires_us: finished_us,
            finished_us: Some(finished_us),
            actual: Some(Amount {
                quota_pct: Some(quota),
                ..Amount::default()
            }),
            record_id: None,
        };
        let entries = [
            entry("long", 8.0, 2),
            entry("short", 2.0, 2),
            entry("old", 8.0, 0),
        ];
        assert_eq!(peer_quota_hold(&entries, "codex", "long", 1, 4.0), 4.0);
        assert_eq!(peer_quota_hold(&entries, "codex", "short", 1, 4.0), 0.0);
        assert_eq!(peer_quota_hold(&entries, "codex", "new", 1, 4.0), 0.0);
    }

    #[test]
    fn daily_accounting_includes_imports_and_missing_dimensions_close_the_gate() {
        let now = clock();
        let (_dir, config, mut budget) = fixture(now);
        budget
            .set_policy(Policy {
                limits: vec![cap(Period::Day, 100.0)],
                ..Policy::default()
            })
            .unwrap();
        let stamp = now.to_rfc3339();
        let record_id = "a".repeat(64);
        budget
            .store()
            .conn
            .execute(
                "INSERT INTO records BY NAME SELECT
                ? AS id, 'model_turn' AS kind, ? AS instance_id, 'test-turn' AS source_id, 'thread' AS thread_id,
                ? AS occurred_at, ? AS source_updated_at, 'partial' AS capture_quality,
                't3_sqlite_v2' AS capture_source, 'v2' AS source_version, ? AS captured_at,
                'synthetic' AS payload_hash, '{}'::JSON AS data, 'codex' AS agent_provider,
                'complete' AS usage_status, 80 AS total_tokens",
                params![record_id, config.source.instance_id, stamp, stamp, stamp],
            )
            .unwrap();
        let denied = budget.check_at(spend(20), now).unwrap();
        assert_eq!(denied["allowed"], false);
        assert_eq!(denied["binding_constraint"]["headroom"], 20.0);
        assert_eq!(denied["suggested_smaller_estimate"]["tokens"], 15);
        let mut linked = spend(10);
        linked.thread_id = Some("thread".into());
        let approved = budget.check_at(linked, now).unwrap();
        let report = |record_id| Finish {
            reservation_id: approved["reservation_id"].as_str().unwrap().into(),
            actual: Some(spend(10).estimate),
            record_id,
        };
        let settled = budget.finish_at(report(None), now).unwrap().unwrap();
        assert_eq!(budget.check_at(spend(15), now).unwrap()["allowed"], false);
        let linked = budget
            .finish_at(report(Some(record_id)), now + Duration::milliseconds(10))
            .unwrap()
            .unwrap();
        assert_eq!(settled["finished_at"], linked["finished_at"]);
        assert_eq!(budget.finish_at(report(None), now).unwrap(), Some(linked));
        assert_eq!(budget.check_at(spend(15), now).unwrap()["allowed"], true);
        let mut missing = spend(1);
        missing.estimate.tokens = None;
        assert_eq!(budget.check_at(missing, now).unwrap()["allowed"], false);
        budget
            .store()
            .conn
            .execute("UPDATE records SET total_tokens=NULL", [])
            .unwrap();
        budget.recorded.clear();
        assert_eq!(budget.check_at(spend(1), now).unwrap()["allowed"], false);
        budget
            .store()
            .conn
            .execute("DELETE FROM checkpoints", [])
            .unwrap();
        budget.checkpoint = None;
        let denied = budget.check_at(spend(1), now).unwrap();
        assert_eq!(denied["spend_data_age_seconds"], Value::Null);
        assert!(
            denied["reason"]
                .as_str()
                .unwrap()
                .contains("No fresh recorded spend")
        );
    }
}
