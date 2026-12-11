# Speeding detection — operations

`src/speeding`. A scanner and a live check run beside the server (not during a bank-SMS
cutover). They read etit-proxy's GPS store read-only, match tracks to roads with the local
Valhalla, and write the `speeding` schema. apex-mcp reads that schema (`speeding`,
`speeding_now`, `road_speed_limits`).

## How a point is judged

1. Only moving points (≥ 5 km/h) go to Valhalla `trace_attributes` (`map_snap`, timestamps,
   300-point chunks overlapping by 10). A refused chunk is halved down to 8 points; a Valhalla
   outage fails the pass and the day is retried later.
2. A match further than `max_match_metres` (40) from the GPS point is not judged.
3. Short snaps onto ramps, turn channels or service roads beside a main road are put back on
   the main road (`scan::settle`: runs of at most 90 s, main-road point within 60 s, never
   lowering a limit). Desert highways run beside frontage roads, and without this the frontage
   road's lower limit makes false severe events.
4. The limit: the office override for the OSM way if any; otherwise the category rule, capped
   by a lower posted limit (`maxspeed`, or a truck one). Posted limits under 20, or under 40 on a
   motorway, trunk or primary road, are ignored: they come from toll and checkpoint plazas tagged
   over a longer way (a 20 on the Cairo–Suez road near Suez, driven at a median 47).

| category | roads | default |
|---|---|---|
| `city` | everything in a city or town except a motorway or trunk | 40 |
| `city_highway` | motorway or trunk in a city (Ring Road, the axes) | 60 |
| `highway` | motorway, trunk or primary outside cities | 70 |
| `road` | secondary and tertiary outside cities, ramps, frontage roads | 60 |
| `minor` | other rural roads | 40 |

"In a city" is Valhalla's edge density ≥ `urban_density` (8). The Ring Road reads 13–15 and the
desert roads 0–6. Out of town a primary counts as a highway because the desert roads switch
between motorway and primary from one OSM section to the next.

5. An event is consecutive points at or over limit + `grace_kmh` (5) and at most
   `max_plausible_kmh` (140), at least 2 points and `min_event_secs` (20) long. Under-limit dips
   shorter than `merge_gap_secs` (60) do not split it. Severity comes from the peak excess:
   under 10 is minor, 10 or more moderate, 20 or more severe. A gap of over 180 s between
   fixes counts no time or distance.

## Throttling

The VPS has 2 cores. The scanner takes one truck-day at a time, then rests 3× the time it
worked, so it averages `SPEEDING_DUTY` (0.25) of a core, and the Valhalla time counts as work.
A pass stops after `SPEEDING_PASS_BUDGET_SECS` (300 s) of work. While a backlog remains the
next pass starts 30 s later; otherwise every `SPEEDING_SCAN_EVERY_SECS` (600 s).

Each pass reads:
- rows etit-proxy rewrote since the watermark (`history_days.fetched_at`, by its index): recent
  days and days already scanned. The watermark moves only once all of them are stored.
- the backlog, newest first: days never scanned or marked stale. The keys come from the
  table's covering primary-key index, so the large JSON pages are not read.

The first pass starts the watermark at the newest write, so the whole history goes through the
budgeted backlog. That backfill (from `SPEEDING_BACKFILL_FROM`, 2025-04-17) is about 6,900
truck-days. A week of real data (176 truck-days) took 0.75 s of work per truck-day, Valhalla
included, so the backfill takes about 6 h. The store has one truck from 2025-04-17 and the whole
fleet only from December 2025.

Road speed histograms count a day once, and only after it is settled (before yesterday).

## Configuration (all optional, in /opt/apex-rust/.env)

| variable | default |
|---|---|
| `SPEEDING_SCANNER` | on (`off` stops the scanner and the live check) |
| `ETIT_DB_PATH` | `/opt/etit-proxy-rust/data/etit.db` |
| `SPEEDING_VALHALLA_URL`, else `VALHALLA_URL` | `http://127.0.0.1:8002` |
| `SPEEDING_ROAD_NAMES` | `/opt/valhalla/current/apex-road-names.json` (English names, reloaded when it changes) |
| `SPEEDING_DUTY` | 0.25 |
| `SPEEDING_SCAN_EVERY_SECS` | 600 |
| `SPEEDING_PASS_BUDGET_SECS` | 300 |
| `SPEEDING_LIVE_EVERY_SECS` | 60 |
| `SPEEDING_BACKFILL_FROM` | 2025-04-17 |
| `SPEEDING_ALERT_EXCESS_KMH` | 30 (0 turns phone alerts off) |
| `SPEEDING_ALERT_COOLDOWN_MINS` | 30 |
| `SPEEDING_NTFY_TOPIC` | the bank messages' `NTFY_TOPIC` |

## Phone alerts

The live check pushes an ntfy alert when a truck is at least `SPEEDING_ALERT_EXCESS_KMH` over
its road's truck limit on two positions in a row (about two minutes; one reading can be a GPS
jump). The same truck is not announced again for `SPEEDING_ALERT_COOLDOWN_MINS`.

- Title: plate, speed and limit. Body: how far over, the road, the driver today (from trips).
- Tapping it opens the truck's position in Google Maps.
- 40 km/h or more over is sent at the highest priority, with a siren tag.
- On Dec 4–11, 2026, 30 over came to about 14 alerts a day across 14 trucks (20 over: about 31; 40 over: about 4).
- Who was announced is kept in memory, so a restart can repeat an alert for a truck still over.

To change the bar, edit the variable in `/opt/apex-rust/.env` and restart the service.

## Watching it

    SELECT * FROM speeding.scan_state;   -- last pass, backlog (set when a pass starts), last error, live check time

The log has one line per pass that did work (`speeding: scanned N truck-day(s) …`) and a warning
when a pass fails. From any Claude chat with the Apex connector: `speeding_now`.

## Changing the rules

Changes go through the API (permission 4), which re-derives road limits and marks the affected
days stale for a rescan:

- `PUT /api/v1/speeding/rules` takes `{"limits": {"highway": 80}, "settings": {"grace_kmh": 3}}`.
  Both parts are optional. A rule change rescans every day: another backfill at the same duty.
- `PUT /api/v1/speeding/roads/{way_id}/limit` takes `{"limit_kmh": 50, "note": "posted 50"}`,
  or `{"limit_kmh": null}` to clear. It rescans only the days that drove that road.
- `POST /api/v1/speeding/rescan` takes `{"from": "2026-12-01", "to": "2026-12-10"}`.

A rescan matches the tracks with Valhalla again.

A change is safe while a pass runs. Every change bumps `scan_state.rules_version` in the same
transaction that re-derives roads and marks days stale. Each save reads that number under a
share lock, and a pass still holding older rules re-reads them and judges the day again
(without matching it again) instead of writing old results. The live check re-reads the rules
as soon as the number moves.

## Read endpoints (permission 3)

`GET /api/v1/speeding/` with:
- `status`
- `events?from&to&plate&driver&severity&limit`
- `summary?group_by=truck|driver|day|road`
- `live`
- `roads?q&lat&lng&radius_km&category&way_id&overridden&limit`
- `rules`

## Tests

    TEST_PG_BASE=postgres://apex:apex@127.0.0.1:5432 cargo test --test speeding

`sample_run` (ignored) runs the scanner on a copy of real truck-days and the real Valhalla. Its
doc comment gives the files it needs.
