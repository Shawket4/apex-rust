//! A phone alert when a truck is well over its limit right now.
//!
//! Fed by the live check (once a minute). A truck is announced when two
//! positions in a row are at least `SPEEDING_ALERT_EXCESS_KMH` over its
//! road's truck limit (one reading can be a GPS jump), then not again for
//! `SPEEDING_ALERT_COOLDOWN_MINS`. Sent through ntfy to
//! `SPEEDING_NTFY_TOPIC`, or else to the bank messages' `NTFY_TOPIC`.
//!
//! Who was announced is remembered in this process only: a restart can
//! repeat the alert for a truck that is still over.

use std::collections::HashMap;

use sqlx::PgPool;

use super::scan::cairo_today;
use super::store::LiveRow;

#[derive(Debug, Clone, Copy)]
pub struct AlertRule {
    /// km/h over the limit; 0 turns alerts off.
    pub min_excess: i16,
    pub cooldown_secs: i64,
}

#[derive(Debug, Default)]
struct Seen {
    last_position: i64,
    hits: u8,
    last_alert: Option<i64>,
}

#[derive(Debug, Default)]
pub struct Alerts {
    seen: HashMap<String, Seen>,
}

impl Alerts {
    /// The trucks to announce now, from one live check's rows.
    pub fn due<'a>(&mut self, rule: AlertRule, rows: &'a [LiveRow], now: i64) -> Vec<&'a LiveRow> {
        let mut out = Vec::new();
        if rule.min_excess <= 0 {
            return out;
        }
        for r in rows {
            let s = self.seen.entry(r.vehicle_id.clone()).or_default();
            let hot = r.over && r.excess.is_some_and(|e| e >= rule.min_excess);
            let Some(t) = r.position_at.map(|p| p.timestamp()) else {
                s.hits = 0;
                continue;
            };
            if !hot {
                s.hits = 0;
                s.last_position = t;
                continue;
            }
            // The same reading as the last check is no new evidence.
            if t <= s.last_position {
                continue;
            }
            s.last_position = t;
            s.hits = s.hits.saturating_add(1);
            if s.hits >= 2 && s.last_alert.is_none_or(|a| now - a >= rule.cooldown_secs) {
                s.last_alert = Some(now);
                out.push(r);
            }
        }
        out
    }
}

/// The notification for one truck: title, body, map link.
pub fn message(r: &LiveRow, driver: Option<&str>) -> (String, String, Option<String>) {
    let speed = r.speed;
    let limit = r.limit_kmh.unwrap_or_default();
    let excess = r.excess.unwrap_or_default();
    let title = format!("{}: {speed} km/h, limit {limit}", r.plate);
    let category = match r.category.as_deref() {
        Some("city") => "city road",
        Some("city_highway") => "city motorway",
        Some("highway") => "highway",
        Some("road") => "rural road",
        Some("minor") => "minor road",
        _ => "road",
    };
    let body = format!(
        "{} km/h over the truck limit on {} ({category}).\nDriver today: {}",
        excess,
        r.road_name.as_deref().unwrap_or("an unnamed road"),
        driver.unwrap_or("not known"),
    );
    let map = r
        .lat
        .zip(r.lng)
        .map(|(lat, lng)| format!("https://www.google.com/maps?q={lat:.5},{lng:.5}"));
    (title, body, map)
}

/// Announce one truck, off the live check's path. A failed send is logged
/// and dropped: the event is recorded by the day scan either way.
pub fn send(pool: &PgPool, topic: &str, r: &LiveRow) {
    let (pool, topic, r) = (pool.clone(), topic.to_string(), r.clone());
    tokio::spawn(async move {
        let driver: Option<String> = match r.car_id {
            Some(car) => sqlx::query_scalar(
                "SELECT driver_name FROM speeding.driver_on($1, $2) WHERE driver_name IS NOT NULL",
            )
            .bind(car)
            .bind(cairo_today())
            .fetch_optional(&pool)
            .await
            .unwrap_or_else(|e| {
                log::warn!("speeding alert: driver: {e}");
                None
            }),
            None => None,
        };
        let (title, body, map) = message(&r, driver.as_deref());
        log::info!("speeding alert: {title}");
        let severe = r.excess.unwrap_or_default() >= 40;
        crate::ops::notify::push(
            &topic,
            &title,
            &body,
            if severe {
                &["rotating_light", "truck"]
            } else {
                &["truck"]
            },
            if severe { 5 } else { 4 },
            map.as_deref(),
            "Map",
        )
        .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn row(t: i64, excess: i16) -> LiveRow {
        LiveRow {
            vehicle_id: "v1".into(),
            plate: "ف ل ص 8351".into(),
            car_id: Some(7),
            position_at: Some(Utc.timestamp_opt(t, 0).unwrap()),
            lat: Some(30.123456),
            lng: Some(31.5),
            speed: 70 + excess,
            limit_kmh: Some(70),
            excess: Some(excess),
            over: excess >= 5,
            way_id: Some(1),
            road_name: Some("طريق السويس".into()),
            category: Some("highway".into()),
            status: String::new(),
        }
    }

    const RULE: AlertRule = AlertRule {
        min_excess: 30,
        cooldown_secs: 1800,
    };

    #[test]
    fn two_readings_in_a_row_then_quiet_for_the_cooldown() {
        let mut a = Alerts::default();
        assert!(a.due(RULE, &[row(1_000, 35)], 1_000).is_empty());
        // The same reading again is not a second one.
        assert!(a.due(RULE, &[row(1_000, 35)], 1_060).is_empty());
        assert_eq!(a.due(RULE, &[row(1_060, 40)], 1_060).len(), 1);
        assert!(a.due(RULE, &[row(1_120, 45)], 1_120).is_empty());
        // Still over after the cooldown: announced again.
        assert_eq!(a.due(RULE, &[row(2_900, 45)], 2_900).len(), 1);
    }

    #[test]
    fn a_reading_below_the_bar_starts_the_count_again() {
        let mut a = Alerts::default();
        assert!(a.due(RULE, &[row(1_000, 35)], 1_000).is_empty());
        assert!(a.due(RULE, &[row(1_060, 20)], 1_060).is_empty());
        assert!(a.due(RULE, &[row(1_120, 35)], 1_120).is_empty());
        assert_eq!(a.due(RULE, &[row(1_180, 35)], 1_180).len(), 1);
    }

    #[test]
    fn zero_turns_alerts_off() {
        let mut a = Alerts::default();
        let off = AlertRule {
            min_excess: 0,
            ..RULE
        };
        for t in 0..5 {
            assert!(a
                .due(off, &[row(1_000 + 60 * t, 60)], 1_000 + 60 * t)
                .is_empty());
        }
    }

    #[test]
    fn the_message_names_the_truck_road_and_map() {
        let (title, body, map) = message(&row(1_000, 42), Some("ايمن سمير"));
        assert_eq!(title, "ف ل ص 8351: 112 km/h, limit 70");
        assert!(body.starts_with("42 km/h over the truck limit on طريق السويس (highway)."));
        assert!(body.ends_with("Driver today: ايمن سمير"));
        assert_eq!(
            map.unwrap(),
            "https://www.google.com/maps?q=30.12346,31.50000"
        );
    }
}
