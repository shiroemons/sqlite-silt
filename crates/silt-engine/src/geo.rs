#![forbid(unsafe_code)]
//! Geographic coordinates, Haversine distance, spatial filters (`aroundLatLng`, `aroundRadius`,
//! `aroundPrecision`, `minimumAroundRadius`, `insideBoundingBox`, `insidePolygon`), and
//! `_rankingInfo` geo diagnostics.

use std::collections::BinaryHeap;

use serde::{Deserialize, Serialize};

use crate::error::{Result, SiltError};
use crate::filter::ValueRange;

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
    GeoOrigin::new(a).distance_meters(b)
}

/// Computes the rounded integer Haversine distance in meters between `a` and `b`.
#[must_use]
pub fn haversine_distance_u64(a: GeoPoint, b: GeoPoint) -> u64 {
    GeoOrigin::new(a).distance_u64(b)
}

/// Coordinates between two parallels and two meridians.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GeoBounds {
    pub(crate) lat: ValueRange<f64>,
    pub(crate) lng: ValueRange<f64>,
}

impl GeoBounds {
    const NOWHERE: Self = Self {
        lat: ValueRange::NONE,
        lng: ValueRange::NONE,
    };

    const fn contains(self, point: GeoPoint) -> bool {
        self.lat.low <= point.lat
            && point.lat <= self.lat.high
            && self.lng.low <= point.lng
            && point.lng <= self.lng.high
    }

    /// The smallest bounds around both.
    pub(crate) const fn cover(self, other: Self) -> Self {
        Self {
            lat: self.lat.cover(other.lat),
            lng: self.lng.cover(other.lng),
        }
    }

    pub(crate) fn intersect(self, other: Self) -> Self {
        Self {
            lat: self.lat.intersect(other.lat),
            lng: self.lng.intersect(other.lng),
        }
    }
}

/// A point from which many distances are measured, with the terms that only depend on it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GeoOrigin {
    point: GeoPoint,
    cos_lat: f64,
}

impl GeoOrigin {
    pub(crate) fn new(point: GeoPoint) -> Self {
        Self {
            point,
            cos_lat: point.lat.to_radians().cos(),
        }
    }

    fn distance_meters(self, other: GeoPoint) -> f64 {
        let dlat = (other.lat - self.point.lat).to_radians();
        let dlng = (other.lng - self.point.lng).to_radians();

        let sin_dlat = (dlat * 0.5).sin();
        let sin_dlng = (dlng * 0.5).sin();
        let h = sin_dlat.mul_add(
            sin_dlat,
            self.cos_lat * other.lat.to_radians().cos() * sin_dlng * sin_dlng,
        );
        let clamped = h.clamp(0.0, 1.0);
        2.0 * EARTH_RADIUS_METERS * clamped.sqrt().asin()
    }

    pub(crate) fn distance_u64(self, other: GeoPoint) -> u64 {
        let meters = self.distance_meters(other);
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
}

/// Selects the points within a distance of a center.
///
/// Points outside the bounding box of the circle are rejected without computing their distance. The
/// box is slightly larger than the circle, so rounding never decides differently from the distance.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RadiusFilter {
    origin: GeoOrigin,
    max_meters: u64,
    max_dlat: f64,
    max_dlng: f64,
}

impl RadiusFilter {
    pub(crate) fn new(center: GeoPoint, max_meters: u64) -> Self {
        // Covers the rounding to whole meters and the error of the distance itself, which stays below
        // a meter even at the opposite side of the Earth.
        const MARGIN_METERS: f64 = 2.0;
        const MARGIN_DEGREES: f64 = 1e-5;

        let unbounded = Self {
            origin: GeoOrigin::new(center),
            max_meters,
            max_dlat: f64::INFINITY,
            max_dlng: f64::INFINITY,
        };
        let Ok(meters) = u32::try_from(max_meters) else {
            return unbounded;
        };
        let angle = (f64::from(meters) + MARGIN_METERS) / EARTH_RADIUS_METERS;
        let max_dlat = angle.to_degrees() + MARGIN_DEGREES;
        // A circle that contains a pole reaches every longitude.
        let max_dlng = if center.lat.abs() + max_dlat < 90.0 {
            (angle.sin() / unbounded.origin.cos_lat).asin().to_degrees() + MARGIN_DEGREES
        } else {
            f64::INFINITY
        };
        Self {
            max_dlat,
            max_dlng,
            ..unbounded
        }
    }

    /// Returns coordinates that cover the circle.
    pub(crate) fn bounds(&self) -> GeoBounds {
        // More than the error of adding degrees here instead of subtracting them in `contains`.
        const MARGIN_DEGREES: f64 = 1e-9;

        let around = |center: f64, distance: f64| {
            let distance = distance + MARGIN_DEGREES;
            ValueRange::new(center - distance, center + distance)
        };
        let center = self.origin.point;
        let mut lng = around(center.lng, self.max_dlng);
        if lng.low <= -180.0 || lng.high >= 180.0 {
            // The circle may continue on the other side of the antimeridian.
            lng = ValueRange::new(-180.0, 180.0);
        }
        GeoBounds {
            lat: around(center.lat, self.max_dlat),
            lng,
        }
    }

    #[inline]
    pub(crate) fn contains(&self, point: GeoPoint) -> bool {
        if (point.lat - self.origin.point.lat).abs() > self.max_dlat {
            return false;
        }
        let dlng = (point.lng - self.origin.point.lng).abs();
        if dlng.min(360.0 - dlng) > self.max_dlng {
            return false;
        }
        self.origin.distance_u64(point) <= self.max_meters
    }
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

    pub(crate) const fn bounds(self) -> GeoBounds {
        GeoBounds {
            lat: ValueRange::new(self.p1_lat.min(self.p2_lat), self.p1_lat.max(self.p2_lat)),
            lng: ValueRange::new(self.p1_lng.min(self.p2_lng), self.p1_lng.max(self.p2_lng)),
        }
    }

    /// Returns `true` if `point` lies inside (or on the boundary of) this bounding box.
    #[must_use]
    pub const fn contains(self, point: GeoPoint) -> bool {
        self.bounds().contains(point)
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

/// A polygon that rejects most points outside of it without looking at every edge.
pub(crate) struct BoundedPolygon {
    polygon: GeoPolygon,
    bounds: GeoBounds,
}

impl BoundedPolygon {
    pub(crate) fn new(polygon: GeoPolygon) -> Self {
        let around = |value: f64| ValueRange::new(value - SEGMENT_EPSILON, value + SEGMENT_EPSILON);
        let points = &polygon.points;
        let mut bounds = GeoBounds::NOWHERE;
        for point in points {
            bounds = bounds.cover(GeoBounds {
                lat: around(point.lat),
                lng: around(point.lng),
            });
        }
        // Ray casting skips edges this flat, so points to the left of such a polygon can cross an odd
        // number of the others and count as inside. Leave them to it.
        let flat_edge = points
            .iter()
            .zip(points.iter().cycle().skip(1))
            .map(|(a, b)| (a.lat - b.lat).abs())
            .any(|height| height > 0.0 && height <= f64::EPSILON);
        if flat_edge {
            bounds.lng.low = f64::NEG_INFINITY;
        }
        Self { polygon, bounds }
    }

    pub(crate) const fn bounds(&self) -> GeoBounds {
        self.bounds
    }

    pub(crate) fn contains(&self, point: GeoPoint) -> bool {
        self.bounds.contains(point) && self.polygon.contains(point)
    }
}

/// Distance in degrees from an edge up to which a point counts as being on it.
const SEGMENT_EPSILON: f64 = 1e-12;

fn point_on_segment(p: GeoPoint, a: GeoPoint, b: GeoPoint) -> bool {
    let min_lat = a.lat.min(b.lat) - SEGMENT_EPSILON;
    let max_lat = a.lat.max(b.lat) + SEGMENT_EPSILON;
    let min_lng = a.lng.min(b.lng) - SEGMENT_EPSILON;
    let max_lng = a.lng.max(b.lng) + SEGMENT_EPSILON;
    if p.lat < min_lat || p.lat > max_lat || p.lng < min_lng || p.lng > max_lng {
        return false;
    }
    let cross = (b.lng - a.lng).mul_add(-(p.lat - a.lat), (b.lat - a.lat) * (p.lng - a.lng));
    cross.abs() <= SEGMENT_EPSILON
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

/// Finds the same radius as [`compute_minimum_around_radius_cutoff`], but remembers only the shortest
/// distances: a search without words may offer the distance of every document in the index.
pub(crate) struct NearestDistances {
    wanted: usize,
    /// The longest of them is on top.
    shortest: BinaryHeap<u64>,
}

impl NearestDistances {
    pub(crate) fn new(wanted: usize) -> Self {
        Self {
            wanted: wanted.max(1),
            shortest: BinaryHeap::new(),
        }
    }

    pub(crate) fn push(&mut self, distance: u64) {
        if self.shortest.len() < self.wanted {
            self.shortest.push(distance);
        } else if let Some(mut longest) = self.shortest.peek_mut()
            && distance < *longest
        {
            *longest = distance;
        }
    }

    /// Returns the shortest radius from `min_radius` up that holds as many documents as wanted.
    pub(crate) fn radius_from(&self, min_radius: u64) -> u64 {
        self.shortest
            .peek()
            .map_or(min_radius, |&longest| longest.max(min_radius))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns a deterministic pseudo random number in `0.0..1.0`.
    fn next_unit(state: &mut u64) -> f64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        f64::from(u32::try_from(*state >> 32).unwrap_or(0)) / f64::from(u32::MAX)
    }

    #[test]
    fn radius_filter_agrees_with_the_distance() {
        let centers = [
            (35.0, 135.0),
            (0.0, 0.0),
            (-33.9, 179.999),
            (51.5, -179.999),
            (89.9, 10.0),
            (-90.0, 0.0),
            (66.0, 180.0),
        ];
        let radii = [
            0,
            1,
            1_000,
            50_000,
            2_670_000,
            9_000_000,
            20_015_086,
            u64::MAX,
        ];
        let mut state = 7_u64;
        let mut near_the_edge = 0_u32;
        for (lat, lng) in centers {
            let center = GeoPoint::new(lat, lng);
            for radius in radii {
                let filter = RadiusFilter::new(center, radius);
                let meters = f64::from(u32::try_from(radius).unwrap_or(20_015_086));
                // Spreads the points over an area a little larger than the circle.
                let reach = (meters / EARTH_RADIUS_METERS)
                    .to_degrees()
                    .mul_add(1.2, 1e-5);
                for _ in 0..4_000 {
                    let dlat = (next_unit(&mut state) - 0.5) * 2.0 * reach;
                    let stretch = 1.0 / center.lat.to_radians().cos().max(0.01);
                    let dlng = (next_unit(&mut state) - 0.5) * 2.0 * reach * stretch;
                    let wrapped = (center.lng + dlng + 180.0).rem_euclid(360.0) - 180.0;
                    let point = GeoPoint::new((center.lat + dlat).clamp(-90.0, 90.0), wrapped);
                    let distance = haversine_distance_u64(center, point);
                    assert_eq!(
                        filter.contains(point),
                        distance <= radius,
                        "center {center:?} point {point:?} distance {distance} radius {radius}"
                    );
                    near_the_edge += u32::from(distance.abs_diff(radius) <= radius / 100);
                }
                // The outermost points of the circle in all four directions.
                for bearing in 0..4_000_u32 {
                    let angle = f64::from(bearing) / 4_000.0 * std::f64::consts::TAU;
                    let arc = meters / EARTH_RADIUS_METERS;
                    let lat1 = center.lat.to_radians();
                    let sin_lat2 = lat1
                        .sin()
                        .mul_add(arc.cos(), lat1.cos() * arc.sin() * angle.cos());
                    let lat2 = sin_lat2.clamp(-1.0, 1.0).asin();
                    let lng2 = (angle.sin() * arc.sin() * lat1.cos())
                        .atan2(lat1.sin().mul_add(-lat2.sin(), arc.cos()))
                        .to_degrees();
                    let wrapped = (center.lng + lng2 + 180.0).rem_euclid(360.0) - 180.0;
                    let point = GeoPoint::new(lat2.to_degrees(), wrapped);
                    let distance = haversine_distance_u64(center, point);
                    assert_eq!(
                        filter.contains(point),
                        distance <= radius,
                        "center {center:?} edge point {point:?} distance {distance} radius {radius}"
                    );
                }
            }
        }
        assert!(near_the_edge > 1_000, "only {near_the_edge} points");
    }

    #[test]
    fn bounded_polygon_agrees_with_ray_casting() {
        let mut state = 11_u64;
        let mut inside = 0_u32;
        for vertices in [3_usize, 4, 5, 9, 40] {
            for _ in 0..40 {
                // A coarse grid makes flat edges, repeated vertices and points on edges common.
                let points: Vec<GeoPoint> = (0..vertices)
                    .map(|_| {
                        let lat = (next_unit(&mut state) * 8.0).round();
                        let lng = (next_unit(&mut state) * 8.0).round();
                        GeoPoint::new(lat - 4.0, lng - 4.0)
                    })
                    .collect();
                let polygon = GeoPolygon { points };
                let bounded = BoundedPolygon::new(polygon.clone());
                for step in 0..2_000_u32 {
                    let mut lat = next_unit(&mut state).mul_add(10.0, -5.0);
                    let mut lng = next_unit(&mut state).mul_add(10.0, -5.0);
                    if step % 4 == 0 {
                        lat = lat.round();
                        lng = lng.round();
                    }
                    let point = GeoPoint::new(lat, lng);
                    let expected = polygon.contains(point);
                    assert_eq!(bounded.contains(point), expected, "{polygon:?} {point:?}");
                    inside += u32::from(expected);
                }
            }
        }
        assert!(inside > 1_000, "only {inside} points");
    }

    #[test]
    fn bounded_polygon_agrees_when_an_edge_is_too_flat_to_cross() {
        let polygon = GeoPolygon {
            points: vec![
                GeoPoint::new(-1e-17, 1.0),
                GeoPoint::new(1e-17, 2.0),
                GeoPoint::new(3.0, 3.0),
            ],
        };
        let bounded = BoundedPolygon::new(polygon.clone());
        for lng in [-5.0, 0.0, 1.5, 2.5, 5.0] {
            for lat in [-1.0, -1e-18, 0.0, 1e-18, 1.0, 4.0] {
                let point = GeoPoint::new(lat, lng);
                assert_eq!(
                    bounded.contains(point),
                    polygon.contains(point),
                    "{point:?}"
                );
            }
        }
    }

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

    #[test]
    fn nearest_distances_find_the_same_radius_as_sorting_all() {
        let mut state = 7;
        let distances: Vec<u64> = (0..500_u32)
            .map(|_| u64::from(next_unit(&mut state) < 0.5) + (state >> 52))
            .collect();
        for count in [0, 1, 2, 5, 100, 500] {
            let offered = distances.get(..count).unwrap_or(&[]);
            for wanted in [0, 1, 2, 5, 99, 100, 101, usize::MAX] {
                let mut nearest = NearestDistances::new(wanted);
                for &distance in offered {
                    nearest.push(distance);
                }
                for min_radius in [0, 1, 300, 2_000, 5_000] {
                    let mut all = offered.to_vec();
                    assert_eq!(
                        nearest.radius_from(min_radius),
                        compute_minimum_around_radius_cutoff(&mut all, min_radius, wanted),
                        "count={count} wanted={wanted} min_radius={min_radius}"
                    );
                }
            }
        }
    }
}
