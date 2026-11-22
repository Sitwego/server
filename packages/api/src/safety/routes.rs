//! Road geometry for the incident map, from the same OSRM server the fare
//! estimate uses (`ROUTES_API_URL`).
//!
//! The car's stored trail (`ride_history`) is a handful of GPS fixes, which
//! drawn as-is are straight lines across buildings. Two lines that follow
//! roads instead:
//!
//! * **the car's route**: the fixes map-matched to roads (`/match`), or failing
//!   that routed through as waypoints (`/route`);
//! * **the planned route**: pickup -> destination as booked, kept on the
//!   incident snapshot when it is created, else routed on demand.
//!
//! Both are best-effort. The incident page polls every 3 s, so results are
//! cached in Redis (a failure for a minute, so a down OSRM is not hammered),
//! and every call has a hard timeout: a slow or missing routing server must
//! degrade the map to straight lines, never delay the page an agent is
//! working an emergency from.

use std::sync::Arc;
use std::time::Duration;

use tracing::warn;
use utils::http_reqwest::ReqwClient;

use crate::APIContext;
use crate::queries::safety::parse_geojson_points;

type Line = Vec<[f64; 2]>;

const OSRM_TIMEOUT: Duration = Duration::from_secs(3);
/// OSRM accepts more, but a trace this dense already follows every turn.
const MAX_WAYPOINTS: usize = 40;
const ROUTE_TTL_S: i64 = 24 * 60 * 60;
const FAILURE_TTL_S: i64 = 60;

fn osrm_base() -> String {
    std::env::var("ROUTES_API_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:5000".to_string())
        .trim_end_matches('/')
        .to_string()
}

/// Keeps the first and last point and an even spread in between.
pub fn downsample(points: &[[f64; 2]], max: usize) -> Line {
    if points.len() <= max || max < 2 {
        return points.to_vec();
    }
    let step = (points.len() - 1) as f64 / (max - 1) as f64;
    (0..max)
        .map(|i| {
            points[((i as f64 * step).round() as usize).min(points.len() - 1)]
        })
        .collect()
}

/// `routes[0].geometry` or `matchings[*].geometry` from an OSRM response,
/// concatenated, as `[lng, lat]`.
pub fn parse_osrm_geometry(body: &str) -> Line {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    if value["code"].as_str() != Some("Ok") {
        return Vec::new();
    }
    let geometries: Vec<&serde_json::Value> =
        match value["matchings"].as_array() {
            Some(m) => m.iter().map(|m| &m["geometry"]).collect(),
            None => value["routes"]
                .as_array()
                .and_then(|r| r.first())
                .map(|r| vec![&r["geometry"]])
                .unwrap_or_default(),
        };
    geometries
        .into_iter()
        .flat_map(|g| parse_geojson_points(&g.to_string()))
        .collect()
}

async fn osrm(service: &str, points: &[[f64; 2]], query: &str) -> Option<Line> {
    if points.len() < 2 {
        return None;
    }
    let coords = points
        .iter()
        .map(|[lng, lat]| format!("{lng:.6},{lat:.6}"))
        .collect::<Vec<_>>()
        .join(";");
    let url = format!("{}/{service}/v1/driving/{coords}?{query}", osrm_base());
    let client = ReqwClient::builder().timeout(OSRM_TIMEOUT).build().ok()?;
    let body = client.get(url).send().await.ok()?.text().await.ok()?;
    Some(parse_osrm_geometry(&body)).filter(|line| line.len() >= 2)
}

/// GPS fixes snapped to the roads the car actually took.
async fn match_trace(trail: &[[f64; 2]]) -> Option<Line> {
    let pts = downsample(trail, MAX_WAYPOINTS);
    // `gaps=ignore`: fixes can be minutes apart; `tidy`: drop jitter.
    let radiuses = vec!["50"; pts.len()].join(";");
    osrm(
        "match",
        &pts,
        &format!("overview=full&geometries=geojson&gaps=ignore&tidy=true&radiuses={radiuses}"),
    )
    .await
}

async fn route_through(points: &[[f64; 2]]) -> Option<Line> {
    osrm(
        "route",
        &downsample(points, MAX_WAYPOINTS),
        "overview=full&geometries=geojson&continue_straight=true",
    )
    .await
}

/// Reads `key` from Redis, else computes and caches it. `None` (OSRM down,
/// no match) is cached briefly as an empty line.
async fn cached<F, Fut>(
    ctx: &Arc<APIContext>,
    key: &str,
    compute: F,
) -> Option<Line>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Option<Line>>,
{
    if let Ok(Some(line)) = ctx.redis.get_key::<Line>(key).await {
        return Some(line).filter(|l| !l.is_empty());
    }
    let line = compute().await;
    let ttl = if line.is_some() {
        ROUTE_TTL_S
    } else {
        FAILURE_TTL_S
    };
    if let Err(err) =
        ctx.redis.set_key(key, line.clone().unwrap_or_default(), ttl).await
    {
        warn!(tag = "safety", key, error = ?err, "Failed to cache route");
    }
    line
}

/// The car's trail along roads. Keyed by point count, so it is recomputed as
/// new fixes arrive and served from cache in between.
pub async fn car_route(
    ctx: &Arc<APIContext>,
    incident_id: &str,
    trail: &[[f64; 2]],
) -> Option<Line> {
    if trail.len() < 2 {
        return None;
    }
    let key = format!("safety:route:car:{incident_id}:{}", trail.len());
    cached(ctx, &key, || async {
        match match_trace(trail).await {
            Some(line) => Some(line),
            None => route_through(trail).await,
        }
    })
    .await
}

/// Pickup -> destination by road, for incidents whose snapshot predates
/// storing it, or whose ride's cached route had already expired.
pub async fn planned_route(
    ctx: &Arc<APIContext>,
    incident_id: &str,
    pickup: [f64; 2],
    dropoff: [f64; 2],
) -> Option<Line> {
    let key = format!("safety:route:planned:{incident_id}");
    cached(ctx, &key, || async move {
        route_through(&[pickup, dropoff]).await
    })
    .await
}

/// The booked route the dispatcher cached for the ride (`ride::path::id`),
/// downsampled for the snapshot. Gone after the cache TTL, hence copied onto
/// the incident when it is created.
pub async fn booked_route(
    ctx: &Arc<APIContext>,
    ride_id: &str,
) -> Option<Line> {
    let cached: crate::dispatch::state_machine::RideSearchResult = ctx
        .redis
        .get_key(&crate::cache::keys::ride_path_key_id(ride_id))
        .await
        .ok()
        .flatten();
    let (line, ..) = cached?;
    let points: Line = line.into_iter().map(|(lng, lat)| [lng, lat]).collect();
    Some(downsample(&points, 400)).filter(|l| l.len() >= 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downsample_keeps_ends_and_spreads() {
        let pts: Line = (0..100).map(|i| [i as f64, 0.0]).collect();
        let out = downsample(&pts, 5);
        assert_eq!(out.len(), 5);
        assert_eq!(out.first(), Some(&[0.0, 0.0]));
        assert_eq!(out.last(), Some(&[99.0, 0.0]));
        assert_eq!(downsample(&pts[..3], 5).len(), 3);
    }

    #[test]
    fn parses_route_and_match_responses() {
        let route = r#"{"code":"Ok","routes":[{"geometry":{"type":"LineString","coordinates":[[36.8,-1.2],[36.9,-1.3]]}}]}"#;
        assert_eq!(
            parse_osrm_geometry(route),
            vec![[36.8, -1.2], [36.9, -1.3]]
        );

        let matched = r#"{"code":"Ok","matchings":[
            {"geometry":{"type":"LineString","coordinates":[[1.0,1.0],[2.0,2.0]]}},
            {"geometry":{"type":"LineString","coordinates":[[3.0,3.0],[4.0,4.0]]}}]}"#;
        assert_eq!(parse_osrm_geometry(matched).len(), 4);

        assert!(parse_osrm_geometry(r#"{"code":"NoMatch"}"#).is_empty());
        assert!(parse_osrm_geometry("<html>").is_empty());
    }
}
