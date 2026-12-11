//! The background scanner: GPS truck-days in, speeding results out.
//!
//! Each pass:
//!   1. truck-days etit-proxy rewrote since the last pass (today's and
//!      yesterday's rows every 30 minutes, through the `fetched_at` index);
//!   2. then the backlog, newest day first: days never scanned (the history
//!      back to `SPEEDING_BACKFILL_FROM`) and days marked stale by a rule
//!      change.
//!
//! The VPS is a 2-core KVM that throttles sustained load, and Valhalla, the
//! trip audit and the dashboards share it. So the scanner works one
//! truck-day at a time and rests after each in proportion to the work
//! (`SPEEDING_DUTY`, a quarter of one core by default), and a pass stops
//! after `SPEEDING_PASS_BUDGET_SECS` of work so fresh days never wait behind
//! a long backlog.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use chrono::{NaiveDate, Utc};
use chrono_tz::Africa::Cairo;
use sqlx::PgPool;

use super::detect::{self, Judged, RoadAt, MOVING_KMH};
use super::gps::{GpsStore, Point};
use super::limits::{Edge, Rules};
use super::store::{self, bucket, Car, DayScan, RoadSeen, HIST_BUCKETS};
use super::valhalla::{Matched, Valhalla};
use super::SpeedingConfig;

/// English road names by OSM way id, shipped with each Valhalla build
/// (`apex-road-names.json`); re-read when the file changes.
#[derive(Default)]
pub struct EnglishNames {
    path: Option<PathBuf>,
    loaded_at: Option<SystemTime>,
    by_way: HashMap<i64, String>,
}

impl EnglishNames {
    pub fn new(path: Option<String>) -> Self {
        Self {
            path: path.map(PathBuf::from),
            ..Self::default()
        }
    }

    pub fn refresh(&mut self) {
        let Some(path) = &self.path else { return };
        let Ok(modified) = std::fs::metadata(path).and_then(|m| m.modified()) else {
            return;
        };
        if self.loaded_at == Some(modified) {
            return;
        }
        #[derive(serde::Deserialize)]
        struct File {
            names: HashMap<String, String>,
        }
        match std::fs::read(path)
            .map_err(anyhow::Error::from)
            .and_then(|raw| Ok(serde_json::from_slice::<File>(&raw)?))
        {
            Ok(f) => {
                self.by_way = f
                    .names
                    .into_iter()
                    .filter_map(|(k, v)| Some((k.parse().ok()?, v.trim().to_string())))
                    .filter(|(_, v): &(i64, String)| !v.is_empty())
                    .collect();
                self.loaded_at = Some(modified);
                log::info!(
                    "speeding: {} English road names from {}",
                    self.by_way.len(),
                    path.display()
                );
            }
            Err(e) => log::warn!("speeding: road names {}: {e}", path.display()),
        }
    }

    pub fn get(&self, way_id: i64) -> Option<&String> {
        self.by_way.get(&way_id)
    }
}

pub fn cairo_today() -> NaiveDate {
    Utc::now().with_timezone(&Cairo).date_naive()
}

/// Judge every point of a day against its matched road. Points slower than
/// walking pace are not sent to Valhalla: they cannot be speeding, and a
/// parked truck's jitter only confuses the matcher.
/// A ramp, turn channel or service road that a track touches only briefly.
fn link_like(e: &Edge) -> bool {
    matches!(
        e.road_use.as_str(),
        "ramp" | "turn_channel" | "service_road"
    ) || e.road_class == "service_other"
}

/// Longest stay on a link that can still be snapping flicker, and how close
/// the main-road point beside it must be.
const FLICKER_SECS: i64 = 90;
const FLICKER_GAP_SECS: i64 = 60;

/// Desert highways run beside service roads and interchanges are full of
/// ramps, so a few points of a truck on the main road can snap onto them and
/// take their lower limit. A short run of link points next to a main-road
/// point is put back on that road, when that does not lower the limit.
/// Longer stays keep their own road: the truck really took it.
pub fn settle(
    pts: &[Point],
    matches: &[Option<Matched>],
    moving_idx: &[usize],
    rules: &Rules,
) -> Vec<Option<Matched>> {
    let mut out = matches.to_vec();
    let is_link = |m: &Option<Matched>| m.as_ref().is_some_and(|m| link_like(&m.edge));
    let t = |k: usize| pts[moving_idx[k]].t;
    let n = out.len().min(moving_idx.len());
    let mut k = 0;
    while k < n {
        if !is_link(&out[k]) {
            k += 1;
            continue;
        }
        let start = k;
        while k < n && is_link(&out[k]) {
            k += 1;
        }
        let end = k;
        if t(end - 1) - t(start) > FLICKER_SECS {
            continue;
        }
        let own = out[start..end]
            .iter()
            .flatten()
            .map(|m| rules.limit_for(&m.edge).kmh)
            .max()
            .unwrap_or(0);
        let before = start
            .checked_sub(1)
            .filter(|&j| out[j].is_some() && t(start) - t(j) <= FLICKER_GAP_SECS);
        let after = Some(end)
            .filter(|&j| j < n && out[j].is_some() && t(j) - t(end - 1) <= FLICKER_GAP_SECS);
        let main = [before, after]
            .into_iter()
            .flatten()
            .filter_map(|j| {
                out[j]
                    .as_ref()
                    .map(|m| (rules.limit_for(&m.edge).kmh, m.edge.clone()))
            })
            .max_by_key(|(kmh, _)| *kmh)
            .filter(|(kmh, _)| *kmh >= own);
        if let Some((_, edge)) = main {
            for m in out[start..end].iter_mut().flatten() {
                m.edge = edge.clone();
            }
        }
    }
    out
}

pub fn judge(
    pts: &[Point],
    matches: &[Option<Matched>],
    moving_idx: &[usize],
    rules: &Rules,
) -> Vec<Judged> {
    let mut road: Vec<Option<RoadAt>> = vec![None; pts.len()];
    let max_m = f32::from(rules.settings.max_match_metres);
    for (k, &i) in moving_idx.iter().enumerate() {
        let Some(m) = matches.get(k).and_then(|m| m.as_ref()) else {
            continue;
        };
        if m.distance_m > max_m {
            continue;
        }
        let l = rules.limit_for(&m.edge);
        road[i] = Some(RoadAt {
            way_id: m.edge.way_id,
            name: m.edge.name(),
            road_class: m.edge.road_class.clone(),
            limit_kmh: l.kmh,
            source: l.source,
            category: l.category,
            urban: l.urban,
        });
    }
    pts.iter()
        .zip(road)
        .map(|(p, road)| Judged {
            t: p.t,
            lat: p.lat,
            lng: p.lng,
            speed: p.speed,
            road,
        })
        .collect()
}

/// The roads a day drove, with its moving speeds per road.
pub fn roads_seen(
    pts: &[Point],
    matches: &[Option<Matched>],
    moving_idx: &[usize],
    max_match_metres: f32,
    names: &EnglishNames,
) -> Vec<RoadSeen> {
    let mut by_way: BTreeMap<i64, RoadSeen> = BTreeMap::new();
    for (k, &i) in moving_idx.iter().enumerate() {
        let Some(m) = matches.get(k).and_then(|m| m.as_ref()) else {
            continue;
        };
        if m.distance_m > max_match_metres {
            continue;
        }
        let p = &pts[i];
        let r = by_way.entry(m.edge.way_id).or_insert_with(|| RoadSeen {
            edge: m.edge.clone(),
            density_min: m.edge.density,
            density_max: m.edge.density,
            name_en: names.get(m.edge.way_id).cloned(),
            samples: 0,
            hist: [0; HIST_BUCKETS],
            lat: p.lat,
            lng: p.lng,
        });
        r.density_min = r.density_min.min(m.edge.density);
        r.density_max = r.density_max.max(m.edge.density);
        r.samples += 1;
        r.hist[bucket(p.speed)] += 1;
    }
    by_way.into_values().collect()
}

pub struct Scanner {
    pub pool: PgPool,
    pub cfg: SpeedingConfig,
    pub gps: GpsStore,
    pub valhalla: Valhalla,
    pub names: EnglishNames,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Job {
    vehicle_id: String,
    day: String,
}

/// What one pass did.
#[derive(Debug, Default)]
pub struct PassReport {
    pub days: usize,
    pub events: usize,
    pub valhalla_calls: u32,
    pub work_secs: f64,
    pub backlog: usize,
}

impl Scanner {
    pub fn new(pool: PgPool, cfg: SpeedingConfig) -> Self {
        Self {
            gps: GpsStore::new(cfg.etit_db_path.clone()),
            valhalla: Valhalla::new(&cfg.valhalla_url),
            names: EnglishNames::new(cfg.road_names_path.clone()),
            pool,
            cfg,
        }
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(GpsStore) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let g = self.gps.clone();
        tokio::task::spawn_blocking(move || f(g))
            .await
            .context("GPS read task")?
    }

    /// Rest in proportion to the work just done, so the scanner averages
    /// `duty` of one core however long the backlog is.
    async fn rest(&self, work: Duration) {
        let duty = self.cfg.duty.clamp(0.02, 1.0);
        let pause = work
            .mul_f64((1.0 / duty) - 1.0)
            .max(Duration::from_millis(200));
        tokio::time::sleep(pause.min(Duration::from_secs(60))).await;
    }

    /// Scan one truck-day and store the result. `Ok(None)` when the row
    /// vanished. Errors when Valhalla is down (the day is retried later).
    async fn scan_day(
        &self,
        rules: &mut Rules,
        cars: &[Car],
        plates: &HashMap<String, String>,
        prev: Option<&store::Scanned>,
        job: &Job,
        report: &mut PassReport,
    ) -> Result<Option<String>> {
        let (vid, day) = (job.vehicle_id.clone(), job.day.clone());
        let Some((fetched_at, pts)) = self.blocking(move |g| g.day(&vid, &day)).await? else {
            return Ok(None);
        };
        let day =
            NaiveDate::parse_from_str(&job.day, "%Y-%m-%d").context("history_days.day_local")?;
        let moving_idx: Vec<usize> = (0..pts.len())
            .filter(|&i| pts[i].speed >= MOVING_KMH)
            .collect();
        let moving: Vec<Point> = moving_idx.iter().map(|&i| pts[i]).collect();
        let (raw, calls) = self.valhalla.match_track(&moving).await?;
        report.valhalla_calls += calls;

        let etit_plate = plates.get(&job.vehicle_id).cloned().unwrap_or_default();
        let car = store::car_for(cars, &job.vehicle_id, &etit_plate);
        // A day is final once etit-proxy stops rewriting it (after yesterday).
        let settled = day < cairo_today() - chrono::Duration::days(1);
        // The roads do not depend on the rules, so when the rules change
        // under the save the day is judged again without another match.
        for _ in 0..3 {
            let matches = settle(&pts, &raw, &moving_idx, rules);
            let judged = judge(&pts, &matches, &moving_idx, rules);
            let (events, totals) = detect::detect(&judged, &rules.settings);
            let roads = roads_seen(
                &pts,
                &matches,
                &moving_idx,
                f32::from(rules.settings.max_match_metres),
                &self.names,
            );
            let scan = DayScan {
                vehicle_id: job.vehicle_id.clone(),
                day,
                plate: car
                    .map(|c| c.plate.clone())
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(|| etit_plate.clone()),
                car_id: car.map(|c| c.id),
                source_fetched_at: fetched_at.clone(),
                count_roads: settled && !prev.is_some_and(|p| p.roads_counted),
                totals,
                events,
                roads,
            };
            if store::save_day(&self.pool, rules, &scan).await? {
                report.events += scan.events.len();
                return Ok(Some(fetched_at));
            }
            log::info!("speeding: rules changed during the pass, re-reading them");
            *rules = store::load_rules(&self.pool).await?;
        }
        anyhow::bail!("the rules kept changing while this day was saved")
    }

    /// One pass. Returns what it did; the watermark only moves past rows
    /// that were scanned.
    pub async fn pass(&mut self) -> Result<PassReport> {
        let mut report = PassReport::default();
        self.names.refresh();
        let mut rules = store::load_rules(&self.pool).await?;
        let cars = store::cars(&self.pool).await?;
        let vehicles = self.blocking(|g| g.vehicles()).await?;
        let plates: HashMap<String, String> =
            vehicles.into_iter().map(|v| (v.id, v.plate)).collect();
        let from = self.cfg.backfill_from.format("%Y-%m-%d").to_string();

        // 1. Rows etit-proxy rewrote since the last pass. The first pass
        // starts watching from the newest write: the backlog has the rest.
        let mut mark = store::watermark(&self.pool).await?;
        if mark.is_empty() {
            mark = self
                .blocking(|g| g.latest_write())
                .await?
                .unwrap_or_default();
        }
        let mark_q = mark.clone();
        let changed = self.blocking(move |g| g.changed_since(&mark_q)).await?;
        let mut scanned = store::scanned(&self.pool).await?;
        let mut new_mark = mark.clone();
        let mut fresh: Vec<(Job, String)> = Vec::new();
        let recent = (cairo_today() - chrono::Duration::days(2))
            .format("%Y-%m-%d")
            .to_string();
        for k in changed {
            let key = (k.vehicle_id.clone(), k.day.clone());
            // Too old, or an old day never scanned: the budgeted backlog
            // takes it, so a burst of old rewrites cannot run unbounded.
            let backlog_only = k.day < recent && !scanned.contains_key(&key);
            if k.day.as_str() < from.as_str() || backlog_only {
                if k.fetched_at > new_mark {
                    new_mark = k.fetched_at.clone();
                }
                continue;
            }
            let done = scanned
                .get(&key)
                .is_some_and(|s| s.source_fetched_at == k.fetched_at && !s.stale);
            if done {
                if k.fetched_at > new_mark {
                    new_mark = k.fetched_at.clone();
                }
            } else {
                fresh.push((
                    Job {
                        vehicle_id: k.vehicle_id,
                        day: k.day,
                    },
                    k.fetched_at,
                ));
            }
        }
        // Newest days first, then rows in the order etit-proxy wrote them.
        fresh.sort_by(|a, b| b.0.day.cmp(&a.0.day));

        // 2. The backlog: never scanned, or stale.
        let from_q = from.clone();
        let keys = self.blocking(move |g| g.day_keys(&from_q)).await?;
        let fresh_set: std::collections::HashSet<(String, String)> = fresh
            .iter()
            .map(|(j, _)| (j.vehicle_id.clone(), j.day.clone()))
            .collect();
        let mut backlog: Vec<Job> = keys
            .into_iter()
            .filter(|(v, d)| !fresh_set.contains(&(v.clone(), d.clone())))
            .filter(|(v, d)| scanned.get(&(v.clone(), d.clone())).is_none_or(|s| s.stale))
            .map(|(vehicle_id, day)| Job { vehicle_id, day })
            .collect();
        backlog.sort_by(|a, b| {
            b.day
                .cmp(&a.day)
                .then_with(|| a.vehicle_id.cmp(&b.vehicle_id))
        });
        // Known now, not only when the pass ends (a pass can take minutes).
        store::record_backlog(&self.pool, (fresh.len() + backlog.len()) as i32).await?;

        let budget = Duration::from_secs(self.cfg.pass_budget_secs);
        let mut work = Duration::ZERO;
        // Fresh rows: all of them (recent days and rewrites of scanned days,
        // a few dozen at most). The watermark moves only if all succeed.
        let mut fresh_max: Option<String> = None;
        for (job, fetched) in &fresh {
            let t0 = Instant::now();
            let prev = scanned
                .get(&(job.vehicle_id.clone(), job.day.clone()))
                .cloned();
            match self
                .scan_day(&mut rules, &cars, &plates, prev.as_ref(), job, &mut report)
                .await
            {
                Ok(Some(f)) => {
                    report.days += 1;
                    scanned.insert(
                        (job.vehicle_id.clone(), job.day.clone()),
                        store::Scanned {
                            source_fetched_at: f,
                            stale: false,
                            roads_counted: prev.is_some_and(|p| p.roads_counted),
                        },
                    );
                }
                Ok(None) => {}
                // The watermark stays put: the next pass retries from here.
                Err(e) => return Err(e.context(format!("scanning {} {}", job.vehicle_id, job.day))),
            }
            if fresh_max.as_ref().is_none_or(|m| fetched > m) {
                fresh_max = Some(fetched.clone());
            }
            let el = t0.elapsed();
            work += el;
            self.rest(el).await;
        }
        if let Some(m) = fresh_max.filter(|m| *m > new_mark) {
            new_mark = m;
        }

        let mut left = backlog.len();
        for job in &backlog {
            if work >= budget {
                break;
            }
            let t0 = Instant::now();
            let prev = scanned
                .get(&(job.vehicle_id.clone(), job.day.clone()))
                .cloned();
            match self
                .scan_day(&mut rules, &cars, &plates, prev.as_ref(), job, &mut report)
                .await
            {
                Ok(_) => report.days += 1,
                Err(e) => {
                    report.work_secs = (work + t0.elapsed()).as_secs_f64();
                    report.backlog = left;
                    store::record_pass(
                        &self.pool,
                        &new_mark,
                        report.days as i32,
                        report.work_secs as f32,
                        left as i32,
                    )
                    .await?;
                    return Err(e.context(format!("scanning {} {}", job.vehicle_id, job.day)));
                }
            }
            left -= 1;
            let el = t0.elapsed();
            work += el;
            self.rest(el).await;
        }

        let since = cairo_today() - chrono::Duration::days(10);
        store::refresh_drivers(&self.pool, since).await?;
        report.work_secs = work.as_secs_f64();
        report.backlog = left;
        store::record_pass(
            &self.pool,
            &new_mark,
            report.days as i32,
            report.work_secs as f32,
            left as i32,
        )
        .await?;
        Ok(report)
    }

    pub async fn run(mut self) {
        log::info!(
            "speeding scanner on: GPS {}, Valhalla {}, duty {:.0}%, backfill from {}",
            self.cfg.etit_db_path,
            self.cfg.valhalla_url,
            self.cfg.duty * 100.0,
            self.cfg.backfill_from
        );
        // Let the service finish starting before the first pass.
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            let next = match self.pass().await {
                Ok(r) => {
                    if r.days > 0 {
                        log::info!(
                            "speeding: scanned {} truck-day(s), {} event(s), {} Valhalla call(s), {:.1}s work, {} left",
                            r.days, r.events, r.valhalla_calls, r.work_secs, r.backlog
                        );
                    }
                    if r.backlog > 0 {
                        Duration::from_secs(30)
                    } else {
                        Duration::from_secs(self.cfg.scan_every_secs)
                    }
                }
                Err(e) => {
                    log::warn!("speeding: pass failed: {e:#}");
                    store::record_error(&self.pool, &format!("{e:#}")).await;
                    Duration::from_secs(self.cfg.scan_every_secs)
                }
            };
            tokio::time::sleep(next).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(way: i64, class: &str, road_use: &str, density: u8) -> Edge {
        Edge {
            way_id: way,
            names: vec![],
            road_class: class.into(),
            road_use: road_use.into(),
            density,
            posted_kmh: None,
            truck_posted_kmh: None,
        }
    }

    /// Points 20 s apart; each match is (way, class, use).
    fn track(ways: &[(i64, &str, &str)]) -> (Vec<Point>, Vec<Option<Matched>>, Vec<usize>) {
        let pts = (0..ways.len())
            .map(|i| Point {
                t: 20 * i as i64,
                lat: 30.0,
                lng: 31.0,
                speed: 80.0,
            })
            .collect();
        let m = ways
            .iter()
            .map(|&(w, c, u)| {
                Some(Matched {
                    edge: edge(w, c, u, 2),
                    distance_m: 5.0,
                })
            })
            .collect();
        (pts, m, (0..ways.len()).collect())
    }

    #[test]
    fn brief_service_road_snaps_go_back_to_the_highway() {
        let r = Rules::default();
        let hw = (1, "trunk", "road");
        let svc = (2, "service_other", "service_road");
        // Two points (20 s) on the frontage road between highway points.
        let (pts, m, idx) = track(&[hw, hw, svc, svc, hw]);
        let s = settle(&pts, &m, &idx, &r);
        assert!(s.iter().all(|x| x.as_ref().unwrap().edge.way_id == 1));
        // Six minutes on it: the truck took the service road.
        let mut ways = vec![hw];
        ways.extend(std::iter::repeat_n(svc, 18));
        ways.push(hw);
        let (pts, m, idx) = track(&ways);
        let s = settle(&pts, &m, &idx, &r);
        assert_eq!(s[5].as_ref().unwrap().edge.way_id, 2);
    }

    #[test]
    fn settling_never_lowers_a_limit() {
        let r = Rules::default();
        // A rural ramp (60) between points on a city street (40) stays a ramp.
        let (pts, m, idx) = track(&[
            (1, "primary", "road"),
            (2, "motorway", "ramp"),
            (1, "primary", "road"),
        ]);
        let mut m = m;
        for x in [0, 2] {
            m[x].as_mut().unwrap().edge.density = 12;
        }
        let s = settle(&pts, &m, &idx, &r);
        assert_eq!(s[1].as_ref().unwrap().edge.way_id, 2);
    }
}
