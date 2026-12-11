//! `/api/v1/speeding/*`. Reading is permission 3, like trip statistics (the
//! data names drivers and places); changing limits and rules is 4.

use actix_web::{web, HttpMessage, HttpRequest, HttpResponse};
use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;

use super::limits::{Category, Settings};
use super::store;
use crate::auth::permissions::AuthContext;
use crate::auth::JwtAuth;
use crate::errors::{AppError, AppResult};

pub const READ_PERMISSION: i32 = 3;
pub const WRITE_PERMISSION: i32 = 4;

pub fn configure(cfg: &mut web::ServiceConfig) {
    let read = || JwtAuth::at_least(READ_PERMISSION);
    let write = || JwtAuth::at_least(WRITE_PERMISSION);
    cfg.service(
        web::scope("/api/v1/speeding")
            .route("/status", web::get().to(status).wrap(read()))
            .route("/events", web::get().to(events).wrap(read()))
            .route("/summary", web::get().to(summary).wrap(read()))
            .route("/live", web::get().to(live).wrap(read()))
            .route("/roads", web::get().to(roads).wrap(read()))
            .route(
                "/roads/{way_id}/limit",
                web::put().to(set_road_limit).wrap(write()),
            )
            .route("/rules", web::get().to(get_rules).wrap(read()))
            .route("/rules", web::put().to(put_rules).wrap(write()))
            .route("/rescan", web::post().to(rescan).wrap(write())),
    );
}

fn caller(req: &HttpRequest, level: i32) -> AppResult<AuthContext> {
    let ctx = req
        .extensions()
        .get::<AuthContext>()
        .cloned()
        .ok_or(AppError::Unauthenticated)?;
    if !ctx.has_at_least(level) {
        return Err(AppError::Forbidden);
    }
    Ok(ctx)
}

fn db(e: impl std::fmt::Display) -> AppError {
    AppError::Internal(format!("speeding: {e}"))
}

enum Bind {
    Date(NaiveDate),
    Text(String),
    Int(i64),
    Float(f64),
}

/// Rows of `inner` as one JSON array.
async fn rows(pool: &PgPool, inner: &str, binds: Vec<Bind>) -> AppResult<Value> {
    let sql = format!("SELECT coalesce(json_agg(t), '[]'::json) FROM ({inner}) t");
    let mut q = sqlx::query_scalar::<_, Value>(&sql);
    for b in binds {
        q = match b {
            Bind::Date(d) => q.bind(d),
            Bind::Text(s) => q.bind(s),
            Bind::Int(i) => q.bind(i),
            Bind::Float(f) => q.bind(f),
        };
    }
    q.fetch_one(pool).await.map_err(db)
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

fn range(
    from: &Option<String>,
    to: &Option<String>,
    max_days: i64,
) -> AppResult<(NaiveDate, NaiveDate)> {
    let today = super::scan::cairo_today();
    let parse = |v: &Option<String>, name: &str, default: NaiveDate| -> AppResult<NaiveDate> {
        match v.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(default),
            Some(s) => NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .map_err(|_| AppError::BadRequest(format!("{name} must be YYYY-MM-DD"))),
        }
    };
    let to = parse(to, "to", today)?;
    let from = parse(from, "from", to - chrono::Duration::days(6))?;
    if from > to || (to - from).num_days() > max_days {
        return Err(AppError::BadRequest(format!(
            "from..to must be a range of at most {max_days} days"
        )));
    }
    Ok((from, to))
}

const CAIRO_TIME: &str = "'Africa/Cairo'";

#[derive(Deserialize)]
pub struct EventsQuery {
    from: Option<String>,
    to: Option<String>,
    plate: Option<String>,
    driver: Option<String>,
    /// The lowest severity to list: minor (all), moderate or severe.
    severity: Option<String>,
    limit: Option<i64>,
}

async fn events(
    pool: web::Data<PgPool>,
    req: HttpRequest,
    q: web::Query<EventsQuery>,
) -> AppResult<HttpResponse> {
    caller(&req, READ_PERMISSION)?;
    let (from, to) = range(&q.from, &q.to, 366)?;
    let mut binds = vec![Bind::Date(from), Bind::Date(to)];
    let mut w = vec!["e.day BETWEEN $1 AND $2".to_string()];
    filters(
        &mut w,
        &mut binds,
        q.plate.as_deref(),
        q.driver.as_deref(),
        "e.plate",
    )?;
    match q.severity.as_deref().unwrap_or("minor") {
        "minor" | "" => {}
        "moderate" => w.push("e.severity IN ('moderate', 'severe')".into()),
        "severe" => w.push("e.severity = 'severe'".into()),
        _ => {
            return Err(AppError::BadRequest(
                "severity is minor, moderate or severe".into(),
            ))
        }
    }
    let limit = q.limit.unwrap_or(500).clamp(1, 5000);
    let sql = format!(
        "SELECT e.id, e.plate, td.driver_name AS driver, td.driver_confidence, e.day,
                to_char(e.started_at AT TIME ZONE {CAIRO_TIME}, 'YYYY-MM-DD HH24:MI:SS') AS started,
                to_char(e.ended_at AT TIME ZONE {CAIRO_TIME}, 'HH24:MI:SS') AS ended,
                e.duration_secs, round(e.distance_km::numeric, 2) AS km, e.max_speed, e.avg_speed,
                e.limit_kmh, e.max_excess, e.severity, e.road_name, r.name_en AS road_name_en, r.ref AS road_ref,
                e.road_class, e.category, e.limit_source, e.urban, e.way_id, e.lat, e.lng
         FROM speeding.events e
         JOIN speeding.truck_days td ON td.vehicle_id = e.vehicle_id AND td.day = e.day
         LEFT JOIN speeding.roads r ON r.way_id = e.way_id
         WHERE {}
         ORDER BY e.started_at DESC LIMIT {limit}",
        w.join(" AND ")
    );
    Ok(HttpResponse::Ok().json(rows(&pool, &sql, binds).await?))
}

/// Plate (by its digits) and driver (part of the name) filters.
fn filters(
    w: &mut Vec<String>,
    binds: &mut Vec<Bind>,
    plate: Option<&str>,
    driver: Option<&str>,
    plate_col: &str,
) -> AppResult<()> {
    if let Some(p) = plate.map(str::trim).filter(|s| !s.is_empty()) {
        let d = digits(p);
        if d.is_empty() {
            return Err(AppError::BadRequest("plate needs its number".into()));
        }
        binds.push(Bind::Text(d));
        w.push(format!(
            "regexp_replace({plate_col}, '\\D', '', 'g') = ${}",
            binds.len()
        ));
    }
    if let Some(n) = driver.map(str::trim).filter(|s| !s.is_empty()) {
        binds.push(Bind::Text(format!("%{n}%")));
        w.push(format!("td.driver_name ILIKE ${}", binds.len()));
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct SummaryQuery {
    from: Option<String>,
    to: Option<String>,
    plate: Option<String>,
    driver: Option<String>,
    /// truck (default), driver, day or road.
    group_by: Option<String>,
}

/// The per-truck-day totals, grouped. Exposure-normalised: minutes over the
/// limit per hour moving, and events per 100 km, so a truck that drove more
/// is not ranked worse for it.
pub fn summary_sql(group_by: &str, wh: &str) -> Option<String> {
    let totals = "count(*) FILTER (WHERE td.moving_secs > 0) AS days_driven,
        round(sum(td.moving_km)::numeric) AS km,
        round(sum(td.moving_secs) / 3600.0, 1) AS hours_moving,
        round(sum(td.over_secs) / 60.0) AS minutes_over,
        round(100.0 * sum(td.over_secs) / nullif(sum(td.moving_secs), 0), 1) AS pct_time_over,
        round(sum(td.over_km)::numeric) AS km_over,
        sum(td.events) AS events, sum(td.minor) AS minor, sum(td.moderate) AS moderate, sum(td.severe) AS severe,
        round((100.0 * sum(td.events) / nullif(sum(td.moving_km), 0))::numeric, 2) AS events_per_100km,
        max(td.max_speed) AS top_speed";
    Some(match group_by {
        "truck" => format!(
            "SELECT td.plate, string_agg(DISTINCT td.driver_name, ', ') AS drivers, {totals}
             FROM speeding.truck_days td WHERE {wh} GROUP BY td.plate ORDER BY pct_time_over DESC NULLS LAST"
        ),
        "driver" => format!(
            "SELECT coalesce(td.driver_name, '(unknown)') AS driver, string_agg(DISTINCT td.plate, ', ') AS trucks,
                    count(*) FILTER (WHERE td.driver_confidence = 'low') AS low_confidence_days, {totals}
             FROM speeding.truck_days td WHERE {wh} GROUP BY 1 ORDER BY pct_time_over DESC NULLS LAST"
        ),
        "day" => format!(
            "SELECT td.day, count(DISTINCT td.vehicle_id) AS trucks, {totals}
             FROM speeding.truck_days td WHERE {wh} GROUP BY td.day ORDER BY td.day"
        ),
        "road" => format!(
            "SELECT e.way_id, max(e.road_name) AS road_name, max(r.name_en) AS road_name_en, max(r.ref) AS road_ref,
                    max(e.category) AS category, max(e.limit_kmh) AS limit_kmh, count(*) AS events,
                    count(*) FILTER (WHERE e.severity = 'severe') AS severe, count(DISTINCT e.vehicle_id) AS trucks,
                    max(e.max_speed) AS top_speed, round(avg(e.max_excess), 1) AS avg_peak_excess,
                    round(avg(e.lat)::numeric, 5) AS lat, round(avg(e.lng)::numeric, 5) AS lng
             FROM speeding.events e
             JOIN speeding.truck_days td ON td.vehicle_id = e.vehicle_id AND td.day = e.day
             LEFT JOIN speeding.roads r ON r.way_id = e.way_id
             WHERE {} GROUP BY e.way_id ORDER BY events DESC LIMIT 200",
            wh.replace("td.day", "e.day")
        ),
        _ => return None,
    })
}

async fn summary(
    pool: web::Data<PgPool>,
    req: HttpRequest,
    q: web::Query<SummaryQuery>,
) -> AppResult<HttpResponse> {
    caller(&req, READ_PERMISSION)?;
    let (from, to) = range(&q.from, &q.to, 366)?;
    let mut binds = vec![Bind::Date(from), Bind::Date(to)];
    let mut w = vec!["td.day BETWEEN $1 AND $2".to_string()];
    filters(
        &mut w,
        &mut binds,
        q.plate.as_deref(),
        q.driver.as_deref(),
        "td.plate",
    )?;
    let g = q.group_by.as_deref().unwrap_or("truck");
    let sql = summary_sql(g, &w.join(" AND "))
        .ok_or_else(|| AppError::BadRequest("group_by is truck, driver, day or road".into()))?;
    Ok(HttpResponse::Ok().json(json!({
        "from": from, "to": to, "group_by": g,
        "rows": rows(&pool, &sql, binds).await?,
    })))
}

pub const LIVE_SQL: &str =
    "SELECT l.plate, td.driver_name AS driver, l.speed, l.limit_kmh, l.excess, l.over,
        to_char(l.over_since AT TIME ZONE 'Africa/Cairo', 'HH24:MI') AS over_since,
        l.road_name, r.name_en AS road_name_en, l.category, l.status,
        to_char(l.position_at AT TIME ZONE 'Africa/Cairo', 'YYYY-MM-DD HH24:MI') AS position_at,
        l.lat, l.lng, coalesce(td.events, 0) AS events_today, coalesce(td.severe, 0) AS severe_today
     FROM speeding.live l
     LEFT JOIN speeding.truck_days td
            ON td.vehicle_id = l.vehicle_id AND td.day = (now() AT TIME ZONE 'Africa/Cairo')::date
     LEFT JOIN speeding.roads r ON r.way_id = l.way_id
     ORDER BY l.over DESC, l.excess DESC NULLS LAST, l.speed DESC";

async fn live(pool: web::Data<PgPool>, req: HttpRequest) -> AppResult<HttpResponse> {
    caller(&req, READ_PERMISSION)?;
    let checked: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT live_at FROM speeding.scan_state")
            .fetch_one(pool.get_ref())
            .await
            .map_err(db)?;
    Ok(HttpResponse::Ok().json(json!({
        "checked_at": checked,
        "trucks": rows(&pool, LIVE_SQL, vec![]).await?,
    })))
}

pub const STATUS_SQL: &str = "SELECT s.last_pass_at, s.last_pass_days, round(s.last_pass_work_secs::numeric, 1) AS last_pass_work_secs,
        s.backlog, s.live_at, s.last_error, s.last_error_at,
        (SELECT count(*) FROM speeding.truck_days) AS truck_days_scanned,
        (SELECT count(*) FROM speeding.truck_days WHERE stale) AS truck_days_stale,
        (SELECT min(day) FROM speeding.truck_days) AS first_day,
        (SELECT max(day) FROM speeding.truck_days) AS last_day,
        (SELECT count(*) FROM speeding.events) AS events,
        (SELECT count(*) FROM speeding.roads) AS roads
     FROM speeding.scan_state s";

async fn status(pool: web::Data<PgPool>, req: HttpRequest) -> AppResult<HttpResponse> {
    caller(&req, READ_PERMISSION)?;
    let v = rows(&pool, STATUS_SQL, vec![]).await?;
    Ok(HttpResponse::Ok().json(v.get(0).cloned().unwrap_or(Value::Null)))
}

#[derive(Deserialize)]
pub struct RoadsQuery {
    /// Part of the Arabic or English name, or the route number.
    q: Option<String>,
    lat: Option<f64>,
    lng: Option<f64>,
    radius_km: Option<f64>,
    category: Option<String>,
    way_id: Option<i64>,
    overridden: Option<bool>,
    limit: Option<i64>,
}

pub const ROAD_COLUMNS: &str = "r.way_id, r.name, r.name_en, r.ref, r.road_class, r.road_use, r.category, r.limit_kmh,
        r.limit_source, r.override_kmh, r.override_note, r.posted_kmh, r.truck_posted_kmh, r.density_min,
        r.density_max, r.mixed, r.samples, speeding.hist_pct(r.speed_hist, 0.5) AS p50_speed,
        speeding.hist_pct(r.speed_hist, 0.85) AS p85_speed, speeding.hist_pct(r.speed_hist, 0.95) AS p95_speed,
        round(r.lat::numeric, 5) AS lat, round(r.lng::numeric, 5) AS lng";

async fn roads(
    pool: web::Data<PgPool>,
    req: HttpRequest,
    q: web::Query<RoadsQuery>,
) -> AppResult<HttpResponse> {
    caller(&req, READ_PERMISSION)?;
    let mut binds = Vec::new();
    let mut w = vec!["true".to_string()];
    let mut order = "r.samples DESC".to_string();
    if let Some(t) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        binds.push(Bind::Text(format!("%{t}%")));
        let n = binds.len();
        w.push(format!(
            "(r.name ILIKE ${n} OR r.name_en ILIKE ${n} OR r.ref ILIKE ${n})"
        ));
    }
    if let Some(c) = q.category.as_deref().filter(|s| !s.is_empty()) {
        let c =
            Category::parse(c).ok_or_else(|| AppError::BadRequest("unknown category".into()))?;
        binds.push(Bind::Text(c.key().into()));
        w.push(format!("r.category = ${}", binds.len()));
    }
    if let Some(id) = q.way_id {
        binds.push(Bind::Int(id));
        w.push(format!("r.way_id = ${}", binds.len()));
    }
    if q.overridden == Some(true) {
        w.push("r.override_kmh IS NOT NULL".into());
    }
    if let (Some(lat), Some(lng)) = (q.lat, q.lng) {
        let km = q.radius_km.unwrap_or(1.0).clamp(0.05, 50.0);
        binds.push(Bind::Float(lat));
        let a = binds.len();
        binds.push(Bind::Float(lng));
        let b = binds.len();
        binds.push(Bind::Float(km));
        let k = binds.len();
        let dist = format!(
            "(111.2 * sqrt(power(r.lat - ${a}, 2) + power((r.lng - ${b}) * cos(radians(${a})), 2)))"
        );
        w.push(format!("{dist} <= ${k}"));
        order = dist;
    }
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let sql = format!(
        "SELECT {ROAD_COLUMNS} FROM speeding.roads r WHERE {} ORDER BY {order} LIMIT {limit}",
        w.join(" AND ")
    );
    Ok(HttpResponse::Ok().json(rows(&pool, &sql, binds).await?))
}

#[derive(Deserialize)]
pub struct RoadLimitBody {
    /// The road's truck limit in km/h; null removes the override.
    limit_kmh: Option<i16>,
    note: Option<String>,
}

async fn set_road_limit(
    pool: web::Data<PgPool>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<RoadLimitBody>,
) -> AppResult<HttpResponse> {
    let who = caller(&req, WRITE_PERMISSION)?;
    let way = path.into_inner();
    if let Some(k) = body.limit_kmh {
        if !(5..=140).contains(&k) {
            return Err(AppError::BadRequest("limit_kmh must be 5-140".into()));
        }
    }
    let note = body
        .note
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(300).collect::<String>());
    let r = sqlx::query(
        "UPDATE speeding.roads SET override_kmh = $2, override_note = CASE WHEN $2 IS NULL THEN NULL ELSE $3 END,
             override_by = CASE WHEN $2 IS NULL THEN NULL ELSE $4 END,
             override_at = CASE WHEN $2 IS NULL THEN NULL ELSE now() END
         WHERE way_id = $1",
    )
    .bind(way)
    .bind(body.limit_kmh)
    .bind(note)
    .bind(who.user_id)
    .execute(pool.get_ref())
    .await
    .map_err(db)?;
    if r.rows_affected() == 0 {
        return Err(AppError::NotFound("road".into()));
    }
    let (roads, days) = store::apply_rule_change(&pool, Some(way))
        .await
        .map_err(db)?;
    let road = rows(
        &pool,
        &format!("SELECT {ROAD_COLUMNS} FROM speeding.roads r WHERE r.way_id = $1"),
        vec![Bind::Int(way)],
    )
    .await?;
    Ok(HttpResponse::Ok().json(json!({
        "road": road.get(0).cloned().unwrap_or(Value::Null),
        "roads_updated": roads,
        "truck_days_to_rescan": days,
    })))
}

async fn rules_json(pool: &PgPool) -> AppResult<Value> {
    let limits = rows(
        pool,
        "SELECT category, limit_kmh, description, updated_at FROM speeding.limit_rules
         ORDER BY array_position(ARRAY['city','city_highway','highway','road','minor'], category)",
        vec![],
    )
    .await?;
    let settings = store::load_settings(pool).await.map_err(db)?;
    Ok(json!({ "limits": limits, "settings": settings }))
}

async fn get_rules(pool: web::Data<PgPool>, req: HttpRequest) -> AppResult<HttpResponse> {
    caller(&req, READ_PERMISSION)?;
    Ok(HttpResponse::Ok().json(rules_json(&pool).await?))
}

#[derive(Deserialize)]
pub struct RulesBody {
    /// Category → km/h, any subset.
    #[serde(default)]
    limits: std::collections::HashMap<String, i16>,
    /// Any subset of the settings.
    #[serde(default)]
    settings: Option<Value>,
}

async fn put_rules(
    pool: web::Data<PgPool>,
    req: HttpRequest,
    body: web::Json<RulesBody>,
) -> AppResult<HttpResponse> {
    let who = caller(&req, WRITE_PERMISSION)?;
    let mut changes = 0;
    let mut tx = pool.begin().await.map_err(db)?;
    for (k, v) in &body.limits {
        let c = Category::parse(k)
            .ok_or_else(|| AppError::BadRequest(format!("unknown category {k}")))?;
        if !(10..=140).contains(v) {
            return Err(AppError::BadRequest("limits must be 10-140 km/h".into()));
        }
        changes += sqlx::query(
            "UPDATE speeding.limit_rules SET limit_kmh = $2, updated_at = now(), updated_by = $3
             WHERE category = $1 AND limit_kmh <> $2",
        )
        .bind(c.key())
        .bind(v)
        .bind(who.user_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected();
    }
    if let Some(patch) = &body.settings {
        let current = store::load_settings(&pool).await.map_err(db)?;
        let mut merged = serde_json::to_value(&current).map_err(db)?;
        let (Some(m), Some(p)) = (merged.as_object_mut(), patch.as_object()) else {
            return Err(AppError::BadRequest("settings must be an object".into()));
        };
        for (k, v) in p {
            if !m.contains_key(k) {
                return Err(AppError::BadRequest(format!("unknown setting {k}")));
            }
            m.insert(k.clone(), v.clone());
        }
        let s: Settings =
            serde_json::from_value(merged).map_err(|e| AppError::BadRequest(e.to_string()))?;
        s.validate().map_err(AppError::BadRequest)?;
        if s != current {
            sqlx::query(
                "UPDATE speeding.settings SET urban_density = $1, grace_kmh = $2, min_event_secs = $3,
                     merge_gap_secs = $4, moderate_from_kmh = $5, severe_from_kmh = $6, max_match_metres = $7,
                     max_plausible_kmh = $8, updated_at = now(), updated_by = $9",
            )
            .bind(s.urban_density)
            .bind(s.grace_kmh)
            .bind(s.min_event_secs)
            .bind(s.merge_gap_secs)
            .bind(s.moderate_from_kmh)
            .bind(s.severe_from_kmh)
            .bind(s.max_match_metres)
            .bind(s.max_plausible_kmh)
            .bind(who.user_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            changes += 1;
        }
    }
    tx.commit().await.map_err(db)?;
    let (roads, days) = if changes > 0 {
        store::apply_rule_change(&pool, None).await.map_err(db)?
    } else {
        (0, 0)
    };
    Ok(HttpResponse::Ok().json(json!({
        "rules": rules_json(&pool).await?,
        "roads_updated": roads,
        "truck_days_to_rescan": days,
    })))
}

#[derive(Deserialize)]
pub struct RescanBody {
    from: Option<String>,
    to: Option<String>,
}

async fn rescan(
    pool: web::Data<PgPool>,
    req: HttpRequest,
    body: web::Json<RescanBody>,
) -> AppResult<HttpResponse> {
    caller(&req, WRITE_PERMISSION)?;
    let parse = |v: &Option<String>| -> AppResult<Option<NaiveDate>> {
        v.as_deref()
            .map(|s| NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d"))
            .transpose()
            .map_err(|_| AppError::BadRequest("dates are YYYY-MM-DD".into()))
    };
    let n = store::mark_stale(pool.get_ref(), parse(&body.from)?, parse(&body.to)?)
        .await
        .map_err(db)?;
    Ok(HttpResponse::Ok().json(json!({ "truck_days_to_rescan": n })))
}
