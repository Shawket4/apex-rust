//! Speeding detection end to end: a real Postgres, a GPS store laid out like
//! etit-proxy's, and a stand-in Valhalla that puts points west of 31.99°E on
//! a rural trunk road (limit 70) and east of it on a city street (limit 40).

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use actix_web::{test, web, App, HttpResponse, HttpServer};
use chrono::{Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Africa::Cairo;
use rusqlite::Connection;
use serde_json::{json, Value};
use sqlx::PgPool;

use apex::speeding::scan::{cairo_today, Scanner};
use apex::speeding::{live, store, SpeedingConfig};

const CITY_FROM_LNG: f64 = 31.99;

async fn db(name: &str) -> PgPool {
    support::init();
    let pool = support::fresh_db(name).await;
    apex::boot::run_banksms_migrations(&pool)
        .await
        .expect("migrations");
    sqlx::raw_sql(
        "ALTER TABLE cars ADD COLUMN driver_id INTEGER;
         INSERT INTO drivers (id, name) VALUES (1, 'أحمد'), (2, 'محمود');
         INSERT INTO cars (id, car_no_plate, etit_car_id, driver_id)
         VALUES (1, 'ق ط ر 1234', 'etit-1', 2), (2, 'ع ب ج 5678', '', NULL);",
    )
    .execute(&pool)
    .await
    .expect("seed");
    pool
}

/// A stand-in Valhalla `trace_attributes`; counts its calls.
async fn fake_valhalla(calls: Arc<AtomicUsize>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = HttpServer::new(move || {
        let calls = calls.clone();
        App::new().route(
            "/trace_attributes",
            web::post().to(move |body: web::Json<Value>| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let matched: Vec<Value> = body["shape"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| {
                            let city = p["lon"].as_f64().unwrap() >= CITY_FROM_LNG;
                            json!({ "type": "matched", "edge_index": if city { 1 } else { 0 }, "distance_from_trace_point": 3.0 })
                        })
                        .collect();
                    HttpResponse::Ok().json(json!({
                        "edges": [
                            { "way_id": 1001, "names": ["33", "طريق السويس"], "road_class": "trunk", "use": "road",
                              "density": 1, "speed_limit": 100 },
                            { "way_id": 2002, "names": ["شارع جسر السويس"], "road_class": "primary", "use": "road",
                              "density": 12 }
                        ],
                        "matched_points": matched,
                    }))
                }
            }),
        )
    })
    .listen(listener)
    .unwrap()
    .run();
    tokio::spawn(server);
    format!("http://127.0.0.1:{port}")
}

/// A day's drive from 08:00 Cairo, points 20 s apart: parked, 12 points at
/// 90 on the trunk road, 6 at 72, then 8 at 62 and 5 at 30 in the city.
fn drive(day: NaiveDate) -> Value {
    let start = Cairo
        .from_local_datetime(&day.and_hms_opt(8, 0, 0).unwrap())
        .unwrap()
        .with_timezone(&Utc);
    let mut pts = Vec::new();
    let mut t = start;
    let mut lng = 31.90;
    let mut push = |speed: f64, lng: f64, t: &mut chrono::DateTime<Utc>| {
        pts.push(json!({ "lat": 30.0, "lng": lng, "timestamp": t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                         "speed": speed, "speedLimit": 60 }));
        *t += Duration::seconds(20);
    };
    // 1° of longitude is 96.4 km at 30°N.
    let step = |kmh: f64| kmh * 20.0 / 3600.0 / 96.4;
    for _ in 0..10 {
        push(0.0, lng, &mut t);
    }
    for _ in 0..12 {
        lng += step(90.0);
        push(90.0, lng, &mut t);
    }
    for _ in 0..6 {
        lng += step(72.0);
        push(72.0, lng, &mut t);
    }
    lng = CITY_FROM_LNG + 0.001;
    for _ in 0..8 {
        lng += step(62.0);
        push(62.0, lng, &mut t);
    }
    for _ in 0..5 {
        lng += step(30.0);
        push(30.0, lng, &mut t);
    }
    Value::Array(pts)
}

fn gps_store(path: &std::path::Path) -> Connection {
    let c = Connection::open(path).unwrap();
    c.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE vehicles (id TEXT PRIMARY KEY, codename TEXT NOT NULL, plate TEXT NOT NULL DEFAULT '',
             speed_limit INTEGER NOT NULL DEFAULT 0, online INTEGER NOT NULL DEFAULT 0, speed INTEGER NOT NULL DEFAULT 0,
             status INTEGER NOT NULL DEFAULT 0, status_label TEXT NOT NULL DEFAULT '', last_location_at TEXT,
             extra_json TEXT NOT NULL DEFAULT '{}', refreshed_at TEXT NOT NULL, lat REAL, lng REAL);
         CREATE TABLE history_days (vehicle_id TEXT NOT NULL, day_local TEXT NOT NULL, fetched_at TEXT NOT NULL,
             point_count INTEGER NOT NULL, points_json TEXT NOT NULL, geometry TEXT NOT NULL, is_hot INTEGER NOT NULL DEFAULT 0,
             stops_json TEXT NOT NULL DEFAULT '[]', sensors_json TEXT NOT NULL DEFAULT '[]',
             PRIMARY KEY (vehicle_id, day_local));
         CREATE INDEX idx_history_fetched ON history_days(fetched_at);
         INSERT INTO vehicles (id, codename, plate, refreshed_at) VALUES
             ('etit-1', 'x/ق ط ر 1234', 'ق ط ر 1234', '2026-01-01T00:00:00+00:00'),
             ('etit-9', 'y/ف ل ص 9999', 'ف ل ص 9999', '2026-01-01T00:00:00+00:00');",
    )
    .unwrap();
    c
}

fn put_day(c: &Connection, vehicle: &str, day: NaiveDate, pts: &Value, fetched: &str) {
    c.execute(
        "INSERT INTO history_days (vehicle_id, day_local, fetched_at, point_count, points_json, geometry)
         VALUES (?1, ?2, ?3, ?4, ?5, '') ON CONFLICT (vehicle_id, day_local) DO UPDATE SET
             fetched_at = excluded.fetched_at, points_json = excluded.points_json",
        rusqlite::params![vehicle, day.to_string(), fetched, pts.as_array().unwrap().len() as i64, pts.to_string()],
    )
    .unwrap();
}

fn config(gps: &std::path::Path, valhalla: &str) -> SpeedingConfig {
    SpeedingConfig {
        enabled: true,
        etit_db_path: gps.to_string_lossy().into_owned(),
        valhalla_url: valhalla.to_string(),
        road_names_path: None,
        duty: 1.0,
        scan_every_secs: 600,
        pass_budget_secs: 300,
        live_every_secs: 60,
        backfill_from: NaiveDate::from_ymd_opt(2025, 4, 17).unwrap(),
        alert_excess_kmh: 30,
        alert_cooldown_mins: 30,
        alert_topic: String::new(),
    }
}

async fn events(
    pool: &PgPool,
    vehicle: &str,
    day: NaiveDate,
) -> Vec<(String, String, i16, i16, i16)> {
    sqlx::query_as(
        "SELECT category, severity, limit_kmh, max_speed, max_excess FROM speeding.events
         WHERE vehicle_id = $1 AND day = $2 ORDER BY started_at",
    )
    .bind(vehicle)
    .bind(day)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Send a request with a token at `permission`; the status and JSON body.
macro_rules! call {
    ($app:expr, $req:expr, $permission:expr) => {{
        let req = $req
            .insert_header((
                "Authorization",
                format!("Bearer {}", support::token_with_permission(7, $permission)),
            ))
            .to_request();
        // The auth middleware answers a refusal as an error, not a response.
        match test::try_call_service($app, req).await {
            Ok(res) => {
                let status = res.status().as_u16();
                let body = test::read_body(res).await;
                (
                    status,
                    serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
                )
            }
            Err(e) => (e.as_response_error().status_code().as_u16(), Value::Null),
        }
    }};
}

#[tokio::test]
async fn scans_judges_attributes_and_rescans() {
    let pool = db("speeding_scan").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let valhalla = fake_valhalla(calls.clone()).await;
    let dir = tempfile_dir("scan");
    let gps_path = dir.join("etit.db");
    let gps = gps_store(&gps_path);

    let today = cairo_today();
    let day = today - Duration::days(10);
    sqlx::query("INSERT INTO trips (car_id, driver_id, car_no_plate, driver_name, date) VALUES (1, 1, 'ق ط ر 1234', 'أحمد', $1)")
        .bind(day.to_string())
        .execute(&pool)
        .await
        .unwrap();
    put_day(
        &gps,
        "etit-1",
        day,
        &drive(day),
        "2026-01-01T00:00:00+00:00",
    );
    put_day(
        &gps,
        "etit-1",
        today,
        &drive(today),
        "2026-01-02T00:00:00+00:00",
    );
    put_day(
        &gps,
        "etit-9",
        day,
        &json!([{"lat": 30.0, "lng": 31.5, "timestamp": "2026-01-01T06:00:00Z", "speed": 0}]),
        "2026-01-01T00:00:01+00:00",
    );

    let mut scanner = Scanner::new(pool.clone(), config(&gps_path, &valhalla));
    let r = scanner.pass().await.expect("pass");
    assert_eq!(r.days, 3, "{r:?}");
    assert_eq!(r.backlog, 0);

    // Over 90 on the trunk road (70) and 62 in the city (40): two events.
    let ev = events(&pool, "etit-1", day).await;
    assert_eq!(
        ev,
        vec![
            ("highway".into(), "severe".into(), 70, 90, 20),
            ("city".into(), "severe".into(), 40, 62, 22),
        ]
    );
    let td: (
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
        i32,
        i32,
        bool,
    ) = sqlx::query_as(
        "SELECT plate, car_id, driver_name, driver_confidence, events, judged_points, roads_counted
         FROM speeding.truck_days WHERE vehicle_id = 'etit-1' AND day = $1",
    )
    .bind(day)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        td,
        (
            "ق ط ر 1234".into(),
            Some(1),
            Some("أحمد".into()),
            Some("high".into()),
            2,
            31,
            true
        )
    );
    // Today: no receipt within a week, so the car's assigned driver, low.
    let today_driver: (Option<String>, Option<String>, bool) = sqlx::query_as(
        "SELECT driver_name, driver_confidence, roads_counted FROM speeding.truck_days WHERE vehicle_id = 'etit-1' AND day = $1",
    )
    .bind(today)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        today_driver,
        (Some("محمود".into()), Some("low".into()), false)
    );

    // The road model: the posted 100 is above the truck rule, so 70 stands;
    // speeds counted once, from the settled day only.
    type Road = (
        i64,
        String,
        i16,
        String,
        i64,
        Option<String>,
        Option<String>,
    );
    let roads: Vec<Road> = sqlx::query_as(
        "SELECT way_id, category, limit_kmh, limit_source, samples, name, ref FROM speeding.roads ORDER BY way_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        roads,
        vec![
            (
                1001,
                "highway".into(),
                70,
                "rule".into(),
                18,
                Some("طريق السويس".into()),
                Some("33".into())
            ),
            (
                2002,
                "city".into(),
                40,
                "rule".into(),
                13,
                Some("شارع جسر السويس".into()),
                None
            ),
        ]
    );
    let p50: i16 = sqlx::query_scalar(
        "SELECT speeding.hist_pct(speed_hist, 0.5) FROM speeding.roads WHERE way_id = 1001",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(p50, 92, "12 of 18 points at 90: the 90-94 bucket");

    // Nothing changed: nothing is rescanned and Valhalla is not called.
    let before = calls.load(Ordering::SeqCst);
    assert_eq!(scanner.pass().await.unwrap().days, 0);
    assert_eq!(calls.load(Ordering::SeqCst), before);

    // etit-proxy rewrites today's row: only that day is scanned again.
    put_day(
        &gps,
        "etit-1",
        today,
        &drive(today),
        "2026-01-03T00:00:00+00:00",
    );
    assert_eq!(scanner.pass().await.unwrap().days, 1);

    // The API.
    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(pool.clone()))
            .configure(apex::speeding::handlers::configure),
    )
    .await;
    let range = format!("from={day}&to={today}");
    let (s, body) = call!(
        &app,
        test::TestRequest::get().uri(&format!("/api/v1/speeding/events?{range}")),
        1
    );
    assert_eq!(s, 403, "{body}");
    let (s, body) = call!(
        &app,
        test::TestRequest::get().uri(&format!("/api/v1/speeding/events?{range}&plate=1234")),
        3
    );
    assert_eq!(s, 200, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 4);
    assert_eq!(body[0]["driver"], "محمود");
    let (_, body) = call!(
        &app,
        test::TestRequest::get().uri(&format!("/api/v1/speeding/summary?{range}&group_by=driver")),
        3
    );
    let rows = body["rows"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|r| r["driver"] == "أحمد" && r["events"] == 2),
        "{body}"
    );
    let (_, body) = call!(
        &app,
        test::TestRequest::get().uri("/api/v1/speeding/roads?q=%D8%AC%D8%B3%D8%B1"),
        3
    );
    assert_eq!(body[0]["way_id"], 2002, "{body}");
    let (_, body) = call!(
        &app,
        test::TestRequest::get().uri("/api/v1/speeding/status"),
        3
    );
    assert_eq!(body["truck_days_scanned"], 3, "{body}");

    // The owner raises the city street to 70: only days that drove it are
    // rescanned, and its event goes; its speeds are not counted twice.
    let (s, _) = call!(
        &app,
        test::TestRequest::put()
            .uri("/api/v1/speeding/roads/2002/limit")
            .set_json(json!({"limit_kmh": 70})),
        3
    );
    assert_eq!(s, 403);
    let (s, body) = call!(
        &app,
        test::TestRequest::put()
            .uri("/api/v1/speeding/roads/2002/limit")
            .set_json(json!({"limit_kmh": 70, "note": "wide road"})),
        4
    );
    assert_eq!(s, 200, "{body}");
    assert_eq!(
        body["truck_days_to_rescan"], 2,
        "the etit-9 day never drove it"
    );
    assert_eq!(body["road"]["limit_source"], "override");
    assert_eq!(scanner.pass().await.unwrap().days, 2);
    let ev = events(&pool, "etit-1", day).await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].0, "highway");
    let samples: i64 = sqlx::query_scalar("SELECT samples FROM speeding.roads WHERE way_id = 2002")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(samples, 13);

    // A rule change rescans everything.
    let (s, body) = call!(
        &app,
        test::TestRequest::put()
            .uri("/api/v1/speeding/rules")
            .set_json(json!({"limits": {"highway": 90}, "settings": {"grace_kmh": 3}})),
        4
    );
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["truck_days_to_rescan"], 3);
    let (s, _) = call!(
        &app,
        test::TestRequest::put()
            .uri("/api/v1/speeding/rules")
            .set_json(json!({"settings": {"grace": 3}})),
        4
    );
    assert_eq!(s, 400, "unknown setting");
    assert_eq!(scanner.pass().await.unwrap().days, 3);
    assert!(
        events(&pool, "etit-1", day).await.is_empty(),
        "90 on a 90 road is not speeding"
    );
    let (_, body) = call!(
        &app,
        test::TestRequest::put()
            .uri("/api/v1/speeding/rules")
            .set_json(json!({"limits": {"highway": 70}})),
        4
    );
    assert_eq!(body["rules"]["settings"]["grace_kmh"], 3);

    // Live: a truck at 95 on the trunk road, seen twice a minute apart.
    let now = Utc::now();
    let mut trails = std::collections::HashMap::new();
    let rules = store::load_rules(&pool).await.unwrap();
    for (i, lng) in [31.92, 31.93].iter().enumerate() {
        let at = now - Duration::seconds(60 - 60 * i as i64);
        gps.execute(
            "UPDATE vehicles SET lat = 30.0, lng = ?1, speed = 95, last_location_at = ?2 WHERE id = 'etit-1'",
            rusqlite::params![lng, at.to_rfc3339()],
        )
        .unwrap();
        live::tick(&scanner, &rules, &mut trails).await.unwrap();
    }
    let live: (bool, Option<i16>, Option<i16>, String, bool) = sqlx::query_as(
        "SELECT over, limit_kmh, excess, status, over_since IS NOT NULL FROM speeding.live WHERE vehicle_id = 'etit-1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        live,
        (true, Some(70), Some(25), "over the limit".into(), true)
    );
    let (_, body) = call!(
        &app,
        test::TestRequest::get().uri("/api/v1/speeding/live"),
        3
    );
    assert_eq!(body["trucks"][0]["plate"], "ق ط ر 1234", "{body}");
    assert_eq!(body["trucks"][1]["status"], "no position");
}

fn tempfile_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("apex-speeding-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A pass loads the rules once. A change landing while it runs must not be
/// overwritten by that pass's saves (seen live: roads kept the old limit).
#[actix_web::test]
async fn a_rule_change_during_a_pass_is_not_overwritten() {
    let pool = db("speeding_race").await;
    let before = store::load_rules(&pool).await.unwrap();
    sqlx::query("UPDATE speeding.limit_rules SET limit_kmh = 90 WHERE category = 'highway'")
        .execute(&pool)
        .await
        .unwrap();
    store::apply_rule_change(&pool, None).await.unwrap();

    let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let scan = |rules_note: &str| store::DayScan {
        vehicle_id: "etit-1".into(),
        day,
        plate: rules_note.into(),
        car_id: Some(1),
        source_fetched_at: "2026-12-02T00:00:00Z".into(),
        totals: Default::default(),
        events: vec![],
        roads: vec![],
        count_roads: false,
    };
    // Judged with the old rules: refused, nothing stored.
    assert!(!store::save_day(&pool, &before, &scan("old")).await.unwrap());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM speeding.truck_days")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
    // Re-read: stored.
    let after = store::load_rules(&pool).await.unwrap();
    assert_eq!(after.version, before.version + 1);
    assert_eq!(after.limits[&apex::speeding::limits::Category::Highway], 90);
    assert!(store::save_day(&pool, &after, &scan("new")).await.unwrap());
}

/// A local run on a copy of the real GPS store and the real Valhalla, kept
/// out of CI. The directory holds `etit.db` (a sample of etit-proxy's store)
/// and `seed.csv` (drivers `id,name`, then `===CARS` and cars
/// `id,plate,etit_car_id,driver_id`, then `===TRIPS` and trips
/// `car_id,driver_id,date`). The database `speeding_sample` is left behind
/// to be queried.
///
/// SPEEDING_SAMPLE_DIR=… SPEEDING_SAMPLE_VALHALLA=http://127.0.0.1:18002 \
///   cargo test --test speeding sample_run -- --ignored --nocapture
#[actix_web::test]
#[ignore]
async fn sample_run() {
    let dir = std::path::PathBuf::from(
        std::env::var("SPEEDING_SAMPLE_DIR").expect("SPEEDING_SAMPLE_DIR"),
    );
    let valhalla = std::env::var("SPEEDING_SAMPLE_VALHALLA").expect("SPEEDING_SAMPLE_VALHALLA");
    support::init();
    let pool = support::fresh_db("speeding_sample").await;
    apex::boot::run_banksms_migrations(&pool)
        .await
        .expect("migrations");
    sqlx::raw_sql("ALTER TABLE cars ADD COLUMN driver_id INTEGER")
        .execute(&pool)
        .await
        .unwrap();

    let seed = std::fs::read_to_string(dir.join("seed.csv")).expect("seed.csv");
    let (drivers, rest) = seed.split_once("===CARS\n").expect("===CARS");
    let (cars, trips) = rest.split_once("===TRIPS\n").expect("===TRIPS");
    let mut conn = pool.acquire().await.unwrap();
    for (sql, rows) in [
        ("COPY drivers (id, name) FROM STDIN WITH CSV", drivers),
        (
            "COPY cars (id, car_no_plate, etit_car_id, driver_id) FROM STDIN WITH CSV",
            cars,
        ),
        (
            "COPY trips (car_id, driver_id, date) FROM STDIN WITH CSV",
            trips,
        ),
    ] {
        let mut copy = conn.copy_in_raw(sql).await.unwrap();
        copy.send(rows.as_bytes()).await.unwrap();
        copy.finish().await.unwrap();
    }
    drop(conn);

    let mut cfg = config(&dir.join("etit.db"), &valhalla);
    cfg.duty = std::env::var("SPEEDING_SAMPLE_DUTY")
        .ok()
        .and_then(|d| d.parse().ok())
        .unwrap_or(0.25);
    cfg.pass_budget_secs = 600;
    cfg.road_names_path = std::env::var("SPEEDING_ROAD_NAMES").ok();
    let mut scanner = Scanner::new(pool.clone(), cfg);
    let started = std::time::Instant::now();
    loop {
        let r = scanner.pass().await.expect("pass");
        println!(
            "pass: {} day(s), {} event(s), {} Valhalla call(s), {:.1}s work, {} left ({:.0}s in)",
            r.days,
            r.events,
            r.valhalla_calls,
            r.work_secs,
            r.backlog,
            started.elapsed().as_secs_f64()
        );
        if r.backlog == 0 {
            break;
        }
    }
    let rules = store::load_rules(&pool).await.unwrap();
    let mut trails = Default::default();
    let n = live::tick(&scanner, &rules, &mut trails)
        .await
        .expect("live tick");
    println!("live: {n} truck(s)");
}
