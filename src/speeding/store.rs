//! The `speeding` schema: rules in, scan results out.

use std::collections::HashMap;

use anyhow::Result;
use chrono::NaiveDate;
use sqlx::{PgPool, Postgres, Transaction};

use super::detect::{DayTotals, Event};
use super::limits::{category, Category, Edge, Rules, Settings};

/// Speeds per road, in 5 km/h buckets; the last bucket is 145 and over.
pub const HIST_BUCKETS: usize = 30;

pub fn bucket(speed: f32) -> usize {
    ((speed.max(0.0) / 5.0) as usize).min(HIST_BUCKETS - 1)
}

/// The number every rule or override change bumps.
pub async fn rules_version(pool: &PgPool) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT rules_version FROM speeding.scan_state")
            .fetch_one(pool)
            .await?,
    )
}

pub async fn load_rules(pool: &PgPool) -> Result<Rules> {
    // The version first: a change landing while the rest is read leaves an
    // older number with newer rules, which only costs a redo, never a miss.
    let version = rules_version(pool).await?;
    let mut rules = Rules {
        version,
        ..Rules::default()
    };
    let rows: Vec<(String, i16)> =
        sqlx::query_as("SELECT category, limit_kmh FROM speeding.limit_rules")
            .fetch_all(pool)
            .await?;
    for (c, kmh) in rows {
        if let Some(c) = Category::parse(&c) {
            rules.limits.insert(c, kmh as u16);
        }
    }
    rules.settings = load_settings(pool).await?;
    let overrides: Vec<(i64, i16)> = sqlx::query_as(
        "SELECT way_id, override_kmh FROM speeding.roads WHERE override_kmh IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    rules.overrides = overrides.into_iter().map(|(w, k)| (w, k as u16)).collect();
    Ok(rules)
}

pub async fn load_settings(pool: &PgPool) -> Result<Settings> {
    let s: (i16, i16, i32, i32, i16, i16, i16, i16) = sqlx::query_as(
        "SELECT urban_density, grace_kmh, min_event_secs, merge_gap_secs, moderate_from_kmh,
                severe_from_kmh, max_match_metres, max_plausible_kmh
         FROM speeding.settings",
    )
    .fetch_one(pool)
    .await?;
    Ok(Settings {
        urban_density: s.0,
        grace_kmh: s.1,
        min_event_secs: s.2,
        merge_gap_secs: s.3,
        moderate_from_kmh: s.4,
        severe_from_kmh: s.5,
        max_match_metres: s.6,
        max_plausible_kmh: s.7,
    })
}

/// A FalconGo car, for naming the ETIT vehicles.
#[derive(Debug, Clone)]
pub struct Car {
    pub id: i64,
    pub plate: String,
    pub etit_id: String,
}

pub async fn cars(pool: &PgPool) -> Result<Vec<Car>> {
    let rows: Vec<(i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id::bigint, car_no_plate, etit_car_id FROM public.cars WHERE deleted_at IS NULL",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, plate, etit)| Car {
            id,
            plate: plate.unwrap_or_default(),
            etit_id: etit.unwrap_or_default().trim().to_string(),
        })
        .collect())
}

fn digits(x: &str) -> String {
    x.chars()
        .filter_map(|c| match c {
            '0'..='9' => Some(c),
            '٠'..='٩' => char::from_digit(c as u32 - '٠' as u32, 10),
            _ => None,
        })
        .collect()
}

/// The FalconGo car for an ETIT vehicle: by `cars.etit_car_id`, else by the
/// plate's digits when exactly one car has them.
pub fn car_for<'a>(cars: &'a [Car], etit_id: &str, etit_plate: &str) -> Option<&'a Car> {
    if let Some(c) = cars
        .iter()
        .find(|c| !c.etit_id.is_empty() && c.etit_id.eq_ignore_ascii_case(etit_id))
    {
        return Some(c);
    }
    let want = digits(etit_plate);
    if want.is_empty() {
        return None;
    }
    let mut hits = cars.iter().filter(|c| digits(&c.plate) == want);
    match (hits.next(), hits.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// What a previous scan of a truck-day left.
#[derive(Debug, Clone)]
pub struct Scanned {
    pub source_fetched_at: String,
    pub stale: bool,
    pub roads_counted: bool,
}

pub async fn scanned(pool: &PgPool) -> Result<HashMap<(String, String), Scanned>> {
    let rows: Vec<(String, NaiveDate, String, bool, bool)> = sqlx::query_as(
        "SELECT vehicle_id, day, source_fetched_at, stale, roads_counted FROM speeding.truck_days",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(v, d, f, stale, counted)| {
            (
                (v, d.format("%Y-%m-%d").to_string()),
                Scanned {
                    source_fetched_at: f,
                    stale,
                    roads_counted: counted,
                },
            )
        })
        .collect())
}

/// One road as seen on one truck-day.
#[derive(Debug, Clone)]
pub struct RoadSeen {
    pub edge: Edge,
    pub density_min: u8,
    pub density_max: u8,
    pub name_en: Option<String>,
    pub samples: i64,
    pub hist: [i32; HIST_BUCKETS],
    pub lat: f64,
    pub lng: f64,
}

/// The result of scanning one truck-day.
#[derive(Debug, Clone)]
pub struct DayScan {
    pub vehicle_id: String,
    pub day: NaiveDate,
    pub plate: String,
    pub car_id: Option<i64>,
    pub source_fetched_at: String,
    pub totals: DayTotals,
    pub events: Vec<Event>,
    pub roads: Vec<RoadSeen>,
    /// Add this day's speeds to the road histograms (once, when final).
    pub count_roads: bool,
}

fn hist_literal(h: &[i32]) -> String {
    let parts: Vec<String> = h.iter().map(|x| x.to_string()).collect();
    format!("{{{}}}", parts.join(","))
}

fn r16(x: f32) -> i16 {
    x.round().clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

/// Write one truck-day: its totals, its events (replacing the last scan's)
/// and the roads it drove. One transaction.
/// Store one scanned truck-day. `Ok(false)` stores nothing: the rules
/// changed since `rules` were read, and the day must be judged again.
pub async fn save_day(pool: &PgPool, rules: &Rules, d: &DayScan) -> Result<bool> {
    let mut tx = pool.begin().await?;
    // Held to commit: a rule change (which bumps the version first) waits for
    // this save, then marks the day stale; or this waits for it and sees the
    // new number.
    let version: i64 =
        sqlx::query_scalar("SELECT rules_version FROM speeding.scan_state FOR SHARE")
            .fetch_one(&mut *tx)
            .await?;
    if version != rules.version {
        tx.rollback().await?;
        return Ok(false);
    }
    let t = &d.totals;
    let count = |s: &str| d.events.iter().filter(|e| e.severity.key() == s).count() as i32;
    sqlx::query(
        "INSERT INTO speeding.truck_days (vehicle_id, day, plate, car_id, source_fetched_at, stale,
             points, moving_points, judged_points, unmatched_points, moving_secs, over_secs, moving_km, over_km,
             events, minor, moderate, severe, max_speed, max_excess, roads_counted, way_ids, scanned_at)
         VALUES ($1, $2, $3, $4, $5, false, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, now())
         ON CONFLICT (vehicle_id, day) DO UPDATE SET
             plate = EXCLUDED.plate, car_id = EXCLUDED.car_id, source_fetched_at = EXCLUDED.source_fetched_at,
             stale = false, points = EXCLUDED.points, moving_points = EXCLUDED.moving_points,
             judged_points = EXCLUDED.judged_points, unmatched_points = EXCLUDED.unmatched_points,
             moving_secs = EXCLUDED.moving_secs, over_secs = EXCLUDED.over_secs,
             moving_km = EXCLUDED.moving_km, over_km = EXCLUDED.over_km, events = EXCLUDED.events,
             minor = EXCLUDED.minor, moderate = EXCLUDED.moderate, severe = EXCLUDED.severe,
             max_speed = EXCLUDED.max_speed, max_excess = EXCLUDED.max_excess,
             roads_counted = speeding.truck_days.roads_counted OR EXCLUDED.roads_counted,
             way_ids = EXCLUDED.way_ids, scanned_at = now()",
    )
    .bind(&d.vehicle_id)
    .bind(d.day)
    .bind(&d.plate)
    .bind(d.car_id)
    .bind(&d.source_fetched_at)
    .bind(t.points as i32)
    .bind(t.moving_points as i32)
    .bind(t.judged_points as i32)
    .bind(t.unmatched_points as i32)
    .bind(t.moving_secs as i32)
    .bind(t.over_secs.round() as i32)
    .bind(t.moving_km as f32)
    .bind(t.over_km as f32)
    .bind(d.events.len() as i32)
    .bind(count("minor"))
    .bind(count("moderate"))
    .bind(count("severe"))
    .bind((t.moving_points > 0).then(|| r16(t.max_speed)))
    .bind((t.judged_points > 0).then(|| r16(t.max_excess)))
    .bind(d.count_roads)
    .bind(d.roads.iter().map(|r| r.edge.way_id).collect::<Vec<i64>>())
    .execute(&mut *tx)
    .await?;

    set_driver(&mut tx, &d.vehicle_id, d.day).await?;

    sqlx::query("DELETE FROM speeding.events WHERE vehicle_id = $1 AND day = $2")
        .bind(&d.vehicle_id)
        .bind(d.day)
        .execute(&mut *tx)
        .await?;
    if !d.events.is_empty() {
        insert_events(&mut tx, d).await?;
    }
    if !d.roads.is_empty() {
        upsert_roads(&mut tx, rules, &d.roads, d.count_roads).await?;
    }
    tx.commit().await?;
    Ok(true)
}

async fn set_driver(
    tx: &mut Transaction<'_, Postgres>,
    vehicle_id: &str,
    day: NaiveDate,
) -> Result<()> {
    sqlx::query(
        "UPDATE speeding.truck_days td
            SET driver_id = d.driver_id, driver_name = d.driver_name, driver_confidence = d.confidence
           FROM (SELECT x.* FROM speeding.truck_days y
                 LEFT JOIN LATERAL speeding.driver_on(y.car_id, y.day) x ON true
                 WHERE y.vehicle_id = $1 AND y.day = $2) d
          WHERE td.vehicle_id = $1 AND td.day = $2",
    )
    .bind(vehicle_id)
    .bind(day)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Receipts are often entered days after the drive: re-read who drove for
/// the recent days on every pass.
pub async fn refresh_drivers(pool: &PgPool, since: NaiveDate) -> Result<u64> {
    let r = sqlx::query(
        "UPDATE speeding.truck_days td
            SET driver_id = d.driver_id, driver_name = d.driver_name, driver_confidence = d.confidence
           FROM (SELECT y.vehicle_id, y.day, x.driver_id, x.driver_name, x.confidence
                 FROM speeding.truck_days y
                 LEFT JOIN LATERAL speeding.driver_on(y.car_id, y.day) x ON true
                 WHERE y.day >= $1) d
          WHERE td.vehicle_id = d.vehicle_id AND td.day = d.day
            AND (td.driver_id IS DISTINCT FROM d.driver_id
                 OR td.driver_name IS DISTINCT FROM d.driver_name
                 OR td.driver_confidence IS DISTINCT FROM d.confidence)",
    )
    .bind(since)
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}

async fn insert_events(tx: &mut Transaction<'_, Postgres>, d: &DayScan) -> Result<()> {
    let n = d.events.len();
    let mut started = Vec::with_capacity(n);
    let mut ended = Vec::with_capacity(n);
    let mut dur = Vec::with_capacity(n);
    let mut dist = Vec::with_capacity(n);
    let mut pts = Vec::with_capacity(n);
    let mut maxs = Vec::with_capacity(n);
    let mut avgs = Vec::with_capacity(n);
    let mut lims = Vec::with_capacity(n);
    let mut exc = Vec::with_capacity(n);
    let mut sev = Vec::with_capacity(n);
    let mut way = Vec::with_capacity(n);
    let mut name = Vec::with_capacity(n);
    let mut class = Vec::with_capacity(n);
    let mut cat = Vec::with_capacity(n);
    let mut src = Vec::with_capacity(n);
    let mut urban = Vec::with_capacity(n);
    let mut lat = Vec::with_capacity(n);
    let mut lng = Vec::with_capacity(n);
    for e in &d.events {
        let r = e.peak.road.as_ref();
        started.push(chrono::DateTime::from_timestamp(e.started_at, 0).unwrap_or_default());
        ended.push(chrono::DateTime::from_timestamp(e.ended_at, 0).unwrap_or_default());
        dur.push(e.duration_secs() as i32);
        dist.push(e.distance_km as f32);
        pts.push(e.points as i32);
        maxs.push(r16(e.max_speed));
        avgs.push(r16(e.avg_speed));
        lims.push(e.limit_kmh as i16);
        exc.push(r16(e.max_excess));
        sev.push(e.severity.key().to_string());
        way.push(r.map(|r| r.way_id));
        name.push(r.and_then(|r| r.name.clone()));
        class.push(r.map(|r| r.road_class.clone()));
        cat.push(r.map(|r| r.category.key()).unwrap_or("minor").to_string());
        src.push(r.map(|r| r.source.key()).unwrap_or("rule").to_string());
        urban.push(r.is_some_and(|r| r.urban));
        lat.push(e.peak.lat);
        lng.push(e.peak.lng);
    }
    sqlx::query(
        "INSERT INTO speeding.events (vehicle_id, day, plate, car_id, started_at, ended_at, duration_secs,
             distance_km, points, max_speed, avg_speed, limit_kmh, max_excess, severity, way_id, road_name,
             road_class, category, limit_source, urban, lat, lng)
         SELECT $1, $2, $3, $4, x.* FROM unnest($5::timestamptz[], $6::timestamptz[], $7::int[], $8::real[],
             $9::int[], $10::int2[], $11::int2[], $12::int2[], $13::int2[], $14::text[], $15::int8[],
             $16::text[], $17::text[], $18::text[], $19::text[], $20::bool[], $21::float8[], $22::float8[]) AS x",
    )
    .bind(&d.vehicle_id)
    .bind(d.day)
    .bind(&d.plate)
    .bind(d.car_id)
    .bind(started)
    .bind(ended)
    .bind(dur)
    .bind(dist)
    .bind(pts)
    .bind(maxs)
    .bind(avgs)
    .bind(lims)
    .bind(exc)
    .bind(sev)
    .bind(way)
    .bind(name)
    .bind(class)
    .bind(cat)
    .bind(src)
    .bind(urban)
    .bind(lat)
    .bind(lng)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A road's limit as a whole: its densest edge decides whether it is in the
/// city, and `mixed` says some of it is not.
pub fn road_limit(
    rules: &Rules,
    e: &Edge,
    density_min: u8,
    density_max: u8,
) -> (super::limits::Limit, bool) {
    let lim = rules.limit_at(e, density_max);
    let ud = rules.settings.urban_density;
    let mixed = category(&e.road_class, &e.road_use, density_min, ud)
        != category(&e.road_class, &e.road_use, density_max, ud);
    (lim, mixed)
}

/// Upsert the roads a day drove. Their speeds join the histograms only when
/// `count` (the day is final and not counted before): the attributes always.
async fn upsert_roads(
    tx: &mut Transaction<'_, Postgres>,
    rules: &Rules,
    roads: &[RoadSeen],
    count: bool,
) -> Result<()> {
    let ids: Vec<i64> = roads.iter().map(|r| r.edge.way_id).collect();
    // Fold in what earlier days saw, so the stored limit covers the whole way.
    let known: Vec<(i64, i16, i16)> = sqlx::query_as(
        "SELECT way_id, density_min, density_max FROM speeding.roads WHERE way_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    let known: HashMap<i64, (u8, u8)> = known
        .into_iter()
        .map(|(w, a, b)| (w, (a.clamp(0, 15) as u8, b.clamp(0, 15) as u8)))
        .collect();

    let n = roads.len();
    let (mut name, mut name_en, mut rf, mut class, mut use_) = (
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
    );
    let (mut dmin, mut dmax, mut posted, mut tposted) = (
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
    );
    let (mut cat, mut lim, mut src, mut mixed) = (
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
    );
    let (mut samples, mut hist, mut lat, mut lng) = (
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
    );
    for r in roads {
        let (a, b) = match known.get(&r.edge.way_id) {
            Some(&(a, b)) => (a.min(r.density_min), b.max(r.density_max)),
            None => (r.density_min, r.density_max),
        };
        let (l, m) = road_limit(rules, &r.edge, a, b);
        name.push(r.edge.name());
        name_en.push(r.name_en.clone());
        rf.push(r.edge.route_ref());
        class.push(r.edge.road_class.clone());
        use_.push(r.edge.road_use.clone());
        dmin.push(i16::from(a));
        dmax.push(i16::from(b));
        posted.push(r.edge.posted_kmh.map(|x| x as i16));
        tposted.push(r.edge.truck_posted_kmh.map(|x| x as i16));
        cat.push(l.category.key().to_string());
        lim.push(l.kmh as i16);
        src.push(l.source.key().to_string());
        mixed.push(m);
        if count {
            samples.push(r.samples);
            hist.push(hist_literal(&r.hist));
        } else {
            samples.push(0);
            hist.push(hist_literal(&[0; HIST_BUCKETS]));
        }
        lat.push(r.lat);
        lng.push(r.lng);
    }
    sqlx::query(
        "INSERT INTO speeding.roads (way_id, name, name_en, ref, road_class, road_use, density_min, density_max,
             posted_kmh, truck_posted_kmh, category, limit_kmh, limit_source, mixed, samples, speed_hist, lat, lng)
         SELECT w, n, ne, rf, rc, ru, a, b, p, tp, cat, lim, src, mx, smp, h::int[], la, lo
         FROM unnest($1::int8[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::int2[], $8::int2[],
                     $9::int2[], $10::int2[], $11::text[], $12::int2[], $13::text[], $14::bool[], $15::int8[],
                     $16::text[], $17::float8[], $18::float8[])
              AS x(w, n, ne, rf, rc, ru, a, b, p, tp, cat, lim, src, mx, smp, h, la, lo)
         ON CONFLICT (way_id) DO UPDATE SET
             name = coalesce(EXCLUDED.name, speeding.roads.name),
             name_en = coalesce(EXCLUDED.name_en, speeding.roads.name_en),
             ref = coalesce(EXCLUDED.ref, speeding.roads.ref),
             road_class = EXCLUDED.road_class, road_use = EXCLUDED.road_use,
             density_min = EXCLUDED.density_min, density_max = EXCLUDED.density_max,
             posted_kmh = EXCLUDED.posted_kmh, truck_posted_kmh = EXCLUDED.truck_posted_kmh,
             category = EXCLUDED.category, limit_kmh = EXCLUDED.limit_kmh,
             limit_source = EXCLUDED.limit_source, mixed = EXCLUDED.mixed,
             samples = speeding.roads.samples + EXCLUDED.samples,
             speed_hist = ARRAY(SELECT coalesce(a, 0) + coalesce(b, 0)
                                FROM unnest(speeding.roads.speed_hist, EXCLUDED.speed_hist)
                                     WITH ORDINALITY AS y(a, b, i) ORDER BY i),
             last_seen = now()",
    )
    .bind(ids)
    .bind(name)
    .bind(name_en)
    .bind(rf)
    .bind(class)
    .bind(use_)
    .bind(dmin)
    .bind(dmax)
    .bind(posted)
    .bind(tposted)
    .bind(cat)
    .bind(lim)
    .bind(src)
    .bind(mixed)
    .bind(samples)
    .bind(hist)
    .bind(lat)
    .bind(lng)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A stored road's attributes: way, class, use, density range, posted limits.
type RoadAttrs = (i64, String, String, i16, i16, Option<i16>, Option<i16>);

/// After the rules change (`way = None`) or one road's override: re-derive
/// the stored roads' limits and mark the affected truck-days for a rescan
/// (all of them, or only those that drove that road). The scanner works
/// through them newest first, within its CPU budget.
pub async fn apply_rule_change(pool: &PgPool, way: Option<i64>) -> Result<(u64, u64)> {
    // One transaction, the version bump first: it waits for a save in
    // progress, and a save that starts after it waits for this to commit and
    // then sees the new version (see save_day).
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE speeding.scan_state SET rules_version = rules_version + 1")
        .execute(&mut *tx)
        .await?;
    let rules = load_rules(pool).await?;
    let rows: Vec<RoadAttrs> = sqlx::query_as(
        "SELECT way_id, road_class, road_use, density_min, density_max, posted_kmh, truck_posted_kmh
         FROM speeding.roads WHERE $1::int8 IS NULL OR way_id = $1",
    )
    .bind(way)
    .fetch_all(&mut *tx)
    .await?;
    let (mut ids, mut cat, mut lim, mut src, mut mixed) = (vec![], vec![], vec![], vec![], vec![]);
    for (w, class, use_, a, b, p, tp) in rows {
        let e = Edge {
            way_id: w,
            names: vec![],
            road_class: class,
            road_use: use_,
            density: b.clamp(0, 15) as u8,
            posted_kmh: p.map(|x| x as u16),
            truck_posted_kmh: tp.map(|x| x as u16),
        };
        let (l, m) = road_limit(&rules, &e, a.clamp(0, 15) as u8, b.clamp(0, 15) as u8);
        ids.push(w);
        cat.push(l.category.key().to_string());
        lim.push(l.kmh as i16);
        src.push(l.source.key().to_string());
        mixed.push(m);
    }
    let roads = sqlx::query(
        "UPDATE speeding.roads r SET category = x.cat, limit_kmh = x.lim, limit_source = x.src, mixed = x.mx
         FROM unnest($1::int8[], $2::text[], $3::int2[], $4::text[], $5::bool[]) AS x(w, cat, lim, src, mx)
         WHERE r.way_id = x.w
           AND (r.category, r.limit_kmh, r.limit_source, r.mixed) IS DISTINCT FROM (x.cat, x.lim, x.src, x.mx)",
    )
    .bind(ids)
    .bind(cat)
    .bind(lim)
    .bind(src)
    .bind(mixed)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let days = match way {
        None => mark_stale(&mut *tx, None, None).await?,
        Some(w) => sqlx::query(
            "UPDATE speeding.truck_days SET stale = true WHERE NOT stale AND way_ids @> ARRAY[$1::int8]",
        )
        .bind(w)
        .execute(&mut *tx)
        .await?
        .rows_affected(),
    };
    tx.commit().await?;
    Ok((roads, days))
}

pub async fn mark_stale<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
) -> Result<u64> {
    Ok(sqlx::query(
        "UPDATE speeding.truck_days SET stale = true
         WHERE NOT stale AND ($1::date IS NULL OR day >= $1) AND ($2::date IS NULL OR day <= $2)",
    )
    .bind(from)
    .bind(to)
    .execute(ex)
    .await?
    .rows_affected())
}

pub async fn watermark(pool: &PgPool) -> Result<String> {
    Ok(
        sqlx::query_scalar("SELECT watermark FROM speeding.scan_state")
            .fetch_one(pool)
            .await?,
    )
}

/// The days waiting, as soon as a pass has counted them.
pub async fn record_backlog(pool: &PgPool, backlog: i32) -> Result<()> {
    sqlx::query("UPDATE speeding.scan_state SET backlog = $1")
        .bind(backlog)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn record_pass(
    pool: &PgPool,
    watermark: &str,
    days: i32,
    work_secs: f32,
    backlog: i32,
) -> Result<()> {
    sqlx::query(
        "UPDATE speeding.scan_state SET watermark = $1, last_pass_at = now(), last_pass_days = $2,
             last_pass_work_secs = $3, backlog = $4",
    )
    .bind(watermark)
    .bind(days)
    .bind(work_secs)
    .bind(backlog)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn record_error(pool: &PgPool, err: &str) {
    let r = sqlx::query("UPDATE speeding.scan_state SET last_error = $1, last_error_at = now()")
        .bind(err.chars().take(500).collect::<String>())
        .execute(pool)
        .await;
    if let Err(e) = r {
        log::warn!("speeding: could not record the scanner error: {e}");
    }
}

/// One truck's live row.
#[derive(Debug, Clone)]
pub struct LiveRow {
    pub vehicle_id: String,
    pub plate: String,
    pub car_id: Option<i64>,
    pub position_at: Option<chrono::DateTime<chrono::Utc>>,
    pub lat: Option<f64>,
    pub lng: Option<f64>,
    pub speed: i16,
    pub limit_kmh: Option<i16>,
    pub excess: Option<i16>,
    pub over: bool,
    pub way_id: Option<i64>,
    pub road_name: Option<String>,
    pub category: Option<String>,
    pub status: String,
}

pub async fn save_live(pool: &PgPool, rows: &[LiveRow]) -> Result<()> {
    let mut tx = pool.begin().await?;
    let ids: Vec<String> = rows.iter().map(|r| r.vehicle_id.clone()).collect();
    sqlx::query("DELETE FROM speeding.live WHERE NOT (vehicle_id = ANY($1))")
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    for r in rows {
        // over_since survives while the truck stays over the limit.
        sqlx::query(
            "INSERT INTO speeding.live (vehicle_id, plate, car_id, position_at, checked_at, lat, lng, speed,
                 limit_kmh, excess, over, over_since, way_id, road_name, category, status)
             VALUES ($1, $2, $3, $4, now(), $5, $6, $7, $8, $9, $10, CASE WHEN $10 THEN $4 END, $11, $12, $13, $14)
             ON CONFLICT (vehicle_id) DO UPDATE SET
                 plate = EXCLUDED.plate, car_id = EXCLUDED.car_id, position_at = EXCLUDED.position_at,
                 checked_at = now(), lat = EXCLUDED.lat, lng = EXCLUDED.lng, speed = EXCLUDED.speed,
                 limit_kmh = EXCLUDED.limit_kmh, excess = EXCLUDED.excess, over = EXCLUDED.over,
                 over_since = CASE WHEN NOT EXCLUDED.over THEN NULL
                                   WHEN speeding.live.over THEN speeding.live.over_since
                                   ELSE EXCLUDED.over_since END,
                 way_id = EXCLUDED.way_id, road_name = EXCLUDED.road_name,
                 category = EXCLUDED.category, status = EXCLUDED.status",
        )
        .bind(&r.vehicle_id)
        .bind(&r.plate)
        .bind(r.car_id)
        .bind(r.position_at)
        .bind(r.lat)
        .bind(r.lng)
        .bind(r.speed)
        .bind(r.limit_kmh)
        .bind(r.excess)
        .bind(r.over)
        .bind(r.way_id)
        .bind(&r.road_name)
        .bind(&r.category)
        .bind(&r.status)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE speeding.scan_state SET live_at = now()")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_five_kmh_wide_and_capped() {
        assert_eq!(bucket(0.0), 0);
        assert_eq!(bucket(4.9), 0);
        assert_eq!(bucket(72.0), 14);
        assert_eq!(bucket(400.0), HIST_BUCKETS - 1);
        assert_eq!(hist_literal(&[1, 0, 2]), "{1,0,2}");
    }

    #[test]
    fn cars_match_by_etit_id_then_unique_plate_digits() {
        let cars = vec![
            Car {
                id: 1,
                plate: "ف ج م 8567".into(),
                etit_id: "abc".into(),
            },
            Car {
                id: 2,
                plate: "5917 ف ج م".into(),
                etit_id: String::new(),
            },
            Car {
                id: 3,
                plate: "ق ق 1111".into(),
                etit_id: String::new(),
            },
            Car {
                id: 4,
                plate: "ر ر 1111".into(),
                etit_id: String::new(),
            },
        ];
        assert_eq!(car_for(&cars, "ABC", "").map(|c| c.id), Some(1));
        assert_eq!(car_for(&cars, "zzz", "ف ج م ٥٩١٧").map(|c| c.id), Some(2));
        assert_eq!(
            car_for(&cars, "zzz", "1111").map(|c| c.id),
            None,
            "ambiguous digits"
        );
        assert_eq!(car_for(&cars, "zzz", "").map(|c| c.id), None);
    }
}
