#![forbid(unsafe_code)]
//! Geographic coordinates, Haversine distance, spatial filters (`aroundLatLng`, `aroundRadius`,
//! `aroundPrecision`, `minimumAroundRadius`, `insideBoundingBox`, `insidePolygon`), and
//! `_rankingInfo` geo diagnostics.

use serde::{Deserialize, Serialize};

use crate::error::{Result, SiltError};

/// Reserved Fast Field column storing document latitude (`FastFieldKind::F64`, `NaN` when absent).
pub const GEO_LAT_COLUMN: &str = "__geo_lat";

/// Reserved Fast Field column storing document longitude (`FastFieldKind::F64`, `NaN` when absent).
pub const GEO_LNG_COLUMN: &str = "__geo_lng";

/// Mean Earth radius in meters (WGS-84 volumetric / Algolia convention).
pub const EARTH_RADIUS_METERS: f64 = 6_371_000.0;

/// Maximum number of bounding boxes permitted in `inside_bounding_box` under [`crate::SearchPolicy`].
pub const MAX_GEO_BOUNDING_BOXES: usize = 32;

/// Maximum number of polygons permitted in `inside_polygon` under [`crate::SearchPolicy`].
pub const MAX_GEO_POLYGONS: usize = 32;

/// Maximum number of vertices permitted in a single `inside_polygon` ring.
pub const MAX_GEO_POLYGON_VERTICES: usize = 256;

/// Geographic coordinate pair (`lat` in `[-90, 90]`, `lng` in `[-180, 180]`).
///
/// Deserializes from either an Algolia `"lat, lng"` string or a `{ "lat": ..., "lng": ... }` object.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct GeoPoint {
    /// Latitude in decimal degrees (`-90.0..=90.0`).
    pub lat: f64,
    /// Longitude in decimal degrees (`-180.0..=180.0`).
    pub lng: f64,
}

impl GeoPoint {
    /// Constructs a [`GeoPoint`] from decimal degrees.
    #[must_use]
    pub const fn new(lat: f64, lng: f64) -> Self {
        Self { lat, lng }
    }

    /// Returns `true` if both coordinates are finite and within valid WGS-84 bounds.
    #[must_use]
    pub fn is_valid(self) -> bool {
        self.lat.is_finite()
            && self.lng.is_finite()
            && (-90.0..=90.0).contains(&self.lat)
            && (-180.0..=180.0).contains(&self.lng)
    }

    /// Validates that `lat` is in `-90.0..=90.0` and `lng` is in `-180.0..=180.0`.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if either coordinate is non-finite or out of range.
    pub fn validate(self) -> Result<()> {
        if !self.lat.is_finite() || !(-90.0..=90.0).contains(&self.lat) {
            return Err(SiltError::InvalidQuery(format!(
                "invalid latitude `{}` (expected finite value in -90..=90)",
                self.lat
            )));
        }
        if !self.lng.is_finite() || !(-180.0..=180.0).contains(&self.lng) {
            return Err(SiltError::InvalidQuery(format!(
                "invalid longitude `{}` (expected finite value in -180..=180)",
                self.lng
            )));
        }
        Ok(())
    }

    /// Parses an Algolia `"lat, lng"` string (e.g., `"35.6812, 139.7671"`).
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if the string is malformed or out of range.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let Some((lat_str, lng_str)) = trimmed.split_once(',') else {
            return Err(SiltError::InvalidQuery(format!(
                "invalid aroundLatLng `{raw}` (expected `\"lat, lng\"`)"
            )));
        };
        if lng_str.contains(',') {
            return Err(SiltError::InvalidQuery(format!(
                "invalid aroundLatLng `{raw}` (expected exactly two comma-separated coordinates)"
            )));
        }
        let lat = lat_str.trim().parse::<f64>().map_err(|err| {
            SiltError::InvalidQuery(format!("invalid aroundLatLng latitude in `{raw}`: {err}"))
        })?;
        let lng = lng_str.trim().parse::<f64>().map_err(|err| {
            SiltError::InvalidQuery(format!("invalid aroundLatLng longitude in `{raw}`: {err}"))
        })?;
        let pt = Self { lat, lng };
        pt.validate()?;
        Ok(pt)
    }
}

impl<'de> Deserialize<'de> for GeoPoint {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawGeoPoint {
            Str(String),
            Obj { lat: f64, lng: f64 },
        }

        match RawGeoPoint::deserialize(deserializer)? {
            RawGeoPoint::Str(s) => Self::parse(&s).map_err(serde::de::Error::custom),
            RawGeoPoint::Obj { lat, lng } => {
                let pt = Self { lat, lng };
                pt.validate().map_err(serde::de::Error::custom)?;
                Ok(pt)
            }
        }
    }
}

/// Computes the great-circle Haversine distance in meters between `a` and `b`.
#[must_use]
pub fn haversine_distance_meters(a: GeoPoint, b: GeoPoint) -> f64 {
    let lat1 = a.lat.to_radians();
    let lat2 = b.lat.to_radians();
    let dlat = (b.lat - a.lat).to_radians();
    let dlng = (b.lng - a.lng).to_radians();

    let sin_dlat = (dlat * 0.5).sin();
    let sin_dlng = (dlng * 0.5).sin();
    let h = sin_dlat.mul_add(sin_dlat, lat1.cos() * lat2.cos() * sin_dlng * sin_dlng);
    let clamped = h.clamp(0.0, 1.0);
    2.0 * EARTH_RADIUS_METERS * clamped.sqrt().asin()
}

/// Computes the rounded integer Haversine distance in meters between `a` and `b`.
#[must_use]
pub fn haversine_distance_u64(a: GeoPoint, b: GeoPoint) -> u64 {
    let meters = haversine_distance_meters(a, b);
    if !meters.is_finite() || meters <= 0.0 {
        return 0;
    }
    let rounded = meters.round();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "Earth circumference is ~40,075,000 m, strictly non-negative and well within u64::MAX"
    )]
    let out = rounded as u64;
    out
}

/// Radius constraint for `around_lat_lng` queries (Algolia `aroundRadius` parity).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AroundRadius {
    /// Maximum distance in meters (`distance <= meters`).
    Meters(u64),
    /// Disable distance cutoff while still computing geo distance and ranking (`"all"`).
    All,
}

impl Serialize for AroundRadius {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Meters(m) => serializer.serialize_u64(*m),
            Self::All => serializer.serialize_str("all"),
        }
    }
}

impl<'de> Deserialize<'de> for AroundRadius {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawRadius {
            Int(u64),
            Float(f64),
            Str(String),
        }

        match RawRadius::deserialize(deserializer)? {
            RawRadius::Int(m) => Ok(Self::Meters(m)),
            RawRadius::Float(f) => {
                if !f.is_finite() || f < 0.0 {
                    return Err(serde::de::Error::custom(
                        "aroundRadius must be a non-negative finite number or \"all\"",
                    ));
                }
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "aroundRadius float is validated finite and non-negative"
                )]
                let meters = f.round() as u64;
                Ok(Self::Meters(meters))
            }
            RawRadius::Str(s) => {
                let trimmed = s.trim();
                if trimmed.eq_ignore_ascii_case("all") {
                    Ok(Self::All)
                } else if let Ok(m) = trimmed.parse::<u64>() {
                    Ok(Self::Meters(m))
                } else {
                    Err(serde::de::Error::custom(format!(
                        "invalid aroundRadius `{s}` (expected non-negative integer meters or \"all\")"
                    )))
                }
            }
        }
    }
}

/// Step-function range entry for [`AroundPrecision::Ranges`] (Algolia `aroundPrecision` range parity).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AroundPrecisionRange {
    /// Minimum distance in meters where this precision step begins.
    pub from: u64,
    /// Precision bucket size in meters (`>= 1`).
    pub value: u64,
}

/// Distance quantization precision for geo ranking (Algolia `aroundPrecision` parity).
///
/// Groups nearby hits into distance buckets so relevance breaks ties within each distance ring.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AroundPrecision {
    /// Constant precision bucket width in meters (`>= 1`, default `1`).
    Fixed(u64),
    /// Piecewise precision ranges (`[{ "from": 0, "value": 100 }, { "from": 1000, "value": 500 }]`).
    Ranges(Vec<AroundPrecisionRange>),
}

impl Default for AroundPrecision {
    fn default() -> Self {
        Self::Fixed(1)
    }
}

impl AroundPrecision {
    /// Validates that every precision step is `>= 1` and ranges are non-empty.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if any step is `0` or a range list is empty.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Fixed(step) => {
                if *step == 0 {
                    return Err(SiltError::InvalidQuery(
                        "around_precision must be >= 1".to_owned(),
                    ));
                }
            }
            Self::Ranges(ranges) => {
                if ranges.is_empty() {
                    return Err(SiltError::InvalidQuery(
                        "around_precision ranges must not be empty".to_owned(),
                    ));
                }
                for r in ranges {
                    if r.value == 0 {
                        return Err(SiltError::InvalidQuery(
                            "around_precision range value must be >= 1".to_owned(),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Returns the active precision step in meters for `distance_meters` (always `>= 1`).
    #[must_use]
    pub fn precision_for(&self, distance_meters: u64) -> u64 {
        match self {
            Self::Fixed(step) => (*step).max(1),
            Self::Ranges(ranges) => {
                let mut best_from: Option<u64> = None;
                let mut best_step = 1_u64;
                for r in ranges {
                    if r.from <= distance_meters
                        && best_from.is_none_or(|prev_from| r.from >= prev_from)
                    {
                        best_from = Some(r.from);
                        best_step = r.value.max(1);
                    }
                }
                if best_from.is_some() {
                    best_step
                } else {
                    ranges
                        .iter()
                        .min_by_key(|r| r.from)
                        .map_or(1, |r| r.value.max(1))
                }
            }
        }
    }

    /// Quantizes `distance_meters` into `(bucketed_distance_meters, precision_step)`.
    #[must_use]
    pub fn quantize(&self, distance_meters: u64) -> (u64, u64) {
        let step = self.precision_for(distance_meters);
        let bucketed = distance_meters
            .checked_div(step)
            .unwrap_or(0)
            .saturating_mul(step);
        (bucketed, step)
    }
}

impl Serialize for AroundPrecision {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Fixed(step) => serializer.serialize_u64(*step),
            Self::Ranges(ranges) => ranges.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for AroundPrecision {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawPrecision {
            Fixed(u64),
            Str(String),
            Ranges(Vec<AroundPrecisionRange>),
        }

        match RawPrecision::deserialize(deserializer)? {
            RawPrecision::Fixed(step) => {
                let p = Self::Fixed(step);
                p.validate().map_err(serde::de::Error::custom)?;
                Ok(p)
            }
            RawPrecision::Str(s) => {
                let step = s.trim().parse::<u64>().map_err(|_| {
                    serde::de::Error::custom(format!(
                        "invalid aroundPrecision `{s}` (expected positive integer or ranges array)"
                    ))
                })?;
                let p = Self::Fixed(step);
                p.validate().map_err(serde::de::Error::custom)?;
                Ok(p)
            }
            RawPrecision::Ranges(ranges) => {
                let p = Self::Ranges(ranges);
                p.validate().map_err(serde::de::Error::custom)?;
                Ok(p)
            }
        }
    }
}

/// Axis-aligned geographic bounding box defined by two opposite corners
/// `[p1_lat, p1_lng, p2_lat, p2_lng]` (Algolia `insideBoundingBox` parity).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GeoBoundingBox {
    /// First corner latitude.
    pub p1_lat: f64,
    /// First corner longitude.
    pub p1_lng: f64,
    /// Opposite corner latitude.
    pub p2_lat: f64,
    /// Opposite corner longitude.
    pub p2_lng: f64,
}

impl GeoBoundingBox {
    /// Constructs a [`GeoBoundingBox`] from `[p1_lat, p1_lng, p2_lat, p2_lng]`.
    #[must_use]
    pub const fn from_coords(coords: [f64; 4]) -> Self {
        Self {
            p1_lat: coords[0],
            p1_lng: coords[1],
            p2_lat: coords[2],
            p2_lng: coords[3],
        }
    }

    /// Validates both corner coordinates.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if any coordinate is non-finite or out of range.
    pub fn validate(self) -> Result<()> {
        GeoPoint::new(self.p1_lat, self.p1_lng).validate()?;
        GeoPoint::new(self.p2_lat, self.p2_lng).validate()?;
        Ok(())
    }

    /// Returns `true` if `point` lies inside (or on the boundary of) this bounding box.
    #[must_use]
    pub fn contains(self, point: GeoPoint) -> bool {
        let min_lat = self.p1_lat.min(self.p2_lat);
        let max_lat = self.p1_lat.max(self.p2_lat);
        let min_lng = self.p1_lng.min(self.p2_lng);
        let max_lng = self.p1_lng.max(self.p2_lng);
        point.lat >= min_lat && point.lat <= max_lat && point.lng >= min_lng && point.lng <= max_lng
    }
}

impl Serialize for GeoBoundingBox {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        [self.p1_lat, self.p1_lng, self.p2_lat, self.p2_lng].serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for GeoBoundingBox {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let coords = <[f64; 4]>::deserialize(deserializer)?;
        let bbox = Self::from_coords(coords);
        bbox.validate().map_err(serde::de::Error::custom)?;
        Ok(bbox)
    }
}

/// Geographic polygon defined by an ordered ring of `>= 3` vertices
/// (Algolia `insidePolygon` flat `[lat1, lng1, lat2, lng2, ...]` parity).
#[derive(Debug, Clone, PartialEq)]
pub struct GeoPolygon {
    /// Ordered polygon vertices.
    pub points: Vec<GeoPoint>,
}

impl GeoPolygon {
    /// Constructs a validated [`GeoPolygon`] from flat alternating `[lat1, lng1, lat2, lng2, ...]`.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if fewer than 3 vertices are supplied, length is odd,
    /// vertex count exceeds [`MAX_GEO_POLYGON_VERTICES`], or any coordinate is invalid.
    pub fn from_flat_coords(coords: &[f64]) -> Result<Self> {
        if coords.len() < 6 || !coords.len().is_multiple_of(2) {
            return Err(SiltError::InvalidQuery(format!(
                "insidePolygon requires an even number of >= 6 coordinates (got {})",
                coords.len()
            )));
        }
        let vertex_count = coords.len() / 2;
        if vertex_count > MAX_GEO_POLYGON_VERTICES {
            return Err(SiltError::InvalidQuery(format!(
                "insidePolygon vertex count {vertex_count} exceeds maximum {MAX_GEO_POLYGON_VERTICES}"
            )));
        }
        let mut points = Vec::with_capacity(vertex_count);
        for &[lat, lng] in coords.as_chunks::<2>().0 {
            let pt = GeoPoint::new(lat, lng);
            pt.validate()?;
            points.push(pt);
        }
        Ok(Self { points })
    }

    /// Validates vertex count and coordinates.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if invalid.
    pub fn validate(&self) -> Result<()> {
        if self.points.len() < 3 {
            return Err(SiltError::InvalidQuery(
                "insidePolygon requires at least 3 vertices".to_owned(),
            ));
        }
        if self.points.len() > MAX_GEO_POLYGON_VERTICES {
            return Err(SiltError::InvalidQuery(format!(
                "insidePolygon vertex count {} exceeds maximum {MAX_GEO_POLYGON_VERTICES}",
                self.points.len()
            )));
        }
        for &pt in &self.points {
            pt.validate()?;
        }
        Ok(())
    }

    /// Returns `true` if `point` is inside or on the boundary of this polygon using ray casting.
    #[must_use]
    pub fn contains(&self, point: GeoPoint) -> bool {
        let n = self.points.len();
        if n < 3 {
            return false;
        }
        let mut inside = false;
        let mut j = n.saturating_sub(1);
        for i in 0..n {
            let Some(&pi) = self.points.get(i) else {
                break;
            };
            let Some(&pj) = self.points.get(j) else {
                break;
            };
            if point_on_segment(point, pj, pi) {
                return true;
            }
            let crosses = (pi.lat > point.lat) != (pj.lat > point.lat);
            if crosses {
                let denom = pj.lat - pi.lat;
                if denom.abs() > f64::EPSILON {
                    let intersect_lng = (pj.lng - pi.lng) * (point.lat - pi.lat) / denom + pi.lng;
                    if point.lng < intersect_lng {
                        inside = !inside;
                    }
                }
            }
            j = i;
        }
        inside
    }
}

fn point_on_segment(p: GeoPoint, a: GeoPoint, b: GeoPoint) -> bool {
    const EPS: f64 = 1e-12;
    let min_lat = a.lat.min(b.lat) - EPS;
    let max_lat = a.lat.max(b.lat) + EPS;
    let min_lng = a.lng.min(b.lng) - EPS;
    let max_lng = a.lng.max(b.lng) + EPS;
    if p.lat < min_lat || p.lat > max_lat || p.lng < min_lng || p.lng > max_lng {
        return false;
    }
    let cross = (b.lng - a.lng).mul_add(-(p.lat - a.lat), (b.lat - a.lat) * (p.lng - a.lng));
    cross.abs() <= EPS
}

impl Serialize for GeoPolygon {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut flat = Vec::with_capacity(self.points.len().saturating_mul(2));
        for pt in &self.points {
            flat.push(pt.lat);
            flat.push(pt.lng);
        }
        flat.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for GeoPolygon {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let flat = Vec::<f64>::deserialize(deserializer)?;
        Self::from_flat_coords(&flat).map_err(serde::de::Error::custom)
    }
}

/// Matched document coordinates and exact integer distance in meters returned inside
/// [`crate::RankingInfo`] (`_rankingInfo.matchedGeoLocation`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MatchedGeoLocation {
    /// Matched document latitude.
    pub lat: f64,
    /// Matched document longitude.
    pub lng: f64,
    /// Exact great-circle distance in meters (rounded) from `around_lat_lng`.
    pub distance: u64,
}

/// Parses Algolia `insideBoundingBox` JSON values into a list of [`GeoBoundingBox`]es.
///
/// Accepts:
/// - Single 4-number array `[p1_lat, p1_lng, p2_lat, p2_lng]`
/// - Array of 4-number arrays `[[...], [...]]`
/// - Comma-separated string `"p1_lat,p1_lng,p2_lat,p2_lng"` (or multiples of 4 numbers)
///
/// # Errors
/// Returns [`SiltError::InvalidQuery`] if coordinates are malformed or out of bounds.
pub fn parse_inside_bounding_box_value(raw: &serde_json::Value) -> Result<Vec<GeoBoundingBox>> {
    match raw {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(Vec::new());
            }
            if trimmed.starts_with('[')
                && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed)
            {
                return parse_inside_bounding_box_value(&parsed);
            }
            let nums = parse_csv_f64_list(trimmed, "insideBoundingBox")?;
            parse_flat_bounding_boxes(&nums)
        }
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                return Ok(Vec::new());
            }
            if arr.iter().all(serde_json::Value::is_number) {
                let mut nums = Vec::with_capacity(arr.len());
                for item in arr {
                    let v = item.as_f64().ok_or_else(|| {
                        SiltError::InvalidQuery("non-numeric insideBoundingBox value".to_owned())
                    })?;
                    nums.push(v);
                }
                return parse_flat_bounding_boxes(&nums);
            }
            let mut boxes = Vec::with_capacity(arr.len());
            for item in arr {
                match item {
                    serde_json::Value::Array(inner) => {
                        if inner.len() != 4 {
                            return Err(SiltError::InvalidQuery(format!(
                                "each insideBoundingBox entry must have 4 coordinates (got {})",
                                inner.len()
                            )));
                        }
                        let mut coords = [0.0_f64; 4];
                        for (slot, val) in coords.iter_mut().zip(inner.iter()) {
                            *slot = val.as_f64().ok_or_else(|| {
                                SiltError::InvalidQuery(
                                    "insideBoundingBox coordinate must be a number".to_owned(),
                                )
                            })?;
                        }
                        let bbox = GeoBoundingBox::from_coords(coords);
                        bbox.validate()?;
                        boxes.push(bbox);
                    }
                    serde_json::Value::String(s) => {
                        let nums = parse_csv_f64_list(s, "insideBoundingBox")?;
                        boxes.extend(parse_flat_bounding_boxes(&nums)?);
                    }
                    _ => {
                        return Err(SiltError::InvalidQuery(
                            "invalid insideBoundingBox element".to_owned(),
                        ));
                    }
                }
            }
            Ok(boxes)
        }
        _ => Err(SiltError::InvalidQuery(
            "insideBoundingBox must be an array of coordinates or a comma-separated string"
                .to_owned(),
        )),
    }
}

/// Parses Algolia `insidePolygon` JSON values into a list of [`GeoPolygon`]s.
///
/// Accepts:
/// - Single flat coordinate array `[lat1, lng1, lat2, lng2, lat3, lng3, ...]`
/// - Array of flat coordinate arrays `[[...], [...]]`
/// - Comma-separated string `"lat1,lng1,lat2,lng2,lat3,lng3"`
///
/// # Errors
/// Returns [`SiltError::InvalidQuery`] if coordinates are malformed or out of bounds.
pub fn parse_inside_polygon_value(raw: &serde_json::Value) -> Result<Vec<GeoPolygon>> {
    match raw {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(Vec::new());
            }
            if trimmed.starts_with('[')
                && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed)
            {
                return parse_inside_polygon_value(&parsed);
            }
            let nums = parse_csv_f64_list(trimmed, "insidePolygon")?;
            Ok(vec![GeoPolygon::from_flat_coords(&nums)?])
        }
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                return Ok(Vec::new());
            }
            if arr.iter().all(serde_json::Value::is_number) {
                let mut nums = Vec::with_capacity(arr.len());
                for item in arr {
                    let v = item.as_f64().ok_or_else(|| {
                        SiltError::InvalidQuery("non-numeric insidePolygon value".to_owned())
                    })?;
                    nums.push(v);
                }
                return Ok(vec![GeoPolygon::from_flat_coords(&nums)?]);
            }
            let mut polys = Vec::with_capacity(arr.len());
            for item in arr {
                match item {
                    serde_json::Value::Array(inner) => {
                        let mut nums = Vec::with_capacity(inner.len());
                        for val in inner {
                            let v = val.as_f64().ok_or_else(|| {
                                SiltError::InvalidQuery(
                                    "insidePolygon coordinate must be a number".to_owned(),
                                )
                            })?;
                            nums.push(v);
                        }
                        polys.push(GeoPolygon::from_flat_coords(&nums)?);
                    }
                    serde_json::Value::String(s) => {
                        let nums = parse_csv_f64_list(s, "insidePolygon")?;
                        polys.push(GeoPolygon::from_flat_coords(&nums)?);
                    }
                    _ => {
                        return Err(SiltError::InvalidQuery(
                            "invalid insidePolygon element".to_owned(),
                        ));
                    }
                }
            }
            Ok(polys)
        }
        _ => Err(SiltError::InvalidQuery(
            "insidePolygon must be an array of coordinates or a comma-separated string".to_owned(),
        )),
    }
}

fn parse_csv_f64_list(raw: &str, param_name: &str) -> Result<Vec<f64>> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let v = trimmed.parse::<f64>().map_err(|err| {
            SiltError::InvalidQuery(format!(
                "invalid numeric value `{trimmed}` in {param_name}: {err}"
            ))
        })?;
        out.push(v);
    }
    Ok(out)
}

fn parse_flat_bounding_boxes(nums: &[f64]) -> Result<Vec<GeoBoundingBox>> {
    if nums.is_empty() {
        return Ok(Vec::new());
    }
    if !nums.len().is_multiple_of(4) {
        return Err(SiltError::InvalidQuery(format!(
            "insideBoundingBox coordinate count must be a multiple of 4 (got {})",
            nums.len()
        )));
    }
    let mut boxes = Vec::with_capacity(nums.len() / 4);
    for &coords in nums.as_chunks::<4>().0 {
        let bbox = GeoBoundingBox::from_coords(coords);
        bbox.validate()?;
        boxes.push(bbox);
    }
    Ok(boxes)
}

/// Computes the effective maximum radius in meters when `aroundRadius` is omitted and
/// `minimumAroundRadius` is specified.
///
/// Guarantees a radius of at least `min_radius`, expanding only as needed so at least
/// `target_k.max(1)` geotagged candidates (if available) fall within the cutoff.
#[must_use]
pub(crate) fn compute_minimum_around_radius_cutoff(
    distances: &mut [u64],
    min_radius: u64,
    target_k: usize,
) -> u64 {
    if distances.is_empty() {
        return min_radius;
    }
    let need = target_k.max(1);
    if distances.len() <= need {
        let max_dist = distances.iter().copied().max().unwrap_or(0);
        return min_radius.max(max_dist);
    }
    let nth = need.saturating_sub(1);
    distances.select_nth_unstable(nth);
    let kth_dist = distances.get(nth).copied().unwrap_or(0);
    min_radius.max(kth_dist)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn haversine_distance_matches_tokyo_landmarks() {
        // Tokyo Station -> Shinjuku Station (~6.5 - 6.9 km)
        let tokyo = GeoPoint::new(35.6812, 139.7671);
        let shinjuku = GeoPoint::new(35.6896, 139.7006);
        let dist = haversine_distance_u64(tokyo, shinjuku);
        assert!(
            (6_000..=6_300).contains(&dist),
            "Tokyo->Shinjuku dist={dist}m"
        );
        assert_eq!(haversine_distance_u64(tokyo, tokyo), 0);

        // Tokyo Station -> Osaka Station (~396 - 404 km)
        let osaka = GeoPoint::new(34.7024, 135.4959);
        let tokyo_osaka = haversine_distance_u64(tokyo, osaka);
        assert!(
            (395_000..=405_000).contains(&tokyo_osaka),
            "Tokyo->Osaka dist={tokyo_osaka}m"
        );
    }

    #[test]
    fn bounding_box_and_polygon_containment() {
        let tokyo = GeoPoint::new(35.6812, 139.7671);
        let osaka = GeoPoint::new(34.7024, 135.4959);

        // Both InstantSearch NE-SW and SW-NE corner orders work identically
        let box_ne_sw = GeoBoundingBox::from_coords([35.80, 139.90, 35.50, 139.50]);
        let box_sw_ne = GeoBoundingBox::from_coords([35.50, 139.50, 35.80, 139.90]);
        assert!(box_ne_sw.contains(tokyo));
        assert!(box_sw_ne.contains(tokyo));
        assert!(!box_ne_sw.contains(osaka));

        // Triangle around Tokyo
        let poly =
            GeoPolygon::from_flat_coords(&[35.80, 139.60, 35.80, 139.90, 35.55, 139.75]).unwrap();
        assert!(poly.contains(tokyo));
        assert!(!poly.contains(osaka));
        // On-edge point
        assert!(poly.contains(GeoPoint::new(35.80, 139.75)));
    }

    #[test]
    fn precision_quantization_fixed_and_ranges() {
        let fixed = AroundPrecision::Fixed(250);
        assert_eq!(fixed.quantize(0), (0, 250));
        assert_eq!(fixed.quantize(249), (0, 250));
        assert_eq!(fixed.quantize(250), (250, 250));
        assert_eq!(fixed.quantize(740), (500, 250));

        let ranges = AroundPrecision::Ranges(vec![
            AroundPrecisionRange {
                from: 0,
                value: 100,
            },
            AroundPrecisionRange {
                from: 1_000,
                value: 500,
            },
        ]);
        assert_eq!(ranges.quantize(350), (300, 100));
        assert_eq!(ranges.quantize(1_350), (1_000, 500));
        assert_eq!(ranges.quantize(1_600), (1_500, 500));
    }

    #[test]
    fn minimum_around_radius_expands_only_when_needed() {
        let mut d1 = vec![200, 400, 900, 3000, 8000];
        assert_eq!(
            compute_minimum_around_radius_cutoff(&mut d1, 1_000, 3),
            1_000
        );
        let mut d2 = vec![200, 1_500, 3_000, 8_000];
        assert_eq!(
            compute_minimum_around_radius_cutoff(&mut d2, 1_000, 3),
            3_000
        );
        let mut d3 = vec![200, 500];
        assert_eq!(
            compute_minimum_around_radius_cutoff(&mut d3, 1_000, 5),
            1_000
        );
    }
}
