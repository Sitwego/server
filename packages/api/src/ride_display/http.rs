//! `GET /api/rides/display`: the caller's current ride display snapshot.
//!
//! The rider app's recovery read: on launch, on returning to the foreground,
//! after the realtime stream reconnects and when the notification is opened.
//! It takes no ride id. The ride is found from the signed-in caller, so one
//! rider can never read another's. `snapshot: null` means there is nothing to
//! show, and the app clears whatever it still has.

use std::sync::Arc;

use axum::Json;
use axum::extract::Extension;
use axum::http::HeaderMap;
use chrono::Utc;
use redis_store::r_types::AppError;
use serde::Serialize;

use super::{Snapshot, publish};
use crate::APIContext;

/// Counters the app reports with each read. Bounded and numeric, so nothing
/// personal can travel in it.
pub const CLIENT_STATS_HEADER: &str = "x-live-update-stats";
const MAX_CLIENT_STATS: usize = 16;

#[derive(Debug, Serialize)]
pub struct DisplayResp {
    /// The server is generating snapshots. When false the app clears any
    /// display and expects no pushes.
    pub enabled: bool,
    /// The app may render them: the remote kill switch for the mobile side.
    pub render_enabled: bool,
    pub server_time: i64,
    pub snapshot: Option<Snapshot>,
}

/// `accepted=12,duplicate=3` → the pairs whose value is a number.
pub fn parse_client_stats(header: &str) -> Vec<(String, u64)> {
    header
        .split(',')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            let name = name.trim();
            let named = !name.is_empty()
                && name.len() <= 32
                && name.chars().all(|c| c.is_ascii_lowercase() || c == '_');
            named.then_some(())?;
            Some((name.to_string(), value.trim().parse().ok()?))
        })
        .take(MAX_CLIENT_STATS)
        .collect()
}

pub async fn get_display(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(caller_id): Extension<String>,
    headers: HeaderMap,
) -> Result<Json<DisplayResp>, AppError> {
    if let Some(stats) = headers
        .get(CLIENT_STATS_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(parse_client_stats)
        .filter(|stats| !stats.is_empty())
    {
        tracing::info!(
            tag = "ride_display_client_stats",
            stats = ?stats,
            "Rider app ride display counters"
        );
    }

    let enabled = ctx.config.live_updates_enabled;
    let snapshot = if enabled {
        publish::read_for_rider(&ctx, &caller_id).await?
    } else {
        None
    };
    Ok(Json(DisplayResp {
        enabled,
        render_enabled: enabled && ctx.config.live_update_render_enabled,
        server_time: Utc::now().timestamp_millis(),
        snapshot,
    }))
}

#[cfg(test)]
mod tests {
    use super::parse_client_stats;

    #[test]
    fn only_named_numeric_counters_are_kept() {
        assert_eq!(
            parse_client_stats("accepted=12, duplicate=3,bad name=1,x=abc,=4"),
            vec![("accepted".to_string(), 12), ("duplicate".to_string(), 3)]
        );
        assert!(parse_client_stats("").is_empty());
        assert_eq!(parse_client_stats(&"a=1,".repeat(40)).len(), 16);
    }
}
