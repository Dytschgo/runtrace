pub fn id(instance: &str, kind: &str, source: &str) -> String {
    hash(&format!("{instance}\0{kind}\0{source}"))
}

pub fn parse_time(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|d| d.with_timezone(&chrono::Utc))
        .or_else(|| {
            ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"]
                .into_iter()
                .find_map(|format| chrono::NaiveDateTime::parse_from_str(value, format).ok())
                .map(|d| d.and_utc())
        })
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|d| d.and_utc())
        })
}
pub fn time_before(a: &str, b: &str) -> bool {
    parse_time(a).zip(parse_time(b)).is_some_and(|(a, b)| a < b)
}

pub(crate) fn content_expired(days: i64, kind: &str, date: &str) -> bool {
    ["prompt", "answer", "tool", "agent"].contains(&kind)
        && parse_time(date).is_some_and(|t| t < retention_cutoff(days))
}

pub(crate) fn strip_expired_content(days: i64, kind: &str, date: &str, data: &mut Value) {
    if content_expired(days, kind, date)
        && let Some(object) = data.as_object_mut()
    {
        object.remove("content_redacted");
        object.remove("content_ciphertext");
    }
}

/// One record for `Store::put_many`, with the provenance `put` takes as arguments.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Incoming {
    pub kind: String,
    pub source: String,
    pub project: String,
    pub thread: String,
    pub run: String,
    pub date: String,
    pub updated: String,
    pub quality: String,
    pub version: String,
    #[serde(skip)]
    pub capture_source: &'static str,
    pub data: Value,
}

pub(crate) fn canonical_remote(remote: &str) -> String {
    let trimmed = remote.trim().split(['?', '#']).next().unwrap_or("");
    let without_protocol = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let without_credentials = without_protocol
        .rsplit_once('@')
        .map(|(_, rest)| rest)
        .unwrap_or(without_protocol);
    without_credentials
        .replace(':', "/")
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .to_lowercase()
}
