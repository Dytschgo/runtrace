//! Settings loader: `Config::from_toml` (what `Config::load_from` runs on a file's text) on generated TOML, then the
//! settings a loaded config feeds straight into the service: retention cutoffs, peer names and the sync address.
//! A config that loads must also survive being written back out and loaded again.
use crate::generate::{self, pick};
use crate::harness::{Component, Outcome};
use rand::{Rng, rngs::StdRng};
use std::path::Path;
use t3ui_core::config::{Config, default_config, valid_peer_name};

const HOME: &str = "Z:/runtrace-soak-synthetic-home";

/// Every key the loader knows, by table, so mutations mostly land on fields it reads.
const FIELDS: &[(&str, &[&str])] = &[
    ("server", &["host", "port", "allowed_hosts"]),
    ("dashboard", &["timezone", "assets_path"]),
    (
        "storage",
        &[
            "duckdb_path",
            "archive_path",
            "hot_retention_days",
            "content_retention_days",
            "zstd_level",
            "memory_limit_mb",
            "purge_ledger_path",
        ],
    ),
    ("capture", &["default_policy", "store_stream_chunks"]),
    (
        "source",
        &[
            "instance_id",
            "display_name",
            "sqlite_path",
            "poll_seconds",
            "collect_on_serve",
            "justrunit_sqlite_path",
        ],
    ),
    (
        "source.background",
        &[
            "enabled",
            "idle_seconds",
            "max_cpu_percent",
            "min_available_memory_mb",
        ],
    ),
    ("update", &["check", "repo", "api"]),
    ("quota", &["checks", "notifications"]),
    ("sync", &["share", "listen", "token", "peers"]),
];

pub struct Settings;

fn seeds() -> Vec<String> {
    let base = default_config(Path::new(HOME));
    vec![
        base.clone(),
        format!(
            "{base}\n[sync]\nshare = true\nlisten = \"127.0.0.1:4311\"\ntoken = \"{}\"\n\n[[sync.peers]]\nname = \"desk-2\"\nurl = \"http://192.0.2.10:4311\"\ntoken = \"{}\"\n",
            "s".repeat(40),
            "t".repeat(40)
        ),
        format!("{base}\n[quota]\nchecks = false\n"),
        "[server]\nhost='::1'\nport=1\n[dashboard]\n[storage]\nduckdb_path='Z:/x/a.duckdb'\narchive_path='Z:/x/arch'\nhot_retention_days=1\ncontent_retention_days=0\nzstd_level=1\n[capture]\ndefault_policy='metadata_only'\nstore_stream_chunks=true\n[source]\ninstance_id='local'\ndisplay_name='x'\nsqlite_path='Z:/x/s.sqlite'\npoll_seconds=5\n".into(),
    ]
}

fn toml_value(rng: &mut StdRng) -> toml::Value {
    use toml::Value as T;
    match rng.gen_range(0..12) {
        0 => T::Integer(*pick(
            rng,
            &[
                i64::MAX,
                i64::MIN,
                0,
                -1,
                1,
                4,
                5,
                63,
                64,
                100,
                101,
                3600,
                3601,
                8192,
                8193,
                65535,
                65536,
            ],
        )),
        1 => T::Integer(rng.gen_range(-1_000_000_000_000..1_000_000_000_000)),
        2 => T::Integer(rng.gen_range(-100..100_000)),
        3 => T::Float(*pick(rng, &[f64::NAN, f64::INFINITY, -0.0, 1.5, 1e300])),
        4 => T::Boolean(rng.gen_bool(0.5)),
        5..=7 => T::String(generate::string(rng)),
        8 => T::String(
            pick(
                rng,
                &[
                    "127.0.0.1",
                    "::1",
                    "0.0.0.0",
                    "localhost",
                    "127.0.0.1:4311",
                    "[::1]:0",
                    "redacted_only",
                    "full_encrypted",
                    "metadata_only",
                    "disabled",
                    "http://x",
                    "https://",
                    "desk-1",
                    "-bad",
                    "UPPER",
                ],
            )
            .to_string(),
        ),
        9 => T::Array(
            (0..rng.gen_range(0..4))
                .map(|_| T::String(generate::string(rng)))
                .collect(),
        ),
        10 => {
            let mut t = toml::Table::new();
            for _ in 0..rng.gen_range(0..3) {
                t.insert(generate::string(rng), T::Integer(rng.gen_range(-5..5)));
            }
            T::Table(t)
        }
        _ => T::Datetime("1979-05-27T07:32:00Z".parse().unwrap()),
    }
}

fn table_mut<'a>(root: &'a mut toml::Table, path: &str) -> &'a mut toml::Table {
    let mut t = root;
    for part in path.split('.') {
        let entry = t
            .entry(part.to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if !entry.is_table() {
            *entry = toml::Value::Table(toml::Table::new());
        }
        t = entry.as_table_mut().unwrap();
    }
    t
}

fn mutate_structured(rng: &mut StdRng, text: &str) -> Option<String> {
    let mut root: toml::Table = toml::from_str(text).ok()?;
    for _ in 0..rng.gen_range(1..5) {
        let (table, keys) = *pick(rng, FIELDS);
        match rng.gen_range(0..10) {
            0 => {
                table_mut(&mut root, table).remove(*pick(rng, keys));
            }
            1 => {
                root.remove(table.split('.').next().unwrap());
            }
            2 => {
                let k = generate::string(rng);
                table_mut(&mut root, table).insert(k, toml_value(rng));
            }
            3 => {
                // A peer list with generated names, URLs and tokens, including duplicates and the instance's own name.
                let peers = (0..rng.gen_range(0..4))
                    .map(|_| {
                        let mut p = toml::Table::new();
                        p.insert(
                            "name".into(),
                            toml::Value::String(
                                pick(
                                    rng,
                                    &["desk-2", "local", "desk-2", "-x", "", "a-b-c", "ÜBER"],
                                )
                                .to_string(),
                            ),
                        );
                        p.insert(
                            "url".into(),
                            toml::Value::String(
                                pick(rng, &["http://192.0.2.1:4311", "https://x", "ftp://x", ""])
                                    .to_string(),
                            ),
                        );
                        p.insert("token".into(), toml::Value::String(generate::string(rng)));
                        if rng.gen_bool(0.2) {
                            p.remove(*pick(rng, &["name", "url", "token"]));
                        }
                        toml::Value::Table(p)
                    })
                    .collect();
                table_mut(&mut root, "sync").insert("peers".into(), toml::Value::Array(peers));
            }
            _ => {
                table_mut(&mut root, table).insert(pick(rng, keys).to_string(), toml_value(rng));
            }
        }
    }
    toml::to_string(&root).ok()
}

impl Component for Settings {
    fn name(&self) -> &'static str {
        "config"
    }
    fn extension(&self) -> &'static str {
        "toml"
    }
    fn mode(&self, input: &[u8]) -> &'static str {
        if input.starts_with(b"# mode:text") {
            "text"
        } else {
            "structured"
        }
    }
    fn generate(&mut self, rng: &mut StdRng) -> Vec<u8> {
        let seeds = seeds();
        let mut text = pick(rng, &seeds).clone();
        let structured = rng.gen_bool(0.7);
        if structured {
            if let Some(t) = mutate_structured(rng, &text) {
                text = t;
            }
            format!("# mode:structured\n{text}").into_bytes()
        } else {
            let mut bytes = text.into_bytes();
            for _ in 0..rng.gen_range(1..8) {
                generate::mutate_bytes(rng, &mut bytes);
            }
            if rng.gen_bool(0.05) {
                bytes.extend(
                    generate::deep(rng.gen_range(10..5000), true)
                        .replace('[', "x=[")
                        .into_bytes(),
                );
            }
            let mut out = b"# mode:text\n".to_vec();
            out.extend(bytes);
            out
        }
    }
    fn execute(&mut self, input: &[u8]) -> Outcome {
        let Ok(text) = std::str::from_utf8(input) else {
            // A settings file is read as UTF-8 text, so a file that is not is refused before the parser sees it.
            return Outcome::Rejected;
        };
        let path = Path::new("Z:/runtrace-soak-synthetic-home/config.toml");
        let c = match Config::from_toml(text, path) {
            Ok(c) => c,
            Err(_) => return Outcome::Rejected,
        };
        // What the service computes from a loaded config before it touches any file.
        let _ = t3ui_core::storage::retention_cutoff(c.storage.content_retention_days);
        let _ = t3ui_core::storage::retention_cutoff(c.storage.hot_retention_days);
        for peer in &c.sync.peers {
            if !valid_peer_name(&peer.name) {
                return Outcome::Violation("a loaded config holds an invalid peer name".into());
            }
        }
        if c.sync.share && c.sync.listen.parse::<std::net::SocketAddr>().is_err() {
            return Outcome::Violation("a loaded sharing config has no listen address".into());
        }
        // A loaded config written back out must load again, as `runtrace` rewrites settings it changes.
        let Ok(written) = toml::to_string(&c) else {
            return Outcome::Violation("a loaded config cannot be written back as TOML".into());
        };
        match Config::from_toml(&written, path) {
            Ok(_) => Outcome::Accepted,
            Err(e) => Outcome::Violation(format!(
                "a loaded config, written back, no longer loads: {}",
                e.to_string().split(':').next_back().unwrap_or("").trim()
            )),
        }
    }
}
