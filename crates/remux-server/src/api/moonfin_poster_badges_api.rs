//! Moonfin poster badges routes (`/Moonfin/PosterBadges/...`), a port of
//! Moonbase's `PosterBadgesController`.
//!
//! * `GET Items?ids=&profile=` — the badges the admin's rules give each
//!   item, keyed by the id the client sent. Items with no badge, unknown
//!   items, items the user's library access and policy hide, series, seasons
//!   and collections are left out. With no rules for this viewer the answer
//!   is `{enabled:false, version, items:{}}` so clients stop asking.
//! * `POST Test` (admin) — tries the rules on the admin page, saved or not,
//!   on one movie or episode.
//! * `GET Presets` (admin) — the built-in labels.
//! * `GET|PUT /moonfin/admin/posterbadges` (admin) — the rules and the
//!   default look. Remux's own addition: Moonbase keeps them in the plugin
//!   configuration, which remux has no equivalent of.
//!
//! The rules are one server-wide JSON document in the generic `settings`
//! table (key `moonfin_poster_badges`), like the other runtime-editable
//! Moonfin server settings: Moonbase scopes them to the server too, and
//! narrows who sees a label with each rule's `userIds` and `profiles`, not
//! with per-user storage. The engine is in `moonfin_poster_badges`.

use std::collections::BTreeMap;

use axum::{
    Json,
    body::Bytes,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use remux_macros::{get, post, put};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::SqlitePool;
use tracing::debug;
use uuid::Uuid;

use super::{
    items::apply_user_policy,
    moonfin_admin::{json_error, require_admin},
    moonfin_poster_badges::{
        Badge, Config, PRESETS, SourceFile, camel_case_keys, describe_tracks, explain,
        matching_badges, pick_source, rules_for_viewer, rules_version,
    },
    moonfin_settings::internal_error,
};
use crate::{AppState, api, db, db::auth::AuthSession};

const SETTINGS_KEY: &str = "moonfin_poster_badges";
/// Items one request may ask about.
const MAX_IDS: usize = 200;
const MAX_BODY_BYTES: usize = 256 * 1024;
const MAX_RULES: usize = 200;
const MAX_CONDITIONS: usize = 32;
const MAX_TEXT_CHARS: usize = 1024;
const MAX_USER_IDS: usize = 1000;
const NOT_A_LEAF: &str = "Pick a movie or an episode.";

/// The stored rules and look; a missing or unreadable document means none.
pub(crate) async fn load_config(db: &SqlitePool) -> Config {
    match db::Settings::get(db, SETTINGS_KEY).await {
        Ok(Some(json)) => serde_json::from_str(&json).unwrap_or_default(),
        Ok(None) => Config::default(),
        Err(e) => {
            tracing::error!(err = %e, "Failed to load poster badge rules");
            Config::default()
        }
    }
}

/// Only items with a file of their own get badges; a series, season or
/// collection has none to read.
fn leaf_kinds() -> Vec<db::MediaKind> {
    vec![db::MediaKind::Movie, db::MediaKind::Episode]
}

/// The path and tracks badges are read from: the stored copy with the
/// largest picture. A copy with no stored media info gets the same
/// filename-based estimate the item details show, so a poster never says
/// less than the page it opens.
async fn source_file(db: &SqlitePool, media: &mut db::Media) -> Option<SourceFile> {
    let streams = match media
        .streams(db)
        .await
    {
        Ok(streams) => streams,
        Err(e) => {
            debug!(id = %media.id, err = %e, "Poster badges: copies unreadable");
            return None;
        }
    };
    let files = streams
        .into_iter()
        .map(|stream| {
            let filename = stream
                .stream_info
                .as_ref()
                .and_then(|info| {
                    info.filename
                        .clone()
                });
            let mut info = api::MediaSourceInfo::from(stream.clone());
            crate::conversions::apply_filename_guess(&mut info, &stream);
            SourceFile {
                path: filename.or(info.path),
                tracks: info.media_streams,
            }
        })
        .collect();
    pick_source(files)
}

#[derive(Debug, Default, Deserialize)]
pub struct ItemsQuery {
    #[serde(alias = "Ids")]
    ids: Option<String>,
    #[serde(alias = "Profile")]
    profile: Option<String>,
}

/// The badges for up to 200 items, keyed by the id the client sent.
#[get("/moonfin/posterbadges/items")]
pub async fn moonfin_poster_badges_items(
    State(state): State<AppState>,
    session: AuthSession,
    Query(q): Query<ItemsQuery>,
) -> Response {
    let db = &state
        .ctx
        .db;
    let config = load_config(db).await;
    let version = rules_version(&config);
    let user_id = session
        .user
        .id;
    let rules = rules_for_viewer(
        &config.rules,
        Some(user_id),
        q.profile
            .as_deref(),
    );
    if rules.is_empty() {
        // Lets a client stop asking while this viewer has no rules.
        return Json(json!({ "enabled": false, "version": version, "items": {} }))
            .into_response();
    }
    let answer = |items: BTreeMap<String, Vec<Badge>>| {
        Json(json!({
            "enabled": true,
            "version": version,
            "maxPerCorner": config.defaults.max_per_corner(),
            "items": items,
        }))
        .into_response()
    };

    // No ids asks only whether this viewer gets any label, so a client can
    // hide a setting that would do nothing.
    let requested: Vec<&str> = q
        .ids
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        // Capped so one request can't be turned into an unbounded amount of work.
        .take(MAX_IDS)
        .collect();
    if requested.is_empty() {
        return answer(BTreeMap::new());
    }

    let wanted: Vec<(&str, Uuid)> = requested
        .iter()
        .filter_map(|raw| {
            Uuid::parse_str(raw)
                .ok()
                .map(|id| (*raw, id))
        })
        .collect();
    if wanted.is_empty() {
        return answer(BTreeMap::new());
    }

    // Labels come from the file, so a viewer only gets them for items they
    // can see: the same library access and policy as browsing.
    let mut filter = db::MediaFilter {
        id: Some(
            wanted
                .iter()
                .map(|(_, id)| *id)
                .collect(),
        ),
        kind: Some(leaf_kinds()),
        user_id: Some(user_id),
        ..Default::default()
    };
    apply_user_policy(&mut filter, &session.user);
    let visible = match db::Media::get_by_filter(db, &filter).await {
        Ok(result) => result.records,
        Err(e) => return internal_error(e),
    };
    let mut visible: BTreeMap<Uuid, db::Media> = visible
        .into_iter()
        .map(|media| (media.id, media))
        .collect();

    let mut items = BTreeMap::new();
    for (raw, id) in wanted {
        let Some(media) = visible.get_mut(&id) else {
            continue;
        };
        // Unread tracks would pass every "no such track" rule, so the item
        // gets no labels rather than wrong ones.
        let Some(file) = source_file(db, media).await else {
            continue;
        };
        let badges = matching_badges(
            &rules,
            file.path
                .as_deref(),
            Some(&file.tracks),
            &config.defaults,
        );
        if !badges.is_empty() {
            items.insert(raw.to_string(), badges);
        }
    }
    answer(items)
}

/// Tries the rules the admin page holds, saved or not, on one movie or
/// episode: which labels show, why the others don't, and the track values the
/// conditions read.
#[post("/moonfin/posterbadges/test")]
pub async fn moonfin_poster_badges_test(
    State(state): State<AppState>,
    session: AuthSession,
    body: Bytes,
) -> Response {
    if let Some(denied) = require_admin(&session) {
        return denied;
    }
    if body.len() > MAX_BODY_BYTES {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
    }
    let Ok(Value::Object(mut request)) =
        serde_json::from_slice::<Value>(&body).map(camel_case_keys)
    else {
        return json_error(StatusCode::BAD_REQUEST, NOT_A_LEAF);
    };
    let item_id = request
        .get("itemId")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id.trim()).ok());
    let Some(item_id) = item_id else {
        return json_error(StatusCode::BAD_REQUEST, NOT_A_LEAF);
    };
    let config = match parse_config(&mut request) {
        Ok(config) => config.unwrap_or_default(),
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };

    let db = &state
        .ctx
        .db;
    let found = db::Media::get_by_filter(
        db,
        &db::MediaFilter {
            id: Some(vec![item_id]),
            kind: Some(leaf_kinds()),
            ..Default::default()
        },
    )
    .await;
    let mut media = match found {
        Ok(result) => match result
            .records
            .into_iter()
            .next()
        {
            Some(media) => media,
            None => return json_error(StatusCode::BAD_REQUEST, NOT_A_LEAF),
        },
        Err(e) => return internal_error(e),
    };
    let file = source_file(db, &mut media).await;
    let path = file
        .as_ref()
        .and_then(|f| {
            f.path
                .as_deref()
        });
    let tracks = file
        .as_ref()
        .map(|f| {
            f.tracks
                .as_slice()
        });
    let rules: Vec<&_> = config
        .rules
        .iter()
        .collect();

    Json(json!({
        "name": media.title,
        "path": path,
        "tracks": describe_tracks(tracks.unwrap_or_default()),
        "results": explain(&config.rules, path, tracks),
        "badges": matching_badges(&rules, path, tracks, &config.defaults),
        "maxPerCorner": config.defaults.max_per_corner(),
    }))
    .into_response()
}

/// The built-in labels, for the admin page to list.
#[get("/moonfin/posterbadges/presets")]
pub async fn moonfin_poster_badges_presets(session: AuthSession) -> Response {
    if let Some(denied) = require_admin(&session) {
        return denied;
    }
    Json(PRESETS).into_response()
}

fn config_view(config: &Config) -> Value {
    json!({
        "rules": config.rules,
        "defaults": config.defaults,
        "version": rules_version(config),
    })
}

#[get("/moonfin/admin/posterbadges")]
pub async fn moonfin_admin_poster_badges_get(
    State(state): State<AppState>,
    session: AuthSession,
) -> Response {
    if let Some(denied) = require_admin(&session) {
        return denied;
    }
    Json(config_view(
        &load_config(
            &state
                .ctx
                .db,
        )
        .await,
    ))
    .into_response()
}

/// Reads `rules` and `defaults` (also `posterBadgeRules` /
/// `posterBadgeDefaults`, as Moonbase's configuration names them) out of a
/// camel-cased body. `None` when neither is present.
fn parse_config(body: &mut Map<String, Value>) -> Result<Option<Config>, String> {
    let rules = body
        .remove("rules")
        .or_else(|| body.remove("posterBadgeRules"));
    let defaults = body
        .remove("defaults")
        .or_else(|| body.remove("posterBadgeDefaults"));
    if rules.is_none() && defaults.is_none() {
        return Ok(None);
    }
    let mut parts = Map::new();
    if let Some(rules) = rules {
        parts.insert("rules".into(), rules);
    }
    if let Some(defaults) = defaults {
        parts.insert("defaults".into(), defaults);
    }
    serde_json::from_value::<Config>(Value::Object(parts))
        .map(Some)
        .map_err(|e| format!("Invalid poster badge settings: {e}"))
}

/// Bounds on what an admin can store, so one request can't make every poster
/// request expensive.
fn validate(config: &Config) -> Result<(), String> {
    if config
        .rules
        .len()
        > MAX_RULES
    {
        return Err(format!("At most {MAX_RULES} rules"));
    }
    let long = |text: &str| {
        text.chars()
            .count()
            > MAX_TEXT_CHARS
    };
    for rule in &config.rules {
        let texts = [
            Some(
                rule.label
                    .as_str(),
            ),
            Some(
                rule.color
                    .as_str(),
            ),
            rule.preset
                .as_deref(),
            rule.text_color
                .as_deref(),
            rule.style
                .as_deref(),
            rule.size
                .as_deref(),
            rule.corner
                .as_deref(),
            rule.shape
                .as_deref(),
            rule.icon
                .as_deref(),
        ];
        if rule
            .conditions
            .len()
            > MAX_CONDITIONS
            || rule
                .user_ids
                .len()
                > MAX_USER_IDS
            || texts
                .into_iter()
                .flatten()
                .any(long)
            || rule
                .user_ids
                .iter()
                .chain(&rule.profiles)
                .any(|t| long(t))
            || rule
                .conditions
                .iter()
                .any(|c| {
                    [&c.field, &c.match_mode, &c.operator, &c.value]
                        .into_iter()
                        .any(|t| long(t))
                })
        {
            return Err("A rule is too large".into());
        }
    }
    Ok(())
}

/// Replaces the rules and/or the default look; a part left out is kept.
/// Saving no rules switches poster badges off again.
#[put("/moonfin/admin/posterbadges")]
pub async fn moonfin_admin_poster_badges_put(
    State(state): State<AppState>,
    session: AuthSession,
    body: Bytes,
) -> Response {
    if let Some(denied) = require_admin(&session) {
        return denied;
    }
    if body.len() > MAX_BODY_BYTES {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
    }
    let Ok(Value::Object(mut incoming)) =
        serde_json::from_slice::<Value>(&body).map(camel_case_keys)
    else {
        return json_error(StatusCode::BAD_REQUEST, "Body must be a JSON object");
    };
    let has_rules =
        incoming.contains_key("rules") || incoming.contains_key("posterBadgeRules");
    let has_defaults = incoming.contains_key("defaults")
        || incoming.contains_key("posterBadgeDefaults");
    let sent = match parse_config(&mut incoming) {
        Ok(sent) => sent.unwrap_or_default(),
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    if let Err(message) = validate(&sent) {
        return json_error(StatusCode::BAD_REQUEST, message);
    }

    let _write = state
        .ctx
        .moonfin_settings
        .write_lock()
        .await;
    let db = &state
        .ctx
        .db;
    let mut config = load_config(db).await;
    if has_rules {
        config.rules = sent.rules;
    }
    if has_defaults {
        config.defaults = sent.defaults;
    }
    let stored = match serde_json::to_string(&config) {
        Ok(s) => s,
        Err(e) => return internal_error(e),
    };
    if let Err(e) = db::Settings::set(db, SETTINGS_KEY, &stored).await {
        return internal_error(e);
    }
    Json(config_view(&config)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::moonfin_poster_badges::EMPTY_VERSION;
    use crate::api::{
        MediaSourceInfo, MediaStream, MediaStreamType, VideoRangeType,
        moonfin_test_support::{Harness, seed_movie_full},
    };
    use http::{StatusCode, header};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicI64, Ordering};

    fn next_tmdb() -> i64 {
        static NEXT: AtomicI64 = AtomicI64::new(7000);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    fn video(w: i64, h: i64, codec: &str, range: VideoRangeType) -> MediaStream {
        MediaStream {
            type_: MediaStreamType::Video,
            width: Some(w),
            height: Some(h),
            codec: Some(codec.into()),
            video_range_type: Some(range),
            ..Default::default()
        }
    }

    fn audio(codec: &str, channels: i64, profile: Option<&str>) -> MediaStream {
        MediaStream {
            type_: MediaStreamType::Audio,
            codec: Some(codec.into()),
            channels: Some(channels),
            profile: profile.map(Into::into),
            language: Some("eng".into()),
            ..Default::default()
        }
    }

    /// A movie with one stored copy whose media info was probed.
    async fn movie_with(
        h: &Harness,
        title: &str,
        age: Option<i32>,
        filename: &str,
        tracks: Vec<MediaStream>,
    ) -> String {
        let id = seed_movie_full(&h.ctx, title, next_tmdb(), &[], age).await;
        let parent = Uuid::parse_str(&id).unwrap();
        let mut stream = db::Media {
            kind: db::MediaKind::Stream,
            parent_id: Some(parent),
            stream_info: Some(crate::stream::StreamInfo {
                filename: Some(filename.into()),
                ..Default::default()
            }),
            probe_data: Some(MediaSourceInfo {
                media_streams: tracks,
                ..Default::default()
            }),
            ..Default::default()
        };
        stream
            .save(
                &h.ctx
                    .db,
            )
            .await
            .unwrap();
        id
    }

    fn uhd() -> Vec<MediaStream> {
        vec![
            video(3840, 2160, "hevc", VideoRangeType::Hdr10),
            audio("truehd", 8, Some("Dolby TrueHD + Dolby Atmos")),
        ]
    }

    fn hd() -> Vec<MediaStream> {
        vec![
            video(1920, 1080, "h264", VideoRangeType::Sdr),
            audio("aac", 2, None),
        ]
    }

    async fn save_rules(h: &Harness, body: Value) {
        let resp = h
            .server
            .put("/Moonfin/Admin/PosterBadges")
            .add_header(
                header::AUTHORIZATION,
                http::HeaderValue::from_str(
                    &crate::integration_test::auth_header_with_token(&h.token),
                )
                .unwrap(),
            )
            .json(&body)
            .await;
        resp.assert_status_ok();
    }

    async fn items(h: &Harness, token: &str, query: &str) -> Value {
        let resp = h
            .get(token, &format!("/Moonfin/PosterBadges/Items{query}"))
            .await;
        resp.assert_status_ok();
        resp.json::<Value>()
    }

    fn preset_rules() -> Value {
        json!({ "rules": [
            { "label": "4K", "preset": "4k", "color": "#7c3aed" },
            { "label": "Atmos", "preset": "atmos", "corner": "topRight" },
            { "label": "HDR10", "preset": "hdr10" },
            { "label": "1080p", "preset": "1080p" },
        ]})
    }

    async fn restricted_user(h: &Harness, max_rating: i32) -> String {
        let token = h
            .second_user()
            .await;
        let users = h
            .get(&h.token, "/Users")
            .await
            .json::<Value>();
        let second = users
            .as_array()
            .unwrap()
            .iter()
            .find(|u| u["Name"] == "second")
            .unwrap();
        let id = second["Id"]
            .as_str()
            .unwrap();
        let mut policy = second["Policy"].clone();
        policy["MaxParentalRating"] = json!(max_rating);
        h.post(&h.token, &format!("/Users/{id}/Policy"), &policy)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        token
    }

    // ----- unconfigured ------------------------------------------------------

    #[tokio::test]
    async fn unconfigured_server_answers_the_verified_feature_off_body() {
        let h = Harness::new().await;
        h.server
            .get("/Moonfin/PosterBadges/Items?ids=&profile=tv")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let expected =
            json!({ "enabled": false, "version": "9fe99efaf6d4c4c5", "items": {} });
        assert_eq!(items(&h, &h.token, "?ids=&profile=tv").await, expected);
        // Even with ids, even for an item that has a file.
        let id = movie_with(&h, "Dune", None, "Dune.2160p.mkv", uhd()).await;
        assert_eq!(
            items(&h, &h.token, &format!("?ids={id}&profile=tv")).await,
            expected
        );
        assert_eq!(EMPTY_VERSION, "9fe99efaf6d4c4c5");
    }

    // ----- items ---------------------------------------------------------------

    #[tokio::test]
    async fn items_get_their_badges_in_rule_order_with_the_look_filled_in() {
        let h = Harness::new().await;
        let uhd_id = movie_with(&h, "Dune", None, "Dune.2021.2160p.mkv", uhd()).await;
        let hd_id = movie_with(&h, "Heat", None, "Heat.1995.1080p.mkv", hd()).await;
        let plain = seed_movie_full(&h.ctx, "No file", next_tmdb(), &[], None).await;
        save_rules(&h, preset_rules()).await;

        let body = items(
            &h,
            &h.token,
            &format!(
                "?ids={uhd_id},{hd_id},{plain},not-a-guid,{}&profile=tv",
                Uuid::new_v4().simple()
            ),
        )
        .await;
        let version = body["version"]
            .as_str()
            .unwrap();
        assert_eq!(version.len(), 16);
        assert_ne!(version, "9fe99efaf6d4c4c5");
        assert_eq!(body["enabled"], true);
        assert_eq!(body["maxPerCorner"], 2);
        let badge = |label: &str, color: &str, corner: &str| {
            json!({
                "label": label, "color": color, "textColor": "", "style": "solid",
                "opacity": 100, "size": "medium", "corner": corner,
                "shape": "rounded", "icon": ""
            })
        };
        assert_eq!(
            body["items"],
            json!({
                uhd_id.clone(): [
                    badge("4K", "#7C3AED", "topLeft"),
                    badge("Atmos", "#2563EB", "topRight"),
                    badge("HDR10", "#2563EB", "topLeft"),
                ],
                hd_id.clone(): [badge("1080p", "#2563EB", "topLeft")],
            })
        );
    }

    #[tokio::test]
    async fn path_tags_and_the_largest_copy_decide_the_badges() {
        let h = Harness::new().await;
        let id =
            movie_with(&h, "Dune", None, "Dune.2021.IMAX.2160p.REMUX.mkv", hd()).await;
        // A second, larger copy is the one judged.
        let parent = Uuid::parse_str(&id).unwrap();
        let mut big = db::Media {
            kind: db::MediaKind::Stream,
            parent_id: Some(parent),
            idx: Some(1),
            stream_info: Some(crate::stream::StreamInfo {
                filename: Some("Dune.2021.IMAX.2160p.REMUX.mkv".into()),
                ..Default::default()
            }),
            probe_data: Some(MediaSourceInfo {
                media_streams: uhd(),
                ..Default::default()
            }),
            ..Default::default()
        };
        big.save(
            &h.ctx
                .db,
        )
        .await
        .unwrap();
        save_rules(
            &h,
            json!({ "rules": [
                { "label": "REMUX", "preset": "remux" },
                { "label": "IMAX", "preset": "imax" },
                { "label": "4K", "preset": "4k" },
                { "label": "1080p", "preset": "1080p" },
            ]}),
        )
        .await;
        let body = items(&h, &h.token, &format!("?ids={id}")).await;
        let labels: Vec<&str> = body["items"][&id]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                b["label"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(labels, vec!["REMUX", "IMAX", "4K"]);
    }

    #[tokio::test]
    async fn a_title_the_users_policy_hides_never_gets_badges() {
        let h = Harness::new().await;
        let kid = restricted_user(&h, 13).await;
        let mild = movie_with(&h, "Mild", Some(10), "Mild.2160p.mkv", uhd()).await;
        let adult = movie_with(&h, "Adult", Some(17), "Adult.2160p.mkv", uhd()).await;
        save_rules(&h, preset_rules()).await;

        let q = format!("?ids={mild},{adult}");
        let admin = items(&h, &h.token, &q).await;
        assert!(admin["items"][&mild].is_array() && admin["items"][&adult].is_array());
        let restricted = items(&h, &kid, &q).await;
        assert_eq!(restricted["enabled"], true);
        assert!(restricted["items"][&mild].is_array());
        assert!(
            restricted["items"]
                .get(&adult)
                .is_none(),
            "hidden title was badged: {restricted}"
        );
    }

    #[tokio::test]
    async fn no_ids_only_says_whether_labels_exist() {
        let h = Harness::new().await;
        save_rules(&h, preset_rules()).await;
        assert_eq!(
            items(&h, &h.token, "?profile=desktop").await,
            json!({
                "enabled": true,
                "version": items(&h, &h.token, "").await["version"],
                "maxPerCorner": 2,
                "items": {},
            })
        );
    }

    #[tokio::test]
    async fn rules_can_be_limited_to_devices_and_users() {
        let h = Harness::new().await;
        let id = movie_with(&h, "Dune", None, "Dune.2160p.mkv", uhd()).await;
        save_rules(
            &h,
            json!({ "rules": [{ "Label": "TV only", "Preset": "4k", "Profiles": ["tv"] }] }),
        )
        .await;
        let q = |profile: &str| format!("?ids={id}&profile={profile}");
        assert_eq!(
            items(&h, &h.token, &q("tv")).await["items"][&id][0]["label"],
            "TV only"
        );
        let mobile = items(&h, &h.token, &q("mobile")).await;
        assert_eq!(mobile["enabled"], false);
        assert_eq!(mobile["items"], json!({}));
        assert_eq!(
            items(&h, &h.token, &format!("?ids={id}")).await["enabled"],
            false
        );

        // Limited to someone else: this viewer gets nothing.
        save_rules(
            &h,
            json!({ "rules": [{ "label": "Them", "preset": "4k", "userIds": [Uuid::new_v4()] }] }),
        )
        .await;
        assert_eq!(items(&h, &h.token, &q("tv")).await["enabled"], false);
    }

    #[tokio::test]
    async fn at_most_200_ids_are_answered() {
        let h = Harness::new().await;
        let id = movie_with(&h, "Late", None, "Late.2160p.mkv", uhd()).await;
        save_rules(&h, preset_rules()).await;
        let mut ids: Vec<String> = (0..200)
            .map(|_| {
                Uuid::new_v4()
                    .simple()
                    .to_string()
            })
            .collect();
        ids.push(id.clone());
        let body = items(&h, &h.token, &format!("?ids={}", ids.join(","))).await;
        assert_eq!(body["items"], json!({}));
        ids.remove(0);
        let body = items(&h, &h.token, &format!("?ids={}", ids.join(","))).await;
        assert!(body["items"][&id].is_array());
    }

    #[tokio::test]
    async fn clearing_the_rules_returns_to_the_unconfigured_answer() {
        let h = Harness::new().await;
        save_rules(&h, preset_rules()).await;
        assert_eq!(items(&h, &h.token, "?ids=").await["enabled"], true);
        save_rules(&h, json!({ "rules": [] })).await;
        assert_eq!(
            items(&h, &h.token, "?ids=").await,
            json!({ "enabled": false, "version": "9fe99efaf6d4c4c5", "items": {} })
        );
    }

    #[tokio::test]
    async fn the_default_look_applies_and_can_change_alone() {
        let h = Harness::new().await;
        let id = movie_with(&h, "Dune", None, "Dune.2160p.mkv", uhd()).await;
        save_rules(&h, json!({ "rules": [{ "label": "4K", "preset": "4k" }] })).await;
        save_rules(
            &h,
            json!({ "defaults": { "Corner": "bottomRight", "Style": "glass", "MaxPerCorner": 4 } }),
        )
        .await;
        let body = items(&h, &h.token, &format!("?ids={id}")).await;
        assert_eq!(body["maxPerCorner"], 4);
        assert_eq!(body["items"][&id][0]["corner"], "bottomRight");
        assert_eq!(body["items"][&id][0]["style"], "glass");
    }

    // ----- admin routes -----------------------------------------------------------

    #[tokio::test]
    async fn admin_routes_need_an_admin() {
        let h = Harness::new().await;
        let user = h
            .second_user()
            .await;
        let auth = |t: &str| {
            http::HeaderValue::from_str(
                &crate::integration_test::auth_header_with_token(t),
            )
            .unwrap()
        };
        h.get(&user, "/Moonfin/PosterBadges/Presets")
            .await
            .assert_status(StatusCode::FORBIDDEN);
        h.get(&user, "/Moonfin/Admin/PosterBadges")
            .await
            .assert_status(StatusCode::FORBIDDEN);
        h.post(
            &user,
            "/Moonfin/PosterBadges/Test",
            &json!({ "ItemId": Uuid::new_v4() }),
        )
        .await
        .assert_status(StatusCode::FORBIDDEN);
        h.server
            .put("/Moonfin/Admin/PosterBadges")
            .add_header(header::AUTHORIZATION, auth(&user))
            .json(&preset_rules())
            .await
            .assert_status(StatusCode::FORBIDDEN);
        // Nothing was stored by the refused write.
        assert_eq!(items(&h, &h.token, "?ids=").await["enabled"], false);
    }

    #[tokio::test]
    async fn bad_settings_are_rejected_and_change_nothing() {
        let h = Harness::new().await;
        save_rules(&h, preset_rules()).await;
        let before = h
            .get(&h.token, "/Moonfin/Admin/PosterBadges")
            .await
            .json::<Value>();
        let put = |body: Value| {
            h.server
                .put("/Moonfin/Admin/PosterBadges")
                .add_header(
                    header::AUTHORIZATION,
                    http::HeaderValue::from_str(
                        &crate::integration_test::auth_header_with_token(&h.token),
                    )
                    .unwrap(),
                )
                .json(&body)
        };
        put(json!({ "rules": "nope" }))
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        put(json!([1]))
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        put(json!({ "rules": [{ "label": "x".repeat(2000) }] }))
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        let too_many: Vec<Value> = (0..201)
            .map(|i| json!({ "label": i.to_string() }))
            .collect();
        put(json!({ "rules": too_many }))
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(
            h.get(&h.token, "/Moonfin/Admin/PosterBadges")
                .await
                .json::<Value>(),
            before
        );
    }

    #[tokio::test]
    async fn presets_list_the_built_in_labels() {
        let h = Harness::new().await;
        let resp = h
            .get(&h.token, "/Moonfin/PosterBadges/Presets")
            .await;
        resp.assert_status_ok();
        let body = resp.json::<Value>();
        let presets = body
            .as_array()
            .unwrap();
        assert_eq!(presets.len(), 26);
        assert_eq!(
            presets[1],
            json!({
                "id": "4k", "label": "4K", "group": "resolution", "color": "#7C3AED",
                "description": "Width from 3800 or height from 2000, so a 3840x1600 film counts."
            })
        );
    }

    #[tokio::test]
    async fn test_explains_unsaved_rules_on_one_file() {
        let h = Harness::new().await;
        let id = movie_with(&h, "Dune", None, "Dune.2021.2160p.mkv", uhd()).await;
        let resp = h
            .post(
                &h.token,
                "/Moonfin/PosterBadges/Test",
                &json!({
                    "ItemId": id,
                    "Rules": [
                        { "Label": "4K", "Preset": "4k" },
                        { "Label": "4K", "Preset": "hdr10" },
                        { "Label": "Dub", "Conditions": [
                            { "Field": "Audio.Language", "Match": "none", "Operator": "is", "Value": "fre" }
                        ]},
                        { "Label": "1080p", "Preset": "1080p" },
                    ],
                    "Defaults": { "MaxPerCorner": 0 },
                }),
            )
            .await;
        resp.assert_status_ok();
        let body = resp.json::<Value>();
        assert_eq!(body["name"], "Dune");
        assert_eq!(body["path"], "Dune.2021.2160p.mkv");
        assert_eq!(body["maxPerCorner"], 1);
        assert_eq!(body["tracks"][0]["Type"], "Video");
        assert_eq!(body["tracks"][0]["VideoRangeType"], "HDR10");
        assert_eq!(body["tracks"][1]["Codec"], "truehd");
        let outcomes: Vec<&str> = body["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                r["outcome"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(outcomes, vec!["shown", "sameText", "shown", "notMet"]);
        assert_eq!(body["results"][2]["conditions"], json!([true]));
        let labels: Vec<&str> = body["badges"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                b["label"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(labels, vec!["4K", "Dub"]);
    }

    #[tokio::test]
    async fn test_needs_a_movie_or_an_episode() {
        let h = Harness::new().await;
        for body in [
            json!({}),
            json!({ "ItemId": "nope" }),
            json!({ "ItemId": Uuid::new_v4() }),
        ] {
            let resp = h
                .post(&h.token, "/Moonfin/PosterBadges/Test", &body)
                .await;
            resp.assert_status(StatusCode::BAD_REQUEST);
            assert_eq!(
                resp.json::<Value>(),
                json!({ "error": "Pick a movie or an episode." })
            );
        }
    }

    #[tokio::test]
    async fn config_round_trips_and_reports_its_version() {
        let h = Harness::new().await;
        save_rules(&h, preset_rules()).await;
        let saved = h
            .get(&h.token, "/Moonfin/Admin/PosterBadges")
            .await
            .json::<Value>();
        assert_eq!(saved["rules"][0]["label"], "4K");
        assert_eq!(saved["rules"][0]["color"], "#7c3aed");
        assert_eq!(saved["rules"][1]["corner"], "topRight");
        assert_eq!(saved["defaults"]["maxPerCorner"], 2);
        assert_eq!(
            saved["version"],
            items(&h, &h.token, "?ids=").await["version"]
        );
    }
}
