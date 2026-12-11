//! Read-only access to etit-proxy's SQLite GPS store.
//!
//! The store is etit-proxy's: this module never writes to it and keeps its
//! reads small. A truck-day is one row (`history_days`, the points as JSON),
//! read one at a time. The row listing goes through indexes only, because a
//! table scan would walk every row's JSON overflow pages (the file is most
//! of a gigabyte on a small VPS).
//!
//! Every call is blocking; callers run them on `spawn_blocking`.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct GpsStore {
    path: String,
}

/// A tracked vehicle and its last live position (etit-proxy's Tier B keeps
/// these current every minute).
#[derive(Debug, Clone)]
pub struct Vehicle {
    pub id: String,
    pub plate: String,
    pub speed: f32,
    pub lat: Option<f64>,
    pub lng: Option<f64>,
    pub position_at: Option<DateTime<Utc>>,
    pub status: String,
}

/// One truck-day row, without its points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayKey {
    pub vehicle_id: String,
    pub day: String,
    pub fetched_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub t: i64,
    pub lat: f64,
    pub lng: f64,
    pub speed: f32,
}

#[derive(Deserialize)]
struct RawPoint {
    lat: f64,
    lng: f64,
    timestamp: Option<DateTime<Utc>>,
    #[serde(default)]
    speed: f64,
}

/// Points sorted by time, one per timestamp, with impossible positions
/// dropped. Unparseable JSON is an empty day, not an error: etit-proxy wrote
/// it and a bad row must not stop the scanner.
pub fn parse_points(raw: &str) -> Vec<Point> {
    let rows: Vec<RawPoint> = serde_json::from_str(raw).unwrap_or_default();
    let mut pts: Vec<Point> = rows
        .into_iter()
        .filter_map(|r| {
            let t = r.timestamp?.timestamp();
            let ok = r.lat.is_finite()
                && r.lng.is_finite()
                && r.lat.abs() > 0.1
                && r.lng.abs() > 0.1
                && r.lat.abs() <= 90.0
                && r.lng.abs() <= 180.0;
            ok.then_some(Point {
                t,
                lat: r.lat,
                lng: r.lng,
                speed: r.speed.max(0.0) as f32,
            })
        })
        .collect();
    pts.sort_by_key(|p| p.t);
    // A repeated timestamp keeps its last report (the tracker's correction).
    let mut out: Vec<Point> = Vec::with_capacity(pts.len());
    for p in pts {
        match out.last_mut() {
            Some(last) if last.t == p.t => *last = p,
            _ => out.push(p),
        }
    }
    out
}

impl GpsStore {
    pub fn new(path: impl Into<String>) -> Self {
        Self { path: path.into() }
    }

    pub fn exists(&self) -> bool {
        std::path::Path::new(&self.path).exists()
    }

    fn conn(&self) -> Result<Connection> {
        let c = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening {}", self.path))?;
        c.busy_timeout(std::time::Duration::from_secs(5))?;
        c.pragma_update(None, "query_only", true)?;
        // A small page cache: each read is one row.
        c.pragma_update(None, "cache_size", -2_000)?;
        Ok(c)
    }

    pub fn vehicles(&self) -> Result<Vec<Vehicle>> {
        let c = self.conn()?;
        let cols = columns(&c, "vehicles")?;
        let has_pos = cols.iter().any(|x| x == "lat") && cols.iter().any(|x| x == "lng");
        let sql = if has_pos {
            "SELECT id, plate, speed, lat, lng, last_location_at, status_label FROM vehicles"
        } else {
            "SELECT id, plate, speed, NULL, NULL, last_location_at, status_label FROM vehicles"
        };
        let mut st = c.prepare(sql)?;
        let rows = st.query_map([], |r| {
            let at: Option<String> = r.get(5)?;
            Ok(Vehicle {
                id: r.get(0)?,
                plate: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                speed: r.get::<_, Option<f64>>(2)?.unwrap_or(0.0).max(0.0) as f32,
                lat: r.get(3)?,
                lng: r.get(4)?,
                position_at: at
                    .and_then(|x| DateTime::parse_from_rfc3339(&x).ok())
                    .map(|d| d.with_timezone(&Utc)),
                status: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Every (vehicle, day) from `from_day` on. Index-only: the primary key
    /// index carries both columns.
    pub fn day_keys(&self, from_day: &str) -> Result<Vec<(String, String)>> {
        let c = self.conn()?;
        let mut st =
            c.prepare("SELECT vehicle_id, day_local FROM history_days WHERE day_local >= ?1")?;
        let rows = st.query_map([from_day], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Rows written after `watermark` (an RFC 3339 UTC string, as etit-proxy
    /// writes `fetched_at`), through the `fetched_at` index.
    pub fn changed_since(&self, watermark: &str) -> Result<Vec<DayKey>> {
        let c = self.conn()?;
        let mut st = c.prepare(
            "SELECT vehicle_id, day_local, fetched_at FROM history_days WHERE fetched_at > ?1 ORDER BY fetched_at",
        )?;
        let rows = st.query_map([watermark], |r| {
            Ok(DayKey {
                vehicle_id: r.get(0)?,
                day: r.get(1)?,
                fetched_at: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// The newest row write, read from the `fetched_at` index alone.
    pub fn latest_write(&self) -> Result<Option<String>> {
        let c = self.conn()?;
        Ok(c.query_row("SELECT max(fetched_at) FROM history_days", [], |r| r.get(0))?)
    }

    /// One truck-day's points and the row's `fetched_at`.
    pub fn day(&self, vehicle_id: &str, day: &str) -> Result<Option<(String, Vec<Point>)>> {
        let c = self.conn()?;
        let row: Option<(String, String)> = c
            .query_row(
                "SELECT fetched_at, points_json FROM history_days WHERE vehicle_id = ?1 AND day_local = ?2",
                [vehicle_id, day],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(f, raw)| (f, parse_points(&raw))))
    }
}

fn columns(c: &Connection, table: &str) -> Result<Vec<String>> {
    let mut st = c.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = st.query_map([], |r| r.get::<_, String>(1))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_parse_sort_and_dedupe() {
        let raw = r#"[
            {"lat":30.1,"lng":31.2,"timestamp":"2026-12-09T10:00:20Z","speed":50,"speedLimit":60},
            {"lat":30.0,"lng":31.1,"timestamp":"2026-12-09T10:00:00Z","speed":40,"speedLimit":60},
            {"lat":30.05,"lng":31.15,"timestamp":"2026-12-09T10:00:00Z","speed":41,"speedLimit":60},
            {"lat":0,"lng":0,"timestamp":"2026-12-09T10:00:40Z","speed":0,"speedLimit":60},
            {"lat":30.2,"lng":31.3,"timestamp":null,"speed":10,"speedLimit":60}
        ]"#;
        let p = parse_points(raw);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].speed, 41.0);
        assert_eq!(p[1].t - p[0].t, 20);
        assert!(parse_points("not json").is_empty());
    }
}
