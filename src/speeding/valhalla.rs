//! Map-matching GPS points to roads with Valhalla's `trace_attributes`.
//!
//! The same call etit-proxy's trip audit makes (car costing with access,
//! restrictions and closures ignored: a truck on a road it should not be on
//! is still on that road), asking for the attributes the limit rules need.
//! Long tracks go in chunks; a chunk Valhalla cannot match is halved until
//! the pieces match or are too short to bother.

use std::time::Duration;

use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use super::gps::Point;
use super::limits::Edge;

/// Points per request. Valhalla's default `max_shape` is far above this;
/// smaller requests keep each call short on a 2-core box.
pub const CHUNK: usize = 300;
/// Points shared by consecutive chunks, so a chunk's edge has context.
const OVERLAP: usize = 10;
/// Below this a failing chunk is left unmatched.
const MIN_SPLIT: usize = 8;

#[derive(Debug, Clone)]
pub struct Matched {
    pub edge: Edge,
    /// Metres from the GPS point to where it was put on the road.
    pub distance_m: f32,
}

enum TraceError {
    /// Valhalla answered that it cannot match this trace.
    Refused(String),
    /// Valhalla did not answer, or failed: retry the whole day later.
    Down(String),
}

#[derive(Clone)]
pub struct Valhalla {
    http: reqwest::Client,
    url: String,
}

#[derive(Deserialize)]
struct Resp {
    #[serde(default)]
    edges: Vec<VEdge>,
    #[serde(default)]
    matched_points: Vec<VMatched>,
}

#[derive(Deserialize)]
struct VEdge {
    way_id: Option<i64>,
    names: Option<Vec<String>>,
    road_class: Option<String>,
    #[serde(rename = "use")]
    road_use: Option<String>,
    density: Option<u8>,
    speed_limit: Option<Value>,
    truck_speed: Option<Value>,
}

#[derive(Deserialize)]
struct VMatched {
    #[serde(rename = "type")]
    kind: Option<String>,
    edge_index: Option<u64>,
    distance_from_trace_point: Option<f64>,
}

/// Valhalla serves limits as numbers, 0 for none, or "unlimited".
fn kmh(v: &Option<Value>) -> Option<u16> {
    v.as_ref()?
        .as_f64()
        .filter(|x| *x > 0.0 && *x < 300.0)
        .map(|x| x.round() as u16)
}

impl Valhalla {
    pub fn new(url: &str) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .expect("reqwest client"),
            url: url.trim_end_matches('/').to_string(),
        }
    }

    /// One request: a match per point, `None` where Valhalla matched nothing.
    async fn trace(&self, pts: &[Point]) -> std::result::Result<Vec<Option<Matched>>, TraceError> {
        let shape: Vec<Value> = pts
            .iter()
            .map(|p| json!({ "lat": p.lat, "lon": p.lng, "time": p.t }))
            .collect();
        let body = json!({
            "shape": shape,
            "costing": "auto",
            "costing_options": { "auto": {
                "ignore_access": true,
                "ignore_restrictions": true,
                "ignore_closures": true,
            }},
            "shape_match": "map_snap",
            "use_timestamps": true,
            "units": "kilometers",
            "filters": {
                "attributes": [
                    "edge.way_id", "edge.names", "edge.road_class", "edge.use", "edge.density",
                    "edge.speed_limit", "edge.truck_speed",
                    "matched.type", "matched.edge_index", "matched.distance_from_trace_point",
                ],
                "action": "include",
            },
        });
        let res = self
            .http
            .post(format!("{}/trace_attributes", self.url))
            .json(&body)
            .send()
            .await
            .map_err(|e| TraceError::Down(e.to_string()))?;
        let status = res.status();
        if !status.is_success() {
            let text = res.text().await.unwrap_or_default();
            let msg = format!(
                "Valhalla {status}: {}",
                text.chars().take(200).collect::<String>()
            );
            // 4xx: this trace cannot be matched. 5xx: Valhalla is in trouble.
            return Err(if status.is_client_error() {
                TraceError::Refused(msg)
            } else {
                TraceError::Down(msg)
            });
        }
        let r: Resp = res
            .json()
            .await
            .map_err(|e| TraceError::Refused(e.to_string()))?;
        if r.matched_points.len() != pts.len() {
            return Err(TraceError::Refused(format!(
                "Valhalla matched {} points for {} sent",
                r.matched_points.len(),
                pts.len()
            )));
        }
        Ok(r.matched_points
            .iter()
            .map(|m| {
                if m.kind.as_deref() == Some("unmatched") {
                    return None;
                }
                let e = r.edges.get(usize::try_from(m.edge_index?).ok()?)?;
                Some(Matched {
                    edge: Edge {
                        way_id: e.way_id?,
                        names: e.names.clone().unwrap_or_default(),
                        road_class: e.road_class.clone().unwrap_or_default(),
                        road_use: e.road_use.clone().unwrap_or_default(),
                        density: e.density.unwrap_or(0),
                        posted_kmh: kmh(&e.speed_limit),
                        truck_posted_kmh: kmh(&e.truck_speed),
                    },
                    distance_m: m.distance_from_trace_point.unwrap_or(0.0) as f32,
                })
            })
            .collect())
    }

    /// A match per point for one stretch of driving, halving what Valhalla
    /// refuses. Errors only when Valhalla is down.
    async fn trace_or_split(&self, pts: &[Point], calls: &mut u32) -> Result<Vec<Option<Matched>>> {
        if pts.len() < 2 {
            return Ok(vec![None; pts.len()]);
        }
        *calls += 1;
        match self.trace(pts).await {
            Ok(m) => Ok(m),
            Err(TraceError::Down(e)) => Err(anyhow!("Valhalla unavailable: {e}")),
            Err(TraceError::Refused(e)) if pts.len() >= 2 * MIN_SPLIT => {
                log::debug!(
                    "speeding: Valhalla refused {} points ({e}); splitting",
                    pts.len()
                );
                let mid = pts.len() / 2;
                let mut a = Box::pin(self.trace_or_split(&pts[..mid], calls)).await?;
                a.extend(Box::pin(self.trace_or_split(&pts[mid..], calls)).await?);
                Ok(a)
            }
            Err(TraceError::Refused(e)) => {
                log::debug!("speeding: {} points left unmatched ({e})", pts.len());
                Ok(vec![None; pts.len()])
            }
        }
    }

    /// Matches for a whole track, in overlapping chunks, and the number of
    /// requests made. Fails only when Valhalla is down, so the day is retried
    /// later instead of being stored as unmatched.
    pub async fn match_track(&self, pts: &[Point]) -> Result<(Vec<Option<Matched>>, u32)> {
        let mut out: Vec<Option<Matched>> = vec![None; pts.len()];
        let mut calls = 0u32;
        let mut start = 0usize;
        while start < pts.len() {
            let end = (start + CHUNK).min(pts.len());
            let chunk = &pts[start..end];
            let m = self.trace_or_split(chunk, &mut calls).await?;
            // The first half of the overlap stays with the previous chunk.
            let keep_from = if start == 0 { 0 } else { OVERLAP / 2 };
            for (i, x) in m.into_iter().enumerate().skip(keep_from) {
                out[start + i] = x;
            }
            if end == pts.len() {
                break;
            }
            start = end - OVERLAP;
        }
        Ok((out, calls))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_parse_from_numbers_only() {
        assert_eq!(kmh(&Some(json!(90))), Some(90));
        assert_eq!(kmh(&Some(json!(0))), None);
        assert_eq!(kmh(&Some(json!("unlimited"))), None);
        assert_eq!(kmh(&None), None);
    }
}
