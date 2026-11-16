//! Small read-only Moonfin routes: `GET /Moonfin/Genres`,
//! `GET /Moonfin/Libraries/CheckWriteAccess`, `GET /Moonfin/Discovery[/discover]`
//! and `GET /Moonfin/Assets/{fileName}`.
//!
//! Wire behaviour follows Moonbase 3.1.0 (`MoonfinController`,
//! `MoonfinDiscoveryController`, `MoonfinAssetsController`).

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use remux_macros::get;
use serde::Serialize;
use serde_json::json;

use crate::{AppState, db, db::auth::AuthSession};

// ---------------------------------------------------------------------------
// Genres
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct GenreDto {
    /// Dashless ("N" format) id, as Moonbase emits.
    id: String,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct GenreList {
    items: Vec<GenreDto>,
}

/// Genres visible to the caller (Movie + Series genres, not music genres),
/// sorted by name case-insensitively. The user's policy filter rules apply.
#[get("/moonfin/genres")]
pub async fn genres(State(state): State<AppState>, session: AuthSession) -> Response {
    let policy = session
        .user
        .policy
        .as_ref()
        .and_then(|p| {
            p.filter_rules
                .as_ref()
        })
        .cloned();
    let result = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &db::MediaFilter {
            kind: Some(vec![db::MediaKind::Genre]),
            policy_filter: policy,
            user_id: Some(
                session
                    .user
                    .id,
            ),
            ..Default::default()
        },
    )
    .await;
    let records = match result {
        Ok(r) => r.records,
        Err(e) => {
            tracing::error!("moonfin genres: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let mut items: Vec<GenreDto> = records
        .into_iter()
        .filter(|g| {
            !g.title
                .trim()
                .is_empty()
        })
        .map(|g| GenreDto {
            id: g
                .id
                .simple()
                .to_string(),
            name: g.title,
        })
        .collect();
    items.sort_by_key(|g| {
        g.name
            .to_lowercase()
    });
    Json(GenreList { items }).into_response()
}

// ---------------------------------------------------------------------------
// Libraries/CheckWriteAccess
// ---------------------------------------------------------------------------

/// Moonbase (admin only) probes the filesystem paths of every library that has
/// `SaveLocalMetadata` on and reports the ones it cannot write to. Remux
/// libraries are virtual: nothing is ever saved next to media, so no library
/// qualifies and the report is always empty. Non-admins get 403.
#[get("/moonfin/libraries/checkwriteaccess")]
pub async fn check_write_access(session: AuthSession) -> Response {
    if !session
        .user
        .is_admin
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    Json(json!([])).into_response()
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// Anonymous, like Moonbase: same-origin server metadata for the web plugin's
/// discovery proxy mode. Moonbase's shape plus a `remux.version` extension.
#[get("/moonfin/discovery")]
pub async fn discovery(State(state): State<AppState>, headers: HeaderMap) -> Response {
    discover(state, headers).await
}

#[get("/moonfin/discovery/discover")]
pub async fn discovery_discover(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    discover(state, headers).await
}

async fn discover(state: AppState, headers: HeaderMap) -> Response {
    let name = db::Settings::get_config(
        &state
            .ctx
            .db,
    )
    .await
    .ok()
    .and_then(|c| c.server_name)
    .filter(|n| {
        !n.trim()
            .is_empty()
    })
    .unwrap_or_else(|| "Jellyfin".to_string());
    let address = crate::api::system::request_local_address(
        &headers,
        state
            .ctx
            .config
            .port,
    );
    (
        [
            (header::CACHE_CONTROL, "no-store, no-cache, must-revalidate"),
            (header::PRAGMA, "no-cache"),
            (header::EXPIRES, "0"),
        ],
        Json(json!([{
            "id": "jellyfin-local",
            "name": name,
            "address": address,
            "type": "Jellyfin",
            "remux": { "version": env!("CARGO_PKG_VERSION") },
        }])),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Assets
// ---------------------------------------------------------------------------

macro_rules! assets {
    ($($name:literal),* $(,)?) => {
        /// Allowlist of the assets Moonbase bundles (rating-provider icons and
        /// the plugin logo). Anything else is a 404, so no path is ever built
        /// from the request.
        const ASSETS: &[(&str, &[u8])] = &[
            $(($name, include_bytes!(concat!("../../assets/moonfin/", $name))),)*
        ];
    };
}

assets!(
    "anilist.svg",
    "icon.png",
    "imdb.svg",
    "letterboxd.svg",
    "logo.png",
    "mal.svg",
    "metacritic-score.svg",
    "metacritic-user.svg",
    "metacritic.svg",
    "rogerebert.svg",
    "rt-audience-down.svg",
    "rt-audience-up.svg",
    "rt-certified.svg",
    "rt-fresh.svg",
    "rt-rotten.svg",
    "rt-verified.svg",
    "tmdb.svg",
    "trakt.svg",
);

fn content_type(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .unwrap_or("")
    {
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

/// Anonymous (the config page loads these via `<img>`). Lookup is
/// case-insensitive, as in Moonbase.
#[get("/moonfin/assets/{file_name}")]
pub async fn asset(Path(file_name): Path<String>) -> Response {
    let Some((name, bytes)) = ASSETS
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(&file_name))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, content_type(name)),
            (header::CACHE_CONTROL, "public,max-age=31536000,immutable"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        *bytes,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::moonfin_test_support::Harness;
    use serde_json::Value;

    #[tokio::test]
    async fn genres_shape_and_auth() {
        let h = Harness::new().await;
        h.server
            .get("/Moonfin/Genres")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let r = h
            .get(&h.token, "/Moonfin/Genres")
            .await;
        r.assert_status_ok();
        assert_eq!(r.json::<Value>(), json!({ "Items": [] }));
    }

    #[tokio::test]
    async fn check_write_access_admin_empty_nonadmin_forbidden() {
        let h = Harness::new().await;
        let r = h
            .get(&h.token, "/Moonfin/Libraries/CheckWriteAccess")
            .await;
        r.assert_status_ok();
        assert_eq!(r.json::<Value>(), json!([]));
        let other = h
            .second_user()
            .await;
        h.get(&other, "/Moonfin/Libraries/CheckWriteAccess")
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn discovery_is_anonymous_on_both_paths() {
        let h = Harness::new().await;
        for p in ["/Moonfin/Discovery", "/Moonfin/Discovery/discover"] {
            let r = h
                .server
                .get(p)
                .await;
            r.assert_status_ok();
            let b = r.json::<Value>();
            assert_eq!(b[0]["id"], "jellyfin-local");
            assert_eq!(b[0]["type"], "Jellyfin");
            assert!(
                b[0]["address"]
                    .as_str()
                    .unwrap()
                    .starts_with("http")
            );
            assert_eq!(b[0]["remux"]["version"], env!("CARGO_PKG_VERSION"));
        }
    }

    #[tokio::test]
    async fn assets_serve_allowlist_only() {
        let h = Harness::new().await;
        let r = h
            .server
            .get("/Moonfin/Assets/icon.png")
            .await;
        r.assert_status_ok();
        assert_eq!(r.header("content-type"), "image/png");
        assert_eq!(&r.as_bytes()[..4], b"\x89PNG");
        let r = h
            .server
            .get("/Moonfin/Assets/IMDB.svg")
            .await;
        r.assert_status_ok();
        assert_eq!(r.header("content-type"), "image/svg+xml");
        for bad in ["nope.png", "..%2FCargo.toml", "%2e%2e", "a%5Cb.png"] {
            h.server
                .get(&format!("/Moonfin/Assets/{bad}"))
                .await
                .assert_status(StatusCode::NOT_FOUND);
        }
    }
}
