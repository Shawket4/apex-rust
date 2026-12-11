-- Speeding detection (owner's ask, 2026-12-11): every truck's GPS track is
-- map-matched through Valhalla, each road gets a truck speed limit from the
-- rules below, and runs above it become events.
--
-- Everything lives in its own schema. The GPS itself stays in etit-proxy's
-- SQLite store; only the results land here.

CREATE SCHEMA IF NOT EXISTS speeding;

-- The truck limit per road category (km/h). The scanner sorts every matched
-- road into one of these from its Valhalla class and density.
CREATE TABLE speeding.limit_rules (
    category    TEXT PRIMARY KEY
                CHECK (category IN ('city', 'city_highway', 'highway', 'road', 'minor')),
    limit_kmh   SMALLINT NOT NULL CHECK (limit_kmh BETWEEN 10 AND 140),
    description TEXT NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by  BIGINT
);
INSERT INTO speeding.limit_rules (category, limit_kmh, description) VALUES
    ('city',         40, 'Inside a city or town: any road there except a motorway or trunk road'),
    ('city_highway', 60, 'Motorway or trunk road inside a city, such as the Ring Road and the axes'),
    ('highway',      70, 'Motorway, trunk or primary road outside cities: desert, coastal and inter-city highways'),
    ('road',         60, 'Secondary and tertiary roads outside cities, highway ramps and the service roads beside highways'),
    ('minor',        40, 'Any other road outside cities: local, residential and unclassified roads, tracks');

-- One row of tunables.
CREATE TABLE speeding.settings (
    id                 BOOLEAN PRIMARY KEY DEFAULT true CHECK (id),
    -- Valhalla's road density (0-15) at or above which a road counts as city.
    urban_density      SMALLINT NOT NULL DEFAULT 8  CHECK (urban_density BETWEEN 0 AND 16),
    -- A point is over the limit at limit + grace or faster.
    grace_kmh          SMALLINT NOT NULL DEFAULT 5  CHECK (grace_kmh BETWEEN 0 AND 30),
    -- An event needs two points over the limit at least this far apart.
    min_event_secs     INT      NOT NULL DEFAULT 20 CHECK (min_event_secs BETWEEN 0 AND 3600),
    -- Over-limit points this close in time belong to the same event.
    merge_gap_secs     INT      NOT NULL DEFAULT 60 CHECK (merge_gap_secs BETWEEN 0 AND 3600),
    -- Severity from the peak excess over the limit (km/h).
    moderate_from_kmh  SMALLINT NOT NULL DEFAULT 10 CHECK (moderate_from_kmh BETWEEN 1 AND 100),
    severe_from_kmh    SMALLINT NOT NULL DEFAULT 20 CHECK (severe_from_kmh BETWEEN 1 AND 100),
    -- A point matched further than this from its road is not judged.
    max_match_metres   SMALLINT NOT NULL DEFAULT 40 CHECK (max_match_metres BETWEEN 5 AND 500),
    -- Faster than this is a GPS glitch, not driving.
    max_plausible_kmh  SMALLINT NOT NULL DEFAULT 140 CHECK (max_plausible_kmh BETWEEN 60 AND 250),
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by         BIGINT,
    CHECK (severe_from_kmh > moderate_from_kmh)
);
INSERT INTO speeding.settings DEFAULT VALUES;

-- The road model: one row per OSM way the fleet has driven, as Valhalla
-- describes it, with the truck limit the rules give it and the speeds our
-- trucks actually drove there.
CREATE TABLE speeding.roads (
    way_id            BIGINT PRIMARY KEY,
    name              TEXT,
    name_en           TEXT,
    ref               TEXT,
    road_class        TEXT NOT NULL,
    road_use          TEXT NOT NULL,
    density_min       SMALLINT NOT NULL,
    density_max       SMALLINT NOT NULL,
    -- OSM maxspeed (all vehicles) and maxspeed:hgv, as Valhalla serves them.
    posted_kmh        SMALLINT,
    truck_posted_kmh  SMALLINT,
    -- The limit for the road as a whole (its densest part decides city).
    category          TEXT NOT NULL,
    limit_kmh         SMALLINT NOT NULL,
    limit_source      TEXT NOT NULL CHECK (limit_source IN ('rule', 'posted', 'truck_posted', 'override')),
    -- Some edges in the city and some outside: points are judged per edge.
    mixed             BOOLEAN NOT NULL DEFAULT false,
    override_kmh      SMALLINT CHECK (override_kmh BETWEEN 5 AND 140),
    override_note     TEXT,
    override_by       BIGINT,
    override_at       TIMESTAMPTZ,
    -- Moving points of our trucks on this road, in 5 km/h buckets (0-4, 5-9,
    -- ... 145+), counted once per finished truck-day.
    samples           BIGINT NOT NULL DEFAULT 0,
    speed_hist        INT[] NOT NULL DEFAULT array_fill(0, ARRAY[30]),
    lat               DOUBLE PRECISION,
    lng               DOUBLE PRECISION,
    first_seen        TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen         TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX roads_name_idx ON speeding.roads (name);
CREATE INDEX roads_category_idx ON speeding.roads (category);

-- One row per truck per Cairo day: what was scanned and how it went.
CREATE TABLE speeding.truck_days (
    vehicle_id         TEXT NOT NULL,
    day                DATE NOT NULL,
    plate              TEXT NOT NULL,
    car_id             BIGINT,
    -- history_days.fetched_at of the row this scan read; a newer one rescans.
    source_fetched_at  TEXT NOT NULL,
    -- Set when rules, settings or an override changed after this scan.
    stale              BOOLEAN NOT NULL DEFAULT false,
    points             INT NOT NULL,
    moving_points      INT NOT NULL,
    judged_points      INT NOT NULL,
    unmatched_points   INT NOT NULL,
    moving_secs        INT NOT NULL,
    over_secs          INT NOT NULL,
    moving_km          REAL NOT NULL,
    over_km            REAL NOT NULL,
    events             INT NOT NULL,
    minor              INT NOT NULL,
    moderate           INT NOT NULL,
    severe             INT NOT NULL,
    max_speed          SMALLINT,
    max_excess         SMALLINT,
    roads_counted      BOOLEAN NOT NULL DEFAULT false,
    -- The roads (OSM ways) driven, so changing one road's limit rescans
    -- only the days that used it.
    way_ids            BIGINT[] NOT NULL DEFAULT '{}',
    driver_id          BIGINT,
    driver_name        TEXT,
    driver_confidence  TEXT,
    scanned_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (vehicle_id, day)
);
CREATE INDEX truck_days_day_idx ON speeding.truck_days (day);
CREATE INDEX truck_days_stale_idx ON speeding.truck_days (day DESC) WHERE stale;
CREATE INDEX truck_days_ways_idx ON speeding.truck_days USING gin (way_ids);

-- A run above the limit.
CREATE TABLE speeding.events (
    id             BIGSERIAL PRIMARY KEY,
    vehicle_id     TEXT NOT NULL,
    day            DATE NOT NULL,
    plate          TEXT NOT NULL,
    car_id         BIGINT,
    started_at     TIMESTAMPTZ NOT NULL,
    ended_at       TIMESTAMPTZ NOT NULL,
    duration_secs  INT NOT NULL,
    distance_km    REAL NOT NULL,
    points         INT NOT NULL,
    max_speed      SMALLINT NOT NULL,
    avg_speed      SMALLINT NOT NULL,
    -- At the peak: the point furthest over its limit.
    limit_kmh      SMALLINT NOT NULL,
    max_excess     SMALLINT NOT NULL,
    severity       TEXT NOT NULL CHECK (severity IN ('minor', 'moderate', 'severe')),
    way_id         BIGINT,
    road_name      TEXT,
    road_class     TEXT,
    category       TEXT NOT NULL,
    limit_source   TEXT NOT NULL,
    urban          BOOLEAN NOT NULL,
    lat            DOUBLE PRECISION NOT NULL,
    lng            DOUBLE PRECISION NOT NULL,
    FOREIGN KEY (vehicle_id, day) REFERENCES speeding.truck_days (vehicle_id, day) ON DELETE CASCADE
);
CREATE INDEX events_day_idx ON speeding.events (day);
CREATE INDEX events_vehicle_day_idx ON speeding.events (vehicle_id, day);
CREATE INDEX events_way_idx ON speeding.events (way_id);

-- Every truck now: its last live position judged against the road it is on.
CREATE TABLE speeding.live (
    vehicle_id   TEXT PRIMARY KEY,
    plate        TEXT NOT NULL,
    car_id       BIGINT,
    position_at  TIMESTAMPTZ,
    checked_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    lat          DOUBLE PRECISION,
    lng          DOUBLE PRECISION,
    speed        SMALLINT NOT NULL DEFAULT 0,
    limit_kmh    SMALLINT,
    excess       SMALLINT,
    over         BOOLEAN NOT NULL DEFAULT false,
    over_since   TIMESTAMPTZ,
    way_id       BIGINT,
    road_name    TEXT,
    category     TEXT,
    status       TEXT NOT NULL DEFAULT ''
);

-- The scanner's own progress, for the status route and the MCP.
CREATE TABLE speeding.scan_state (
    id                  BOOLEAN PRIMARY KEY DEFAULT true CHECK (id),
    watermark           TEXT NOT NULL DEFAULT '',
    last_pass_at        TIMESTAMPTZ,
    last_pass_days      INT NOT NULL DEFAULT 0,
    last_pass_work_secs REAL NOT NULL DEFAULT 0,
    backlog             INT NOT NULL DEFAULT 0,
    live_at             TIMESTAMPTZ,
    last_error          TEXT,
    last_error_at       TIMESTAMPTZ
);
INSERT INTO speeding.scan_state DEFAULT VALUES;

-- The q-quantile (0..1) of a 5 km/h histogram, as the bucket's middle speed.
CREATE FUNCTION speeding.hist_pct(hist INT[], q DOUBLE PRECISION) RETURNS SMALLINT
LANGUAGE sql IMMUTABLE AS $$
    WITH b AS (
        SELECT i, h, sum(h) OVER (ORDER BY i) AS cum, sum(h) OVER () AS total
        FROM unnest(hist) WITH ORDINALITY AS x(h, i)
    )
    SELECT ((min(i) - 1) * 5 + 2)::smallint FROM b WHERE total > 0 AND cum >= q * total
$$;

-- Who drove a car on a day, from FalconGo's receipts: that day's (high when
-- one driver, medium when several), else the nearest receipt within 7 days
-- (medium within 2, low beyond), else the car's assigned driver (low).
-- plpgsql so creating it does not depend on FalconGo's table shapes; they are
-- only read when it is called.
CREATE FUNCTION speeding.driver_on(p_car_id BIGINT, p_day DATE)
RETURNS TABLE (driver_id BIGINT, driver_name TEXT, confidence TEXT)
LANGUAGE plpgsql STABLE AS $$
#variable_conflict use_column
BEGIN
    IF p_car_id IS NULL OR p_day IS NULL THEN
        RETURN;
    END IF;
    RETURN QUERY
    WITH t AS (
        SELECT tr.driver_id::bigint AS did, tr.driver_name AS dname, left(tr.date, 10)::date AS d
        FROM public.trips tr
        WHERE tr.car_id = p_car_id AND tr.deleted_at IS NULL
          AND tr.date ~ '^\d{4}-\d{2}-\d{2}'
          AND left(tr.date, 10)::date BETWEEN p_day - 7 AND p_day + 7
    ),
    same AS (
        SELECT t.did, max(t.dname) AS dname, count(*) AS n FROM t WHERE t.d = p_day GROUP BY t.did
    ),
    pick AS (
        (SELECT s.did, s.dname,
                CASE WHEN (SELECT count(*) FROM same) = 1 THEN 'high' ELSE 'medium' END AS conf, 1 AS pri
         FROM same s ORDER BY s.n DESC, s.did LIMIT 1)
        UNION ALL
        (SELECT t.did, t.dname, CASE WHEN abs(t.d - p_day) <= 2 THEN 'medium' ELSE 'low' END, 2
         FROM t ORDER BY abs(t.d - p_day), t.d DESC LIMIT 1)
        UNION ALL
        (SELECT c.driver_id::bigint, NULL::text, 'low', 3 FROM public.cars c
         WHERE c.id = p_car_id AND c.driver_id IS NOT NULL)
    )
    SELECT p.did, coalesce(dr.name, p.dname)::text, p.conf::text
    FROM pick p LEFT JOIN public.drivers dr ON dr.id = p.did
    ORDER BY p.pri LIMIT 1;
END
$$;

-- apex-mcp reads these through its own read-only role, when it exists.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'apex_mcp_ro') THEN
        GRANT USAGE ON SCHEMA speeding TO apex_mcp_ro;
        GRANT SELECT ON ALL TABLES IN SCHEMA speeding TO apex_mcp_ro;
        ALTER DEFAULT PRIVILEGES IN SCHEMA speeding GRANT SELECT ON TABLES TO apex_mcp_ro;
    END IF;
END $$;
