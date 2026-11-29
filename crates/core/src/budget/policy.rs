//! Budget settings, supported resources and validation.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub estimate_margin_pct: f64,
    /// Fraction of the distance from expected usage to the upper scenario.
    pub forecast_safety_pct: f64,
    pub max_quota_age_seconds: i64,
    pub max_spend_age_seconds: i64,
    pub reservation_seconds: i64,
    pub limits: Vec<Limit>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            estimate_margin_pct: 30.0,
            forecast_safety_pct: 50.0,
            max_quota_age_seconds: 180,
            max_spend_age_seconds: 900,
            reservation_seconds: 300,
            limits: vec![],
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limit {
    pub provider: Option<String>,
    pub period: Period,
    pub resource: Resource,
    /// For quota_window, the configured limit is the maximum used percentage.
    pub limit: f64,
    pub window: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    Day,
    Thread,
    Session,
    QuotaWindow,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Resource {
    Tokens,
    Usd,
    QuotaPct,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Amount {
    pub tokens: Option<u64>,
    pub usd: Option<f64>,
    pub quota_pct: Option<f64>,
}

impl Amount {
    pub(super) fn get(self, resource: Resource) -> Option<f64> {
        match resource {
            Resource::Tokens => self.tokens.map(|v| v as f64),
            Resource::Usd => self.usd,
            Resource::QuotaPct => self.quota_pct,
        }
    }

    pub(super) fn validate(self, positive: bool) -> Result<()> {
        ensure!(
            RESOURCES
                .iter()
                .any(|r| self.get(*r).is_some_and(|v| !positive || v > 0.0)),
            "Supply at least one amount{}",
            if positive { " greater than zero" } else { "" }
        );
        for resource in RESOURCES {
            if let Some(v) = self.get(resource) {
                validate_value(resource, v)?;
            }
        }
        Ok(())
    }
}

pub(super) const RESOURCES: [Resource; 3] = [Resource::Tokens, Resource::Usd, Resource::QuotaPct];

fn validate_value(resource: Resource, v: f64) -> Result<()> {
    let max = match resource {
        Resource::Tokens => 1_000_000_000_000.0,
        Resource::Usd => 1_000_000_000.0,
        Resource::QuotaPct => 100.0,
    };
    ensure!(
        v.is_finite()
            && (0.0..=max).contains(&v)
            && (resource != Resource::Tokens || v.fract() == 0.0),
        "Invalid {resource:?} amount"
    );
    Ok(())
}

pub(super) fn provider_key(provider: &str) -> String {
    match provider.to_ascii_lowercase().as_str() {
        "openai" => "codex".into(),
        "anthropic" | "claudeagent" => "claude".into(),
        value => value.into(),
    }
}

pub(super) fn identifier(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && s.trim() == s && !s.chars().any(char::is_control)
}

impl Policy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (0.0..=100.0).contains(&self.forecast_safety_pct),
            "forecast_safety_pct must be 0–100"
        );
        ensure!(
            (0.0..=400.0).contains(&self.estimate_margin_pct),
            "estimate_margin_pct must be 0–400"
        );
        ensure!(
            (1..=3600).contains(&self.max_quota_age_seconds),
            "max_quota_age_seconds must be 1–3600"
        );
        ensure!(
            (1..=86400).contains(&self.max_spend_age_seconds),
            "max_spend_age_seconds must be 1–86400"
        );
        ensure!(
            (1..=3600).contains(&self.reservation_seconds),
            "reservation_seconds must be 1–3600"
        );
        ensure!(self.limits.len() <= 100, "At most 100 limits are supported");
        let mut keys = std::collections::HashSet::new();
        for l in &self.limits {
            ensure!(
                l.provider.as_deref().is_none_or(identifier),
                "Invalid provider"
            );
            ensure!(
                l.window.as_deref().is_none_or(identifier),
                "Invalid quota window"
            );
            ensure!(
                if l.period == Period::QuotaWindow {
                    l.resource == Resource::QuotaPct && l.provider.is_some() && l.window.is_some()
                } else {
                    l.resource != Resource::QuotaPct && l.window.is_none()
                },
                "quota_pct requires quota_window, provider and window. Token and USD limits use day, thread or session"
            );
            validate_value(l.resource, l.limit)?;
            ensure!(
                keys.insert((
                    l.provider.as_deref().map(provider_key),
                    l.period,
                    l.resource,
                    l.window.as_deref()
                )),
                "Duplicate budget limit"
            );
        }
        Ok(())
    }
}
