//! Feature-off stubs for Moonbase features remux does not implement: anime
//! markers, server-side PIN and watch parties.
//!
//! Each route answers what Moonbase answers when the feature is off or
//! unconfigured, so the client stops asking instead of retrying a 404 (which
//! also trips CrowdSec's http-probing scenario). Field names and casing are
//! Moonbase's (camelCase / lowercase).

use std::collections::BTreeMap;

use axum::{
    Json,
    extract::Query,
    response::{IntoResponse, Response},
};
use remux_macros::get;
use serde::{Deserialize, Serialize};

use crate::db::auth::AuthSession;

/// Query accepted (and ignored) by the stubs; unknown params are fine.
#[derive(Debug, Default, Deserialize)]
pub struct IgnoredQuery {}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct AnimeItemMarkers {
    enabled: bool,
    items: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct AnimeSeriesMarkers {
    enabled: bool,
    matched: bool,
    episodes: BTreeMap<String, String>,
    seasons: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct PinStatus {
    enabled: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct WatchPartyConfig {
    enabled: bool,
    chat: bool,
    reactions: bool,
    alerts: bool,
    everyone_control_allowed: bool,
    max_members: u32,
    version: u32,
}

/// Feature-off stub for Moonbase parity (avoids 404 retry storms). Moonbase
/// checks "disabled" before validating `ids`, so this answers even with no ids.
#[get("/moonfin/animemarkers/items")]
pub async fn moonfin_anime_markers_items(
    _session: AuthSession,
    Query(_q): Query<IgnoredQuery>,
) -> Response {
    Json(AnimeItemMarkers {
        enabled: false,
        items: BTreeMap::new(),
    })
    .into_response()
}

/// Feature-off stub for Moonbase parity (avoids 404 retry storms). Moonbase's
/// disabled answer for a series includes `matched`, `episodes` and `seasons`.
#[get("/moonfin/animemarkers/series")]
pub async fn moonfin_anime_markers_series(
    _session: AuthSession,
    Query(_q): Query<IgnoredQuery>,
) -> Response {
    Json(AnimeSeriesMarkers {
        enabled: false,
        matched: false,
        episodes: BTreeMap::new(),
        seasons: BTreeMap::new(),
    })
    .into_response()
}

/// Feature-off stub for Moonbase parity (avoids 404 retry storms). Server-side
/// PINs are not stored, so no user has one (`enabled: false`); clients fall
/// back to their local PIN.
#[get("/moonfin/pin")]
pub async fn moonfin_pin_status(_session: AuthSession) -> Response {
    Json(PinStatus { enabled: false }).into_response()
}

/// Feature-off stub for Moonbase parity (avoids 404 retry storms). Watch
/// parties are off. Mirrors `WatchPartyEngine.Config()`, which Moonbase
/// serializes with snake_case keys (a `Dictionary`, no naming policy); the
/// sub-settings carry `WatchPartySettings` defaults and `version` is 1.
#[get("/moonfin/watchparty/config")]
pub async fn moonfin_watch_party_config(_session: AuthSession) -> Response {
    Json(WatchPartyConfig {
        enabled: false,
        chat: true,
        reactions: true,
        alerts: true,
        everyone_control_allowed: true,
        max_members: 20,
        version: 1,
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use crate::api::moonfin_test_support::Harness;
    use http::StatusCode;
    use serde_json::{Value, json};

    async fn ok_json(path: &str) -> Value {
        let h = Harness::new().await;
        h.server
            .get(path)
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let resp = h
            .get(&h.token, path)
            .await;
        resp.assert_status_ok();
        resp.json::<Value>()
    }

    #[tokio::test]
    async fn anime_item_markers_are_off_even_without_ids() {
        let expected = json!({ "enabled": false, "items": {} });
        assert_eq!(ok_json("/Moonfin/AnimeMarkers/Items").await, expected);
        assert_eq!(ok_json("/Moonfin/AnimeMarkers/Items?ids=").await, expected);
    }

    #[tokio::test]
    async fn anime_series_markers_are_off() {
        let body = ok_json("/Moonfin/AnimeMarkers/Series?seriesId=abc").await;
        assert_eq!(
            body,
            json!({ "enabled": false, "matched": false, "episodes": {}, "seasons": {} })
        );
    }

    #[tokio::test]
    async fn pin_is_not_set() {
        assert_eq!(ok_json("/Moonfin/Pin").await, json!({ "enabled": false }));
    }

    #[tokio::test]
    async fn watch_party_is_off() {
        assert_eq!(
            ok_json("/Moonfin/WatchParty/Config").await,
            json!({
                "enabled": false,
                "chat": true,
                "reactions": true,
                "alerts": true,
                "everyone_control_allowed": true,
                "max_members": 20,
                "version": 1
            })
        );
    }
}
