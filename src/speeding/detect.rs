//! Turning one truck-day of judged GPS points into speeding events and
//! day totals. Pure: no I/O, so every rule here is under unit test.
//!
//! A point is *over* when the tracker's own speed is at least its road's
//! limit plus the grace. Over-limit points no more than `merge_gap_secs`
//! apart form one run, and a run is an event when it has two or more points
//! spanning at least `min_event_secs` (a single fast point is a GPS spike as
//! often as it is driving). Points with no judged road (unmatched, or matched
//! too far away) neither start nor end a run.

use serde::Serialize;

use super::limits::{Category, LimitSource, Settings};

/// Gaps longer than this are the tracker being off, not driving: no time or
/// distance is counted across them.
pub const MAX_STEP_SECS: i64 = 180;

/// Slower than this is standing still.
pub const MOVING_KMH: f32 = 5.0;

/// One GPS point with the limit of the road it was matched to.
#[derive(Debug, Clone)]
pub struct Judged {
    pub t: i64,
    pub lat: f64,
    pub lng: f64,
    pub speed: f32,
    /// `None` when the point was not matched to a road close enough.
    pub road: Option<RoadAt>,
}

#[derive(Debug, Clone)]
pub struct RoadAt {
    pub way_id: i64,
    pub name: Option<String>,
    pub road_class: String,
    pub limit_kmh: u16,
    pub source: LimitSource,
    pub category: Category,
    pub urban: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Minor,
    Moderate,
    Severe,
}

impl Severity {
    pub fn key(self) -> &'static str {
        match self {
            Severity::Minor => "minor",
            Severity::Moderate => "moderate",
            Severity::Severe => "severe",
        }
    }

    pub fn of(excess: f32, s: &Settings) -> Self {
        if excess >= f32::from(s.severe_from_kmh) {
            Severity::Severe
        } else if excess >= f32::from(s.moderate_from_kmh) {
            Severity::Moderate
        } else {
            Severity::Minor
        }
    }
}

#[derive(Debug, Clone)]
pub struct Event {
    pub started_at: i64,
    pub ended_at: i64,
    pub points: usize,
    pub distance_km: f64,
    pub max_speed: f32,
    pub avg_speed: f32,
    /// At the peak (the point furthest over its limit).
    pub peak: Judged,
    pub limit_kmh: u16,
    pub max_excess: f32,
    pub severity: Severity,
}

impl Event {
    pub fn duration_secs(&self) -> i64 {
        self.ended_at - self.started_at
    }
}

#[derive(Debug, Clone, Default)]
pub struct DayTotals {
    pub points: usize,
    pub moving_points: usize,
    pub judged_points: usize,
    pub unmatched_points: usize,
    pub moving_secs: i64,
    pub over_secs: f64,
    pub moving_km: f64,
    pub over_km: f64,
    pub max_speed: f32,
    pub max_excess: f32,
}

/// Great-circle distance in km.
pub fn hav(lat1: f64, lng1: f64, lat2: f64, lng2: f64) -> f64 {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dp = (lat2 - lat1).to_radians();
    let dl = (lng2 - lng1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * 6371.0 * a.sqrt().asin()
}

fn excess(p: &Judged, s: &Settings) -> Option<f32> {
    let r = p.road.as_ref()?;
    if p.speed > f32::from(s.max_plausible_kmh) {
        return None;
    }
    Some(p.speed - f32::from(r.limit_kmh))
}

fn is_over(p: &Judged, s: &Settings) -> bool {
    excess(p, s).is_some_and(|x| x >= f32::from(s.grace_kmh))
}

/// Events and totals for one truck-day. `pts` must be sorted by time with
/// no repeated timestamps.
pub fn detect(pts: &[Judged], s: &Settings) -> (Vec<Event>, DayTotals) {
    let mut tot = DayTotals {
        points: pts.len(),
        ..DayTotals::default()
    };
    for p in pts {
        if p.speed >= MOVING_KMH {
            tot.moving_points += 1;
            if p.road.is_some() {
                tot.judged_points += 1;
            } else {
                tot.unmatched_points += 1;
            }
        }
        if p.speed <= f32::from(s.max_plausible_kmh) {
            tot.max_speed = tot.max_speed.max(p.speed);
        }
        if let Some(x) = excess(p, s) {
            tot.max_excess = tot.max_excess.max(x);
        }
    }
    for w in pts.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        let dt = b.t - a.t;
        if dt <= 0 || dt > MAX_STEP_SECS {
            continue;
        }
        let d = hav(a.lat, a.lng, b.lat, b.lng);
        if a.speed >= MOVING_KMH || b.speed >= MOVING_KMH {
            tot.moving_secs += dt;
            tot.moving_km += d;
        }
        let share = match (is_over(a, s), is_over(b, s)) {
            (true, true) => 1.0,
            (true, false) | (false, true) => 0.5,
            _ => 0.0,
        };
        tot.over_secs += share * dt as f64;
        tot.over_km += share * d;
    }

    // Runs of over-limit points, by index.
    let over: Vec<usize> = (0..pts.len()).filter(|&i| is_over(&pts[i], s)).collect();
    let mut runs: Vec<(usize, usize, usize)> = Vec::new(); // (first, last, over points)
    for &i in &over {
        match runs.last_mut() {
            Some((_, last, n)) if pts[i].t - pts[*last].t <= i64::from(s.merge_gap_secs) => {
                *last = i;
                *n += 1;
            }
            _ => runs.push((i, i, 1)),
        }
    }

    let mut events = Vec::new();
    for (first, last, n) in runs {
        let (t0, t1) = (pts[first].t, pts[last].t);
        if n < 2 || t1 - t0 < i64::from(s.min_event_secs) {
            continue;
        }
        let span = &pts[first..=last];
        let mut distance = 0.0;
        for w in span.windows(2) {
            if w[1].t - w[0].t <= MAX_STEP_SECS {
                distance += hav(w[0].lat, w[0].lng, w[1].lat, w[1].lng);
            }
        }
        let peak = span
            .iter()
            .filter(|p| is_over(p, s))
            .max_by(|a, b| {
                excess(a, s)
                    .unwrap_or(f32::MIN)
                    .total_cmp(&excess(b, s).unwrap_or(f32::MIN))
            })
            .expect("a run has over points")
            .clone();
        let max_excess = excess(&peak, s).unwrap_or(0.0);
        let max_speed = span
            .iter()
            .filter(|p| is_over(p, s))
            .map(|p| p.speed)
            .fold(0.0f32, f32::max);
        let secs = (t1 - t0) as f64;
        let avg_speed = if secs > 0.0 && distance > 0.0 {
            (distance / secs * 3600.0) as f32
        } else {
            span.iter().map(|p| p.speed).sum::<f32>() / span.len() as f32
        };
        let limit_kmh = peak.road.as_ref().map(|r| r.limit_kmh).unwrap_or(0);
        events.push(Event {
            started_at: t0,
            ended_at: t1,
            points: n,
            distance_km: distance,
            max_speed,
            avg_speed,
            limit_kmh,
            max_excess,
            severity: Severity::of(max_excess, s),
            peak,
        });
    }
    (events, tot)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn road(limit: u16) -> Option<RoadAt> {
        Some(RoadAt {
            way_id: 7,
            name: Some("طريق".into()),
            road_class: "trunk".into(),
            limit_kmh: limit,
            source: LimitSource::Rule,
            category: Category::Highway,
            urban: false,
        })
    }

    /// Points 20 s apart heading north at their speed.
    fn track(speeds: &[(f32, Option<u16>)]) -> Vec<Judged> {
        let mut lat = 30.0;
        speeds
            .iter()
            .enumerate()
            .map(|(i, &(v, lim))| {
                lat += f64::from(v) * 20.0 / 3600.0 / 111.2;
                Judged {
                    t: 1_000 + 20 * i as i64,
                    lat,
                    lng: 31.0,
                    speed: v,
                    road: lim.and_then(road),
                }
            })
            .collect()
    }

    #[test]
    fn a_sustained_run_is_one_event_with_its_peak() {
        let s = Settings::default();
        let pts = track(&[
            (60.0, Some(70)),
            (78.0, Some(70)),
            (92.0, Some(70)),
            (80.0, Some(70)),
            (65.0, Some(70)),
        ]);
        let (ev, tot) = detect(&pts, &s);
        assert_eq!(ev.len(), 1);
        let e = &ev[0];
        assert_eq!((e.started_at, e.ended_at, e.points), (1_020, 1_060, 3));
        assert_eq!(e.max_speed, 92.0);
        assert_eq!(e.max_excess, 22.0);
        assert_eq!(e.severity, Severity::Severe);
        assert_eq!(e.limit_kmh, 70);
        assert!((e.avg_speed - 86.0).abs() < 2.0, "avg {}", e.avg_speed);
        assert_eq!(tot.moving_secs, 80);
        // Two whole over intervals and two half ones.
        assert_eq!(tot.over_secs, 60.0);
    }

    #[test]
    fn single_spikes_and_grace_are_not_events() {
        let s = Settings::default();
        // One point over; then two points within the grace (74 on a 70).
        let pts = track(&[
            (60.0, Some(70)),
            (95.0, Some(70)),
            (60.0, Some(70)),
            (74.0, Some(70)),
            (74.0, Some(70)),
        ]);
        let (ev, tot) = detect(&pts, &s);
        assert!(ev.is_empty());
        assert_eq!(tot.max_excess, 25.0);
    }

    #[test]
    fn a_short_dip_does_not_split_an_event_but_a_long_one_does() {
        let s = Settings::default();
        let pts = track(&[
            (80.0, Some(70)),
            (80.0, Some(70)),
            (60.0, Some(70)),
            (80.0, Some(70)),
            (80.0, Some(70)),
        ]);
        assert_eq!(detect(&pts, &s).0.len(), 1);
        let pts = track(&[
            (80.0, Some(70)),
            (80.0, Some(70)),
            (60.0, Some(70)),
            (60.0, Some(70)),
            (60.0, Some(70)),
            (60.0, Some(70)),
            (80.0, Some(70)),
            (80.0, Some(70)),
        ]);
        assert_eq!(detect(&pts, &s).0.len(), 2);
    }

    #[test]
    fn unmatched_points_are_not_judged_and_glitches_are_ignored() {
        let s = Settings::default();
        let pts = track(&[
            (90.0, None),
            (90.0, None),
            (200.0, Some(70)),
            (200.0, Some(70)),
        ]);
        let (ev, tot) = detect(&pts, &s);
        assert!(ev.is_empty());
        assert_eq!(tot.unmatched_points, 2);
        assert_eq!(tot.judged_points, 2);
        assert_eq!(tot.max_speed, 90.0);
    }

    #[test]
    fn the_city_limit_applies_where_the_peak_was() {
        let s = Settings::default();
        let pts = track(&[
            (50.0, Some(40)),
            (58.0, Some(40)),
            (75.0, Some(70)),
            (60.0, Some(70)),
        ]);
        let (ev, _) = detect(&pts, &s);
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].limit_kmh, ev[0].max_excess), (40, 18.0));
        assert_eq!(ev[0].severity, Severity::Moderate);
    }

    #[test]
    fn tracker_gaps_count_no_time() {
        let s = Settings::default();
        let mut pts = track(&[(80.0, Some(70)), (80.0, Some(70))]);
        pts[1].t = pts[0].t + 3_600;
        let (ev, tot) = detect(&pts, &s);
        assert!(ev.is_empty(), "points an hour apart are not one run");
        assert_eq!(tot.moving_secs, 0);
    }
}
