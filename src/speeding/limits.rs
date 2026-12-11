//! The truck limit for a road, from what Valhalla says about it.
//!
//! The owner's rule (2026-12-11): inside a city our trucks may do 40 km/h, on
//! highways 60 to 70. Valhalla knows each road's class (motorway, trunk,
//! primary ...), its use (road, ramp, service road ...), how dense the road
//! network around it is (0-15, the city signal) and any posted limit from
//! OpenStreetMap. A road falls into one [`Category`], the category gives the
//! limit, and a lower posted limit or the owner's per-road override wins.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Where a road sits in the rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// Inside a city: every road there but a motorway or trunk road.
    City,
    /// A motorway or trunk road inside a city (the Ring Road, the axes).
    CityHighway,
    /// A motorway, trunk or primary road outside cities.
    Highway,
    /// Secondary and tertiary roads outside cities, ramps, frontage roads.
    Road,
    /// Anything else outside cities: local, residential, unclassified roads.
    Minor,
}

impl Category {
    pub const ALL: [Category; 5] = [
        Category::City,
        Category::CityHighway,
        Category::Highway,
        Category::Road,
        Category::Minor,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Category::City => "city",
            Category::CityHighway => "city_highway",
            Category::Highway => "highway",
            Category::Road => "road",
            Category::Minor => "minor",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.key() == s)
    }

    /// The default limits, the same as the migration seeds.
    pub fn default_limit(self) -> u16 {
        match self {
            Category::City => 40,
            Category::CityHighway => 60,
            Category::Highway => 70,
            Category::Road => 60,
            Category::Minor => 40,
        }
    }
}

/// Why a road has the limit it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitSource {
    /// The category's limit.
    Rule,
    /// A lower posted limit for all vehicles (OSM `maxspeed`).
    Posted,
    /// A lower posted limit for heavy goods vehicles (OSM `maxspeed:hgv`).
    TruckPosted,
    /// The owner set this road's limit by hand.
    Override,
}

impl LimitSource {
    pub fn key(self) -> &'static str {
        match self {
            LimitSource::Rule => "rule",
            LimitSource::Posted => "posted",
            LimitSource::TruckPosted => "truck_posted",
            LimitSource::Override => "override",
        }
    }
}

/// One road edge as Valhalla's `trace_attributes` describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    pub way_id: i64,
    pub names: Vec<String>,
    pub road_class: String,
    pub road_use: String,
    pub density: u8,
    pub posted_kmh: Option<u16>,
    pub truck_posted_kmh: Option<u16>,
}

impl Edge {
    /// The road's name for people: the first name that is not a bare route
    /// number, else the route number, else nothing.
    pub fn name(&self) -> Option<String> {
        self.names
            .iter()
            .find(|n| !is_ref(n))
            .or_else(|| self.names.first())
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
    }

    /// The route number ("516", "11"), when Valhalla lists one.
    pub fn route_ref(&self) -> Option<String> {
        self.names
            .iter()
            .find(|n| is_ref(n))
            .map(|n| n.trim().to_string())
    }
}

fn is_ref(n: &str) -> bool {
    let t = n.trim();
    !t.is_empty()
        && t.len() <= 8
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == ' ')
        && t.chars().any(|c| c.is_ascii_digit())
}

/// The tunables (the `speeding.settings` row).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub urban_density: i16,
    pub grace_kmh: i16,
    pub min_event_secs: i32,
    pub merge_gap_secs: i32,
    pub moderate_from_kmh: i16,
    pub severe_from_kmh: i16,
    pub max_match_metres: i16,
    pub max_plausible_kmh: i16,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            urban_density: 8,
            grace_kmh: 5,
            min_event_secs: 20,
            merge_gap_secs: 60,
            moderate_from_kmh: 10,
            severe_from_kmh: 20,
            max_match_metres: 40,
            max_plausible_kmh: 140,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<(), String> {
        let ok = (0..=16).contains(&self.urban_density)
            && (0..=30).contains(&self.grace_kmh)
            && (0..=3600).contains(&self.min_event_secs)
            && (0..=3600).contains(&self.merge_gap_secs)
            && (1..=100).contains(&self.moderate_from_kmh)
            && (1..=100).contains(&self.severe_from_kmh)
            && self.severe_from_kmh > self.moderate_from_kmh
            && (5..=500).contains(&self.max_match_metres)
            && (60..=250).contains(&self.max_plausible_kmh);
        if ok {
            Ok(())
        } else {
            Err("settings out of range: urban_density 0-16, grace_kmh 0-30, min_event_secs and merge_gap_secs 0-3600, \
                 moderate_from_kmh < severe_from_kmh (1-100), max_match_metres 5-500, max_plausible_kmh 60-250"
                .into())
        }
    }
}

/// The limit a point or road gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Limit {
    pub kmh: u16,
    pub source: LimitSource,
    pub category: Category,
    pub urban: bool,
}

/// Everything needed to give any edge its limit.
#[derive(Debug, Clone)]
pub struct Rules {
    pub limits: HashMap<Category, u16>,
    pub settings: Settings,
    /// The owner's per-road limits, by OSM way id.
    pub overrides: HashMap<i64, u16>,
    /// `scan_state.rules_version` when these were read.
    pub version: i64,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            limits: Category::ALL
                .into_iter()
                .map(|c| (c, c.default_limit()))
                .collect(),
            settings: Settings::default(),
            overrides: HashMap::new(),
            version: 0,
        }
    }
}

/// Posted limits under this are not limits for a moving truck (parking
/// aisles, the odd 5 km/h tag); they are ignored.
const POSTED_FLOOR: u16 = 20;
/// On a motorway, trunk or primary road a posted limit under this marks a
/// toll or checkpoint plaza tagged over a longer way (a 20 on the Cairo–Suez
/// road near Suez, driven at a median 47): ignored too.
const MAJOR_POSTED_FLOOR: u16 = 40;

/// The lowest posted limit believed on this class of road.
fn posted_floor(road_class: &str) -> u16 {
    if matches!(road_class, "motorway" | "trunk" | "primary") {
        MAJOR_POSTED_FLOOR
    } else {
        POSTED_FLOOR
    }
}

pub fn category(road_class: &str, road_use: &str, density: u8, urban_density: i16) -> Category {
    let urban = i16::from(density) >= urban_density;
    let link = matches!(road_use, "ramp" | "turn_channel");
    // Out of town a primary is an inter-city highway too (the desert roads
    // switch between motorway and primary from one section to the next).
    let major = if urban {
        matches!(road_class, "motorway" | "trunk")
    } else {
        matches!(road_class, "motorway" | "trunk" | "primary")
    };
    // Outside cities a service road is mostly the frontage road beside a
    // highway, driven like the road it serves.
    let classified = matches!(
        road_class,
        "motorway" | "trunk" | "primary" | "secondary" | "tertiary"
    ) || road_use == "service_road";
    match (urban, major && !link, classified) {
        (true, true, _) => Category::CityHighway,
        (true, false, _) => Category::City,
        (false, true, _) => Category::Highway,
        (false, false, true) => Category::Road,
        (false, false, false) => Category::Minor,
    }
}

impl Rules {
    pub fn limit_of(&self, c: Category) -> u16 {
        self.limits
            .get(&c)
            .copied()
            .unwrap_or_else(|| c.default_limit())
    }

    /// The limit on an edge with this density (a way's edges can differ).
    pub fn limit_for(&self, e: &Edge) -> Limit {
        self.limit_at(e, e.density)
    }

    pub fn limit_at(&self, e: &Edge, density: u8) -> Limit {
        let cat = category(
            &e.road_class,
            &e.road_use,
            density,
            self.settings.urban_density,
        );
        let urban = matches!(cat, Category::City | Category::CityHighway);
        if let Some(&kmh) = self.overrides.get(&e.way_id) {
            return Limit {
                kmh,
                source: LimitSource::Override,
                category: cat,
                urban,
            };
        }
        let mut limit = Limit {
            kmh: self.limit_of(cat),
            source: LimitSource::Rule,
            category: cat,
            urban,
        };
        let floor = posted_floor(&e.road_class);
        if let Some(t) = e.truck_posted_kmh.filter(|&t| t >= floor && t < limit.kmh) {
            limit.kmh = t;
            limit.source = LimitSource::TruckPosted;
        }
        if let Some(p) = e.posted_kmh.filter(|&p| p >= floor && p < limit.kmh) {
            limit.kmh = p;
            limit.source = LimitSource::Posted;
        }
        limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(class: &str, use_: &str, density: u8) -> Edge {
        Edge {
            way_id: 1,
            names: vec![],
            road_class: class.into(),
            road_use: use_.into(),
            density,
            posted_kmh: None,
            truck_posted_kmh: None,
        }
    }

    #[test]
    fn categories_follow_class_and_density() {
        let r = Rules::default();
        // Desert highway, Ring Road, a city street, a rural primary, a frontage
        // road out of town and in town, a farm track.
        assert_eq!(r.limit_for(&edge("trunk", "road", 1)).kmh, 70);
        assert_eq!(
            r.limit_for(&edge("motorway", "road", 15)).category,
            Category::CityHighway
        );
        assert_eq!(r.limit_for(&edge("motorway", "road", 15)).kmh, 60);
        assert_eq!(r.limit_for(&edge("primary", "road", 12)).kmh, 40);
        assert_eq!(r.limit_for(&edge("primary", "road", 3)).kmh, 70);
        assert_eq!(r.limit_for(&edge("secondary", "road", 3)).kmh, 60);
        assert_eq!(
            r.limit_for(&edge("service_other", "service_road", 2)).kmh,
            60
        );
        assert_eq!(
            r.limit_for(&edge("service_other", "service_road", 12)).kmh,
            40
        );
        assert_eq!(
            r.limit_for(&edge("unclassified", "road", 0)).category,
            Category::Minor
        );
        // Ramps are not highways: outside a city they are roads, inside city.
        assert_eq!(
            r.limit_for(&edge("motorway", "ramp", 2)).category,
            Category::Road
        );
        assert_eq!(
            r.limit_for(&edge("motorway", "ramp", 14)).category,
            Category::City
        );
        // The threshold is inclusive.
        assert!(r.limit_for(&edge("primary", "road", 8)).urban);
        assert!(!r.limit_for(&edge("primary", "road", 7)).urban);
    }

    #[test]
    fn lower_posted_limits_win_and_higher_ones_do_not() {
        let r = Rules::default();
        let mut e = edge("trunk", "road", 1);
        e.posted_kmh = Some(110);
        assert_eq!(
            r.limit_for(&e),
            Limit {
                kmh: 70,
                source: LimitSource::Rule,
                category: Category::Highway,
                urban: false
            }
        );
        e.posted_kmh = Some(60);
        assert_eq!(r.limit_for(&e).kmh, 60);
        assert_eq!(r.limit_for(&e).source, LimitSource::Posted);
        e.truck_posted_kmh = Some(50);
        assert_eq!(r.limit_for(&e).kmh, 50);
        // A 5 km/h tag is not a road limit, nor a plaza's 20 on a trunk road.
        e.posted_kmh = Some(5);
        e.truck_posted_kmh = None;
        assert_eq!(r.limit_for(&e).kmh, 70);
        e.posted_kmh = Some(20);
        assert_eq!(r.limit_for(&e).kmh, 70);
        // A 30 on a city street still counts.
        let mut street = edge("residential", "road", 12);
        street.posted_kmh = Some(30);
        assert_eq!(r.limit_for(&street).kmh, 30);
    }

    #[test]
    fn an_override_beats_everything() {
        let mut r = Rules::default();
        r.overrides.insert(1, 80);
        let mut e = edge("primary", "road", 12);
        e.posted_kmh = Some(30);
        let l = r.limit_for(&e);
        assert_eq!((l.kmh, l.source), (80, LimitSource::Override));
    }

    #[test]
    fn names_skip_route_numbers() {
        let mut e = edge("motorway", "road", 15);
        e.names = vec!["516".into(), "الطريق الدائري".into()];
        assert_eq!(e.name().as_deref(), Some("الطريق الدائري"));
        assert_eq!(e.route_ref().as_deref(), Some("516"));
        e.names = vec!["11".into()];
        assert_eq!(e.name().as_deref(), Some("11"));
    }

    #[test]
    fn settings_validate() {
        assert!(Settings::default().validate().is_ok());
        let s = Settings {
            severe_from_kmh: 5,
            ..Settings::default()
        };
        assert!(s.validate().is_err());
    }
}
