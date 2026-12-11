//! Every truck now: its latest position against the road it is on.
//!
//! etit-proxy refreshes each vehicle's position and speed every minute
//! (Tier B). Each tick this keeps the last few positions per truck, matches
//! that short trail to the road (one small Valhalla call per moving truck)
//! and writes `speeding.live`. The day scan stays the record: this is the
//! "who is speeding right now" view, minutes behind the road, not 30.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use chrono::Utc;

use super::alerts::{send, AlertRule, Alerts};
use super::detect::MOVING_KMH;
use super::gps::Point;
use super::limits::Rules;
use super::scan::Scanner;
use super::store::{self, LiveRow};

/// Positions kept per truck, and how old the oldest may be.
const TRAIL: usize = 6;
const TRAIL_SECS: i64 = 10 * 60;
/// A position older than this is not "now".
const FRESH_SECS: i64 = 5 * 60;

fn push(trail: &mut VecDeque<Point>, p: Point) {
    if trail.back().is_some_and(|b| b.t >= p.t) {
        return;
    }
    trail.push_back(p);
    while trail.len() > TRAIL || trail.front().is_some_and(|f| p.t - f.t > TRAIL_SECS) {
        trail.pop_front();
    }
}

/// One live check; returns how many trucks are over the limit.
pub async fn tick(
    s: &Scanner,
    rules: &Rules,
    trails: &mut HashMap<String, VecDeque<Point>>,
) -> anyhow::Result<usize> {
    Ok(check(s, rules, trails)
        .await?
        .iter()
        .filter(|r| r.over)
        .count())
}

/// One live check: every truck's row, as saved to `speeding.live`.
pub async fn check(
    s: &Scanner,
    rules: &Rules,
    trails: &mut HashMap<String, VecDeque<Point>>,
) -> anyhow::Result<Vec<LiveRow>> {
    let g = s.gps.clone();
    let vehicles = tokio::task::spawn_blocking(move || g.vehicles()).await??;
    let cars = store::cars(&s.pool).await?;
    let now = Utc::now().timestamp();
    let mut rows = Vec::with_capacity(vehicles.len());
    for v in &vehicles {
        let car = store::car_for(&cars, &v.id, &v.plate);
        let mut row = LiveRow {
            vehicle_id: v.id.clone(),
            plate: car
                .map(|c| c.plate.clone())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| v.plate.clone()),
            car_id: car.map(|c| c.id),
            position_at: v.position_at,
            lat: v.lat,
            lng: v.lng,
            speed: v.speed.round() as i16,
            limit_kmh: None,
            excess: None,
            over: false,
            way_id: None,
            road_name: None,
            category: None,
            status: String::new(),
        };
        let (Some(lat), Some(lng), Some(at)) = (v.lat, v.lng, v.position_at) else {
            row.status = "no position".into();
            rows.push(row);
            continue;
        };
        let t = at.timestamp();
        let trail = trails.entry(v.id.clone()).or_default();
        push(
            trail,
            Point {
                t,
                lat,
                lng,
                speed: v.speed,
            },
        );
        if now - t > FRESH_SECS {
            row.status = format!("no fresh position ({} min old)", (now - t) / 60);
            rows.push(row);
            continue;
        }
        if v.speed < MOVING_KMH {
            row.status = "stopped".into();
            rows.push(row);
            continue;
        }
        let pts: Vec<Point> = trail.iter().copied().collect();
        if pts.len() < 2 {
            row.status = "moving (road known from the next position)".into();
            rows.push(row);
            continue;
        }
        let (m, _) = s.valhalla.match_track(&pts).await?;
        let all: Vec<usize> = (0..pts.len()).collect();
        let m = super::scan::settle(&pts, &m, &all, rules);
        match m.last().and_then(|x| x.as_ref()) {
            Some(mm) if mm.distance_m <= f32::from(rules.settings.max_match_metres) => {
                let l = rules.limit_for(&mm.edge);
                let excess = v.speed - f32::from(l.kmh);
                row.limit_kmh = Some(l.kmh as i16);
                row.excess = Some(excess.round() as i16);
                row.over = excess >= f32::from(rules.settings.grace_kmh)
                    && v.speed <= f32::from(rules.settings.max_plausible_kmh);
                row.way_id = Some(mm.edge.way_id);
                row.road_name = mm.edge.name();
                row.category = Some(l.category.key().to_string());
                row.status = if row.over {
                    "over the limit".into()
                } else {
                    "moving".into()
                };
            }
            _ => row.status = "moving (not matched to a road)".into(),
        }
        rows.push(row);
    }
    store::save_live(&s.pool, &rows).await?;
    Ok(rows)
}

pub async fn run(s: Scanner, every: Duration) {
    log::info!("speeding live check every {}s", every.as_secs());
    let mut trails: HashMap<String, VecDeque<Point>> = HashMap::new();
    let mut rules: Option<(Rules, std::time::Instant)> = None;
    let mut alerts = Alerts::default();
    let rule = AlertRule {
        min_excess: s.cfg.alert_excess_kmh,
        cooldown_secs: s.cfg.alert_cooldown_mins * 60,
    };
    if rule.min_excess > 0 && !s.cfg.alert_topic.is_empty() {
        log::info!(
            "speeding alerts at {} km/h over, {} min apart per truck",
            rule.min_excess,
            s.cfg.alert_cooldown_mins
        );
    } else {
        log::info!("speeding alerts off (no ntfy topic, or SPEEDING_ALERT_EXCESS_KMH=0)");
    }
    tokio::time::sleep(Duration::from_secs(15)).await;
    loop {
        // Re-read the rules when a change bumped their version, and every
        // ten minutes in any case.
        let moved = match (&rules, store::rules_version(&s.pool).await) {
            (Some((r, _)), Ok(v)) => v != r.version,
            _ => false,
        };
        if moved
            || rules
                .as_ref()
                .is_none_or(|(_, at)| at.elapsed() > Duration::from_secs(600))
        {
            match store::load_rules(&s.pool).await {
                Ok(r) => rules = Some((r, std::time::Instant::now())),
                Err(e) => log::warn!("speeding live: rules: {e:#}"),
            }
        }
        if let Some((r, _)) = &rules {
            match check(&s, r, &mut trails).await {
                Ok(rows) if !s.cfg.alert_topic.is_empty() => {
                    for row in alerts.due(rule, &rows, Utc::now().timestamp()) {
                        send(&s.pool, &s.cfg.alert_topic, row);
                    }
                }
                Ok(_) => {}
                Err(e) => log::warn!("speeding live: {e:#}"),
            }
        }
        tokio::time::sleep(every).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trails_keep_recent_distinct_positions() {
        let mut t = VecDeque::new();
        for i in 0..10 {
            push(
                &mut t,
                Point {
                    t: 1_000 + 60 * i,
                    lat: 30.0,
                    lng: 31.0,
                    speed: 50.0,
                },
            );
        }
        push(
            &mut t,
            Point {
                t: 1_000,
                lat: 30.0,
                lng: 31.0,
                speed: 50.0,
            },
        );
        assert_eq!(t.len(), TRAIL);
        assert_eq!(t.back().unwrap().t, 1_540);
        push(
            &mut t,
            Point {
                t: 1_540 + TRAIL_SECS + 1,
                lat: 30.0,
                lng: 31.0,
                speed: 50.0,
            },
        );
        assert_eq!(t.len(), 1, "a long silence restarts the trail");
    }
}
