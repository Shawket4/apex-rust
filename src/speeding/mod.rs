//! Speeding detection for Apex trucks (the owner's ask, 2026-12-11).
//!
//! The GPS stays where it is, in etit-proxy's SQLite store on this VPS. A
//! background scanner reads each truck-day, map-matches the moving points to
//! roads with the Valhalla instance the routing already uses, gives each road
//! a truck limit (city 40, highways 60-70, see [`limits`]) and records runs
//! above it as events. A second loop judges every truck's live position each
//! minute. Results, the road model and the rules live in schema `speeding`;
//! routes are under `/api/v1/speeding`, and apex-mcp reads the same tables.
//!
//! Configuration (all optional):
//!   SPEEDING_SCANNER          on | off (default on, when the GPS store exists)
//!   ETIT_DB_PATH              /opt/etit-proxy-rust/data/etit.db
//!   SPEEDING_VALHALLA_URL     http://127.0.0.1:8002
//!   SPEEDING_ROAD_NAMES       /opt/valhalla/current/apex-road-names.json
//!   SPEEDING_DUTY             0.25 — share of one core the scanner may use
//!   SPEEDING_SCAN_EVERY_SECS  600
//!   SPEEDING_PASS_BUDGET_SECS 300 — work per pass before fresh days again
//!   SPEEDING_LIVE_EVERY_SECS  60 (0 turns the live check off)
//!   SPEEDING_BACKFILL_FROM    2025-04-17 — the first GPS day
//!   SPEEDING_ALERT_EXCESS_KMH 30 — push an alert at this much over (0 = off)
//!   SPEEDING_ALERT_COOLDOWN_MINS 30 — per truck, between alerts
//!   SPEEDING_NTFY_TOPIC       ntfy topic for alerts (default NTFY_TOPIC)

pub mod alerts;
pub mod detect;
pub mod gps;
pub mod handlers;
pub mod limits;
pub mod live;
pub mod scan;
pub mod store;
pub mod valhalla;

use chrono::NaiveDate;
use sqlx::PgPool;

#[derive(Debug, Clone)]
pub struct SpeedingConfig {
    pub enabled: bool,
    pub etit_db_path: String,
    pub valhalla_url: String,
    pub road_names_path: Option<String>,
    pub duty: f64,
    pub scan_every_secs: u64,
    pub pass_budget_secs: u64,
    pub live_every_secs: u64,
    pub backfill_from: NaiveDate,
    pub alert_excess_kmh: i16,
    pub alert_cooldown_mins: i64,
    pub alert_topic: String,
}

fn env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn num<T: std::str::FromStr>(key: &str, default: T) -> T {
    env(key).and_then(|v| v.parse().ok()).unwrap_or(default)
}

impl SpeedingConfig {
    pub fn from_env() -> Self {
        Self {
            enabled: env("SPEEDING_SCANNER").is_none_or(|v| v != "off" && v != "false" && v != "0"),
            etit_db_path: env("ETIT_DB_PATH")
                .unwrap_or_else(|| "/opt/etit-proxy-rust/data/etit.db".into()),
            valhalla_url: env("SPEEDING_VALHALLA_URL")
                .or_else(|| env("VALHALLA_URL"))
                .unwrap_or_else(|| "http://127.0.0.1:8002".into()),
            road_names_path: Some(
                env("SPEEDING_ROAD_NAMES")
                    .unwrap_or_else(|| "/opt/valhalla/current/apex-road-names.json".into()),
            ),
            duty: num("SPEEDING_DUTY", 0.25f64).clamp(0.02, 1.0),
            scan_every_secs: num("SPEEDING_SCAN_EVERY_SECS", 600u64).max(30),
            pass_budget_secs: num("SPEEDING_PASS_BUDGET_SECS", 300u64).max(10),
            live_every_secs: num("SPEEDING_LIVE_EVERY_SECS", 60u64),
            backfill_from: env("SPEEDING_BACKFILL_FROM")
                .and_then(|v| NaiveDate::parse_from_str(&v, "%Y-%m-%d").ok())
                .unwrap_or_else(|| NaiveDate::from_ymd_opt(2025, 4, 17).expect("date")),
            alert_excess_kmh: num("SPEEDING_ALERT_EXCESS_KMH", 30i16).clamp(0, 100),
            alert_cooldown_mins: num("SPEEDING_ALERT_COOLDOWN_MINS", 30i64).clamp(1, 24 * 60),
            alert_topic: env("SPEEDING_NTFY_TOPIC")
                .unwrap_or_else(|| crate::config::CONFIG.ntfy_topic.clone()),
        }
    }
}

/// Start the scanner and the live check beside the HTTP server. Does
/// nothing when turned off or when this machine has no GPS store.
pub fn spawn(pool: PgPool) {
    let cfg = SpeedingConfig::from_env();
    if !cfg.enabled {
        log::info!("speeding scanner off (SPEEDING_SCANNER)");
        return;
    }
    if !gps::GpsStore::new(cfg.etit_db_path.clone()).exists() {
        log::warn!("speeding scanner off: no GPS store at {}", cfg.etit_db_path);
        return;
    }
    let live_every = cfg.live_every_secs;
    if live_every > 0 {
        let s = scan::Scanner::new(pool.clone(), cfg.clone());
        tokio::spawn(live::run(
            s,
            std::time::Duration::from_secs(live_every.max(15)),
        ));
    }
    tokio::spawn(scan::Scanner::new(pool, cfg).run());
}
