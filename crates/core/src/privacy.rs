use anyhow::{Result, anyhow};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce, aead::Aead};
use rand::RngCore;
use regex::{Regex, RegexSet};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{borrow::Cow, sync::LazyLock};
pub fn hash(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}
// The first expression contains only necessary literals from the full match.
const PATTERNS: [(&str, &str, &str, &str); 7] = [
    (
        "private_key",
        "[REDACTED:private_key]",
        r"-----BEGIN ",
        // A captured excerpt can end before the closing line.
        r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?(?:-----END [A-Z ]*PRIVATE KEY-----|\z)",
    ),
    (
        "provider_key",
        "[REDACTED:provider_key]",
        r"sk-|gh[pousr]_|github_pat_|AKIA",
        r"\b(?:sk-(?:ant-)?[A-Za-z0-9_-]{16,}|gh[pousr]_[A-Za-z0-9_]{16,}|github_pat_[A-Za-z0-9_]{16,}|AKIA[A-Z0-9]{16})\b",
    ),
    (
        "bearer",
        "[REDACTED:bearer]",
        r"(?i)bearer",
        r"(?i)bearer\s+[A-Za-z0-9._~+/=-]{8,}",
    ),
    (
        "jwt",
        "[REDACTED:jwt]",
        r"eyJ",
        r"\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
    ),
    (
        "connection_string",
        "[REDACTED:connection_string]",
        r"://",
        r"(?i)(?:postgres(?:ql)?|mysql|mongodb(?:\+srv)?|redis|mssql)://[^\s\x22']+",
    ),
    (
        "secret_assignment",
        "[REDACTED:secret_assignment]",
        r"(?i)TOKEN|SECRET|PASSWORD|(?:API|ACCESS|PRIVATE)[_-]?KEY|CREDENTIAL|AUTHORIZATION",
        // Quoted names must end in the credential name, leaving "input_tokens" alone.
        r#"(?isx)
            (?:\\?["'])?\b[A-Z0-9_]*
            (?:TOKEN|SECRET|PASSWORD|(?:API|ACCESS|PRIVATE)[_-]?KEY|CREDENTIALS?|AUTHORIZATION)
            (?:\\?["']|[A-Z0-9_]*)
            (?:\s|\\[rnt])* [:=] (?:\s|\\[rnt])*"#,
    ),
    (
        "path",
        "[REDACTED:path]",
        r":\\|/home/|/Users/",
        r"(?:[A-Za-z]:\\(?:[^\s\x22<>|]+)|/(?:home|Users)/[^\s\x22]+)",
    ),
];
// Scan values separately so a bare query parameter cannot consume the next
// field's name. An open quote protects the rest of a truncated excerpt.
static ASSIGNMENT_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?isx)\A(?:
              \\" (?:\\{3}"|\\[^"]|[^\\])*    (?:\\"|\\?\z)
            | \\' (?:\\{2,3}'|\\[^']|[^\\])*  (?:\\'|\\?\z)
            | "   (?:\\.|[^"\\])*             (?:"|\\?\z)
            | (?:Basic|Bearer)[\x20\t]+[^\s,;]+
        )"#,
    )
    .unwrap()
});
static GUARDS: LazyLock<RegexSet> =
    LazyLock::new(|| RegexSet::new(PATTERNS.map(|(_, _, guard, _)| guard)).unwrap());
static RULES: LazyLock<[Regex; PATTERNS.len()]> =
    LazyLock::new(|| PATTERNS.map(|(_, _, _, pattern)| Regex::new(pattern).unwrap()));
#[derive(Debug, Serialize, Deserialize)]
pub struct Protected {
    pub content_redacted: Option<String>,
    pub content_ciphertext: Option<String>,
    pub content_hash: String,
    pub redaction_count: usize,
    pub redaction_categories: Vec<String>,
    pub character_count: usize,
    pub line_count: usize,
}

impl Protected {
    pub(crate) fn into_data(self) -> Value {
        Value::Object(
            [
                (
                    "content_redacted",
                    self.content_redacted.map_or(Value::Null, Value::String),
                ),
                (
                    "content_ciphertext",
                    self.content_ciphertext.map_or(Value::Null, Value::String),
                ),
                ("content_hash", Value::String(self.content_hash)),
                ("redaction_count", self.redaction_count.into()),
                ("redaction_categories", self.redaction_categories.into()),
                ("character_count", self.character_count.into()),
                ("line_count", self.line_count.into()),
            ]
            .into_iter()
            .map(|(field, value)| (field.into(), value))
            .collect(),
        )
    }
}
const ATOM_PATTERN: &str = r"\b[A-Za-z0-9_+/=-]{32,}\b";
static ATOMS: LazyLock<Regex> = LazyLock::new(|| Regex::new(ATOM_PATTERN).unwrap());
const ENTROPY: u16 = 1 << PATTERNS.len();
const SECRET_FIELD: u16 = ENTROPY << 1;

thread_local! {
    // Clones share the compiled automata and keep independent search caches.
    static REDACTORS: (RegexSet, [Regex; PATTERNS.len()], Regex) =
        (GUARDS.clone(), RULES.clone(), ATOMS.clone());
}

pub fn redact(s: &str) -> (String, usize, Vec<String>) {
    let (redacted, count, mask) = redact_text(s);
    (redacted.into_owned(), count, categories(mask))
}

fn categories(mask: u16) -> Vec<String> {
    let mut out = Vec::with_capacity(mask.count_ones() as usize);
    for (index, (name, _, _, _)) in PATTERNS.iter().enumerate() {
        if mask & (1 << index) != 0 {
            out.push((*name).into());
        }
    }
    if mask & ENTROPY != 0 {
        out.push("high_entropy".into());
    }
    if mask & SECRET_FIELD != 0 {
        out.push("secret_json_field".into());
    }
    out.sort_unstable();
    out
}

fn redact_text(s: &str) -> (Cow<'_, str>, usize, u16) {
    // The shortest possible secret match is a four-byte Windows path.
    if s.len() < 4 {
        return (Cow::Borrowed(s), 0, 0);
    }
    REDACTORS.with(|(guards, rules, atoms)| apply_redactions(s, guards.matches(s), rules, atoms))
}

fn single_quoted_len(value: &str) -> usize {
    // In JSON-encoded command text an escaped apostrophe has two backslashes.
    // Treat it as part of the value unless another field clearly follows it.
    static NEXT_FIELD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\A[\s,;]+["']?[\w.-]+["']?\s*[:=]"#).unwrap());
    let mut slashes = 0;
    for (i, b) in value.bytes().enumerate().skip(1) {
        if b == b'\\' {
            slashes += 1;
            continue;
        }
        if b == b'\''
            && (slashes % 4 == 0 || (slashes % 4 == 2 && NEXT_FIELD.is_match(&value[i + 1..])))
        {
            return i + 1;
        }
        slashes = 0;
    }
    value.len()
}

fn usage_counter(field: &str) -> bool {
    matches!(
        field,
        "input_tokens"
            | "cached_input_tokens"
            | "output_tokens"
            | "total_tokens"
            | "reasoning_tokens"
            | "cache_write_tokens"
            | "reasoning_output_tokens"
            | "cache_write_input_tokens"
    )
}

fn assignment_end(s: &str, header: regex::Match<'_>, bare_end: &mut usize) -> Option<usize> {
    let start = header.end();
    let tail = &s[start..];
    if tail.starts_with('\'') {
        return Some(start + single_quoted_len(tail));
    }
    if let Some(value) = ASSIGNMENT_VALUE.find(tail) {
        return Some(start + value.end());
    }
    // Many query parameters can share one unbroken bare value.
    // Scan to its delimiter only once.
    if start >= *bare_end {
        *bare_end = start
            + tail
                .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';'))
                .unwrap_or(tail.len());
    }
    let field = header.as_str().trim_end_matches(['=', ':', ' ', '\t']);
    if usage_counter(field) && s[start..*bare_end].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    (start < *bare_end).then_some(*bare_end)
}

fn apply_redactions<'a>(
    s: &'a str,
    candidates: impl IntoIterator<Item = usize>,
    rules: &[Regex; PATTERNS.len()],
    atoms: &Regex,
) -> (Cow<'a, str>, usize, u16) {
    // Match the original text. A URL can overlap an assignment and replacing
    // either first can destroy the delimiter the other rule needs. Keep only
    // the next match per rule, even for large tool outputs.
    let mut pending = Vec::new();
    for index in candidates {
        let mut matches = rules[index].find_iter(s);
        if let Some(hit) = matches.next() {
            pending.push((index, hit, matches));
        }
    }
    let mut count = 0;
    let mut mask = 0;
    let mut out = Cow::Borrowed(s);
    if !pending.is_empty() {
        let mut replaced = String::with_capacity(s.len());
        let mut end = 0;
        let mut bare_end = 0;
        while let Some((slot, _)) = pending
            .iter()
            .enumerate()
            .min_by_key(|(_, (index, hit, _))| (hit.start(), *index))
        {
            let (index, hit, mut matches) = pending.swap_remove(slot);
            if let Some(next) = matches.next() {
                pending.push((index, next, matches));
            }
            let (name, replacement, _, _) = PATTERNS[index];
            let until = if name == "secret_assignment" {
                let Some(end) = assignment_end(s, hit, &mut bare_end) else {
                    continue;
                };
                end
            } else {
                hit.end()
            };
            // Keep nested credential categories (e.g. a bearer token inside a
            // header). Ignore path-like escapes inside already hidden text.
            if name == "path" && until <= end {
                continue;
            }
            mask |= 1 << index;
            if until <= end {
                continue;
            }
            replaced.push_str(&s[end..hit.start().max(end)]);
            replaced.push_str(replacement);
            end = until;
            count += 1;
        }
        replaced.push_str(&s[end..]);
        out = Cow::Owned(replaced);
    }
    // Conservatively remove long high-entropy atoms, including opaque session tokens.
    let mut replaced = None;
    let mut end = 0;
    for hit in atoms.find_iter(if out.len() >= 32 { &out } else { "" }) {
        let x = hit.as_str();
        // ATOMS matches ASCII only. Keep the original histogram order and
        // floating-point calculation so borderline classifications stay stable.
        let mut freq = [0f64; 128];
        for b in x.bytes() {
            freq[b as usize] += 1.;
        }
        let entropy: f64 = freq
            .iter()
            .filter(|v| **v > 0.)
            .map(|v| {
                let p = v / x.len() as f64;
                -p * p.log2()
            })
            .sum();
        if entropy > 4.3 {
            let replaced = replaced.get_or_insert_with(|| String::with_capacity(out.len()));
            replaced.push_str(&out[end..hit.start()]);
            replaced.push_str("[REDACTED:high_entropy]");
            end = hit.end();
            count += 1;
        }
    }
    if let Some(mut replaced) = replaced {
        replaced.push_str(&out[end..]);
        out = Cow::Owned(replaced);
        mask |= ENTROPY;
    }
    (out, count, mask)
}
pub use crate::content_key::key;
pub fn encrypt(s: &str, k: &[u8; 32]) -> Result<String> {
    let cipher = XChaCha20Poly1305::new(k.into());
    let mut nonce = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut nonce);
    let bytes = cipher
        .encrypt(XNonce::from_slice(&nonce), s.as_bytes())
        .map_err(|_| anyhow!("Encryption failed"))?;
    Ok(format!("{}:{}", hex::encode(nonce), hex::encode(bytes)))
}
pub fn decrypt(s: &str, k: &[u8; 32]) -> Result<String> {
    let (n, c) = s
        .split_once(':')
        .ok_or_else(|| anyhow!("Invalid ciphertext"))?;
    let n = hex::decode(n)?;
    anyhow::ensure!(n.len() == 24, "Invalid nonce");
    let bytes = XChaCha20Poly1305::new(k.into())
        .decrypt(XNonce::from_slice(&n), hex::decode(c)?.as_ref())
        .map_err(|_| anyhow!("Authentication failed"))?;
    Ok(String::from_utf8(bytes)?)
}
pub fn protect(s: &str, policy: &str, k: Option<&[u8; 32]>) -> Result<Protected> {
    protect_text(Cow::Borrowed(s), policy, k)
}

pub(crate) fn protect_owned_text(
    s: String,
    policy: &str,
    k: Option<&[u8; 32]>,
) -> Result<Protected> {
    protect_text(Cow::Owned(s), policy, k)
}

fn protect_text(s: Cow<'_, str>, policy: &str, k: Option<&[u8; 32]>) -> Result<Protected> {
    let (text, count, mask) = redact_text(&s);
    let content_ciphertext = if policy == "full_encrypted" {
        Some(encrypt(
            &s,
            k.ok_or_else(|| anyhow!("Encryption key required"))?,
        )?)
    } else {
        None
    };
    Ok(Protected {
        content_hash: hash(&s),
        character_count: s.chars().count(),
        line_count: s.lines().count(),
        content_redacted: if ["metadata_only", "disabled"].contains(&policy) {
            None
        } else {
            Some(match text {
                Cow::Borrowed(_) => s.into_owned(),
                Cow::Owned(redacted) => redacted,
            })
        },
        content_ciphertext,
        redaction_count: count,
        redaction_categories: categories(mask),
    })
}
/// Redact values before serializing so paths, quotes and secret assignments
/// cannot corrupt the surrounding tool argument/result JSON structure.
pub fn protect_json(value: &Value, policy: &str, key: Option<&[u8; 32]>) -> Result<Protected> {
    protect_owned_json(value.clone(), policy, key)
}

pub(crate) fn protect_owned_json(
    mut value: Value,
    policy: &str,
    key: Option<&[u8; 32]>,
) -> Result<Protected> {
    use std::io::{BufWriter, Write};

    #[derive(Default)]
    struct Fingerprint {
        sha: Sha256,
        characters: usize,
    }

    impl Write for Fingerprint {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.sha.update(bytes);
            // JSON is valid UTF-8. Count leading bytes across writer chunks.
            self.characters += bytes.iter().filter(|b| **b & 0xc0 != 0x80).count();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut fingerprint = Fingerprint::default();
    let content_ciphertext = if policy == "full_encrypted" {
        let original = value.to_string();
        fingerprint.write_all(original.as_bytes())?;
        Some(encrypt(
            &original,
            key.ok_or_else(|| anyhow!("Encryption key required"))?,
        )?)
    } else {
        // Adjacent JSON punctuation and escape writes share a hashing buffer.
        let mut output = BufWriter::new(&mut fingerprint);
        serde_json::to_writer(&mut output, &value)?;
        output.flush()?;
        None
    };

    let keep = !["metadata_only", "disabled"].contains(&policy);
    let mut count = 0;
    let mut mask = 0;
    redact_value(&mut value, keep, false, &mut count, &mut mask);
    Ok(Protected {
        content_redacted: keep.then(|| value.to_string()),
        content_ciphertext,
        content_hash: hex::encode(fingerprint.sha.finalize()),
        redaction_count: count,
        redaction_categories: categories(mask),
        character_count: fingerprint.characters,
        // Compact JSON escapes line feeds even when a field contains newlines.
        line_count: 1,
    })
}

fn redact_value(value: &mut Value, keep: bool, secret: bool, count: &mut usize, mask: &mut u16) {
    if secret && !value.is_null() {
        *count += 1;
        *mask |= SECRET_FIELD;
        if keep {
            *value = Value::String("[REDACTED:secret_json_field]".into());
        }
        return;
    }

    match value {
        Value::String(s) => {
            let (text, n, found) = redact_text(s);
            *count += n;
            *mask |= found;
            if keep && let Cow::Owned(text) = text {
                *s = text;
            }
        }
        Value::Array(values) => {
            for value in values {
                redact_value(value, keep, false, count, mask);
            }
        }
        Value::Object(values) => {
            let original = std::mem::take(values);
            for (index, (mut name, mut value)) in original.into_iter().enumerate() {
                let sensitive = sensitive_field(&name);
                let (text, n, found) = redact_text(&name);
                *count += n;
                *mask |= found;
                redact_value(&mut value, keep, sensitive, count, mask);
                if keep {
                    if n != 0 {
                        name = format!("{text}#{index}");
                    }
                    while values.contains_key(&name) {
                        name.push('_');
                    }
                    values.insert(name, value);
                }
            }
        }
        _ => {}
    }
}

fn sensitive_field(key: &str) -> bool {
    let normalized = key
        .bytes()
        .rev()
        .filter(|b| !matches!(b, b'_' | b'-'))
        .map(|b| b.to_ascii_lowercase());
    let ends_with = |suffix: &[u8]| {
        normalized
            .clone()
            .take(suffix.len())
            .eq(suffix.iter().rev().copied())
    };
    ends_with(b"password")
        || ends_with(b"token")
        || ends_with(b"apikey")
        || ends_with(b"accesskey")
        || ends_with(b"secret")
        || ends_with(b"privatekey")
        || ends_with(b"authorization")
        || ends_with(b"credential")
        || ends_with(b"credentials")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secrets() {
        for secret in [
            "sk-ant-abcdefghijklmnopqrstuvwxyz123456",
            "ghp_abcdefghijklmnopqrstuvwxyz123456",
            "Bearer abcdefghijklmnop",
            "PASSWORD=hello-secret",
            "AKIA1234567890123456",
            "postgres://user:pass@host/db",
        ] {
            assert!(!redact(secret).0.contains(secret));
        }
    }

    #[test]
    fn quoted_assignments_hide_the_whole_value() {
        for assignment in [
            r#""password": "two words, three; four""#,
            r#"'client_secret': 'it\'s private'"#,
            r#"password='it\\'s private'"#,
            r#"password='escaped\\' then private'"#,
            r#"PASSWORD="first \"second\" last""#,
            r#"\"apiKey\": \"one, two; three\""#,
            r#"\"apiKey\":\n\"first last\""#,
            r#"\"apiKey\"\t:\t\"first last\""#,
            r#"\"password\":\"one \\\"two\\\" three\""#,
            r#"\'password\': \'first last\'"#,
            r#"\'password\': \'it\\'s hidden\'"#,
            r#""Authorization": "Basic abc123""#,
            r#"\"Authorization\":\"Basic abc123\""#,
            "Authorization: Basic abc123",
            "apiKey=short",
            "api-key=short",
            "accessKey: short",
            "PRIVATE_KEY=short",
            "private-key='two words'",
        ] {
            let input = format!("before {assignment} after");
            let protected = protect(&input, "redacted_only", None).unwrap();
            assert_eq!(
                protected.content_redacted.as_deref(),
                Some("before [REDACTED:secret_assignment] after"),
                "{assignment}"
            );
            assert_eq!(protected.redaction_count, 1);
            assert_eq!(protected.redaction_categories, ["secret_assignment"]);
        }
        assert_eq!(
            redact("password=\"first line\nsecond line, still private").0,
            "[REDACTED:secret_assignment]"
        );
    }

    #[test]
    fn connection_redaction_preserves_escaped_delimiters() {
        for input in [
            r#"{"password":"redis://example\" secret tail"}"#,
            r#"{\"password\":\"redis://example\\\" secret tail\"}"#,
        ] {
            assert_eq!(redact(input).0, "{[REDACTED:secret_assignment]}");
        }
    }

    #[test]
    fn adjacent_credentials_are_matched_independently() {
        for input in [
            "authorization: Basic\npassword: hidden",
            r#"redis://host?token=abc&password="one hidden""#,
            r#"{"stdout":"PASSWORD='it\\'s-hidden'"}"#,
            r#"{"stdout":"PASSWORD='it\\'s-hidden "#,
            r#"{"stdout":"PASSWORD=\"first hidden"}"#,
        ] {
            assert!(!redact(input).0.contains("hidden"), "{input}");
        }
        let (text, count, categories) = redact("Authorization: Bearer fixturetoken0123456");
        assert_eq!(text, "[REDACTED:secret_assignment]");
        assert_eq!(count, 1);
        assert_eq!(categories, ["bearer", "secret_assignment"]);
        assert_eq!(
            redact(r#"password='ends\\' input_tokens=12"#).0,
            "[REDACTED:secret_assignment] input_tokens=12"
        );
        assert_eq!(
            redact(r#"password='ends\\' input_tokens=12 status='ok'"#).0,
            "[REDACTED:secret_assignment] input_tokens=12 status='ok'"
        );
    }

    #[test]
    fn numeric_usage_counts_survive_both_capture_paths() -> Result<()> {
        for key in [
            "input_tokens",
            "cached_input_tokens",
            "output_tokens",
            "total_tokens",
            "reasoning_tokens",
            "cache_write_tokens",
            "reasoning_output_tokens",
            "cache_write_input_tokens",
        ] {
            let text = format!("{key}=12");
            assert_eq!(redact(&text).0, text);
            let input = serde_json::json!({(key): 12});
            let saved = protect_json(&input, "redacted_only", None)?;
            assert_eq!(saved.content_redacted, Some(input.to_string()));
        }
        Ok(())
    }

    #[test]
    fn overlapping_assignments_and_connection_strings_hide_both() {
        for input in [
            r#"redis://example;PASSWORD="first last" after"#,
            "password=redis://user:first,last@example after",
        ] {
            let (text, count, categories) = redact(input);
            assert!(text.ends_with(" after"));
            assert!(!text.contains("first") && !text.contains("last"));
            assert_eq!(count, 2);
            assert_eq!(categories, ["connection_string", "secret_assignment"]);
        }
    }

    #[test]
    fn credential_fields_are_hidden_as_text_and_structured_data() -> Result<()> {
        for name in [
            "credential",
            "credentials",
            "clientCredential",
            "proxyAuthorization",
        ] {
            let input = serde_json::json!({(name): "short", "input_tokens": 12});
            let text = redact(&input.to_string()).0;
            assert!(!text.contains("short"), "{name}");
            assert!(text.contains(r#""input_tokens":12"#));
            let saved = protect_json(&input, "redacted_only", None)?;
            let stored: Value = serde_json::from_str(saved.content_redacted.as_ref().unwrap())?;
            assert_eq!(stored[name], "[REDACTED:secret_json_field]", "{name}");
            assert_eq!(stored["input_tokens"], 12);
        }
        Ok(())
    }

    #[test]
    fn tool_results_redact_embedded_text_and_keep_usage_fields() -> Result<()> {
        let result = serde_json::json!({
            "accessKey": "short",
            "stdout": r#"config {"password":"first last","input_tokens":12} apiKey=short"#,
            "input_tokens": 12,
        });
        let protected = protect_json(&result, "full_encrypted", Some(&[1; 32]))?;
        let stored: Value = serde_json::from_str(protected.content_redacted.as_ref().unwrap())?;
        assert_eq!(stored["accessKey"], "[REDACTED:secret_json_field]");
        assert_eq!(stored["input_tokens"], 12);
        assert_eq!(
            stored["stdout"],
            r#"config {[REDACTED:secret_assignment],"input_tokens":12} [REDACTED:secret_assignment]"#
        );
        assert_eq!(protected.redaction_count, 3);
        assert_eq!(protected.content_hash, hash(&result.to_string()));
        assert_eq!(
            decrypt(protected.content_ciphertext.as_ref().unwrap(), &[1; 32])?,
            result.to_string()
        );
        Ok(())
    }

    #[test]
    fn prefilters_preserve_ordered_redactions() {
        for input in [
            "-----BEGIN PRIVATE KEY-----\nsecret=/home/example/a\n-----END PRIVATE KEY-----",
            "ſECRET=sample ACCEſS_KEY=sample Bearer abcdefghijklmnop",
            "eyJabc.def.ghi sk-ant-abcdefghijklmnopqrstuvwxyz123456",
            "REDIS://user:pass@host/db PASSWORD=sample",
            r#"\"apiKey\"\t:\n\"first last\""#,
            "access-key=sample privateKey=sample",
            r#"C:\Users\example\details "[REDACTED:path]" /Users/example/details"#,
            "αabcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890!",
        ] {
            assert_eq!(
                redact_text(input),
                apply_redactions(input, 0..PATTERNS.len(), &RULES, &ATOMS)
            );
        }
    }

    #[test]
    fn owned_json_preserves_canonical_fingerprint_and_key_collisions() -> Result<()> {
        let input = serde_json::json!({
            "/Users/example": "línea\n🦀",
            "[REDACTED:path]#0": [{"api-key": false, "input_tokens": 12}],
        });
        let original = input.to_string();
        let protected = protect_owned_json(input.clone(), "redacted_only", None)?;
        let data = protected.into_data();
        assert_eq!(data["content_hash"], hash(&original));
        assert_eq!(data["character_count"], original.chars().count());
        assert_eq!(data["line_count"], 1);
        assert_eq!(data["redaction_count"], 2);
        assert_eq!(
            serde_json::from_str::<Value>(data["content_redacted"].as_str().unwrap())?,
            serde_json::json!({
                "[REDACTED:path]#0": "línea\n🦀",
                "[REDACTED:path]#0_": [
                    {"api-key": "[REDACTED:secret_json_field]", "input_tokens": 12}
                ],
            })
        );
        let metadata = protect_owned_json(input, "metadata_only", None)?;
        assert_eq!(metadata.content_hash, hash(&original));
        assert_eq!(metadata.redaction_count, 2);
        assert!(metadata.content_redacted.is_none());
        Ok(())
    }
    #[test]
    fn encryption() {
        let c = encrypt("sensitive", &[1; 32]).unwrap();
        assert_eq!(decrypt(&c, &[1; 32]).unwrap(), "sensitive");
        assert!(decrypt(&c, &[2; 32]).is_err());
    }
    #[test]
    fn metadata() {
        assert!(
            protect("secret", "metadata_only", None)
                .unwrap()
                .content_redacted
                .is_none()
        );
    }
}
