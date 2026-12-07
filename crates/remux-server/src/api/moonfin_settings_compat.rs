//! Moonbase 3.1.0 settings and admin-defaults routes that sit beside the
//! per-profile sync in [`super::moonfin_settings`]: whole-envelope saves,
//! admin reads and writes of one user's settings, the details-screen blur and
//! opacity shortcuts, the client-visible defaults, and the admin push, apply
//! and copy tools. Verified against Moonbase's `MoonfinController.cs`.
//!
//! Storage is the existing `moonfin_settings` table and the single admin
//! defaults blob (`moonfin_default_settings`). Moonbase keeps admin defaults
//! per profile; Remux keeps one blob that feeds the `global` profile, so
//! everywhere Moonbase asks for "the defaults of profile X" only `global`
//! has any. A request naming only device profiles therefore finds no defaults
//! and answers `400`, like a Moonbase server with none configured.
//!
//! Error bodies follow Moonbase: the settings routes use `{"Error": ...}`,
//! the admin tools `{"error": ...}`.
//!
//! Not carried over: Moonbase's hidden-libraries reset after a full apply
//! (Remux has no such state) and the orphan-file sweep (settings rows cascade
//! with their user, so there are never orphans, `orphansDeleted` is `0`).

use std::collections::{BTreeMap, HashSet};

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use remux_macros::{get, post};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::SqliteConnection;
use uuid::Uuid;

use super::{
    moonfin_admin::{json_error, require_admin},
    moonfin_settings::{
        MAX_CLIENT_ID_CHARS, MAX_SAVE_BYTES, Profile, StreamEvent, VALID_PROFILES,
        error_response, field, internal_error, is_api_key_name, load_defaults,
        load_profiles, merge_profile, now_ms, parse_profile, parse_stored,
        resolved_profile, settings_envelope, settings_not_found, within_profile_caps,
    },
};
use crate::{AppState, db::auth::AuthSession};

/// Largest blur the details screen accepts.
const MAX_DETAILS_BACKDROP_BLUR: i64 = 40;
/// Opacity a profile resolves to when nothing sets one.
const DEFAULT_DETAILS_OPACITY: i64 = 90;

/// Settings that belong to one user rather than being preferences: API keys
/// (any `*ApiKey`) and hidden items. A copy never hands them to someone else,
/// and a replace leaves the target's own in place.
fn is_personal_key(key: &str) -> bool {
    is_api_key_name(key)
        || key.eq_ignore_ascii_case("hiddenContinueWatchingItems")
        || key.eq_ignore_ascii_case("hiddenNextUpSeries")
}

fn unknown_profile() -> Response {
    json_error(
        StatusCode::BAD_REQUEST,
        "Unknown profile. Valid profiles: global, desktop, mobile, tv",
    )
}

fn invalid_profile(profile: &str) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        format!(
            "Invalid profile: {profile}. Valid profiles: global, desktop, mobile, tv"
        ),
    )
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

enum BodyError {
    TooLarge,
    NotAnObject,
}

async fn read_object(req: Request<Body>) -> Result<Map<String, Value>, BodyError> {
    let bytes = axum::body::to_bytes(req.into_body(), MAX_SAVE_BYTES)
        .await
        .map_err(|_| BodyError::TooLarge)?;
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(BodyError::NotAnObject),
    }
}

/// [`read_object`] with the `{"Error": ...}` replies the settings routes use.
async fn read_settings_body(
    req: Request<Body>,
    missing: &str,
) -> Result<Map<String, Value>, Response> {
    read_object(req)
        .await
        .map_err(|e| match e {
            BodyError::TooLarge => {
                error_response(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large")
            }
            BodyError::NotAnObject => error_response(StatusCode::BAD_REQUEST, missing),
        })
}

/// [`read_object`] with the `{"error": ...}` replies the admin tools use.
async fn read_admin_body(req: Request<Body>) -> Result<Map<String, Value>, Response> {
    read_object(req)
        .await
        .map_err(|e| match e {
            BodyError::TooLarge => {
                json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large")
            }
            BodyError::NotAnObject => {
                json_error(StatusCode::BAD_REQUEST, "A request body is required")
            }
        })
}

/// An optional list of strings; `Err` when present but not one.
fn string_list(
    body: &Map<String, Value>,
    name: &str,
) -> Result<Option<Vec<String>>, ()> {
    match field(body, name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or(())
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(()),
    }
}

/// An optional list of user ids; `Err` when present but malformed.
fn uuid_list(body: &Map<String, Value>, name: &str) -> Result<Option<Vec<Uuid>>, ()> {
    string_list(body, name)?
        .map(|ids| {
            ids.iter()
                .map(|id| Uuid::parse_str(id).map_err(|_| ()))
                .collect()
        })
        .transpose()
}

fn client_id(body: &Map<String, Value>, default: &str) -> String {
    field(body, "clientId")
        .and_then(Value::as_str)
        .unwrap_or(default)
        .chars()
        .take(MAX_CLIENT_ID_CHARS)
        .collect()
}

/// A number the way clients may send it (`12` or `12.0`).
fn as_whole(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|f| f.fract() == 0.0)
                .map(|f| f as i64)
        })
}

// ---------------------------------------------------------------------------
// Storage helpers
// ---------------------------------------------------------------------------

async fn read_row(
    conn: &mut SqliteConnection,
    user: Uuid,
    profile: &str,
) -> Result<Option<Profile>, sqlx::Error> {
    let data: Option<String> = sqlx::query_scalar(
        "SELECT data FROM moonfin_settings WHERE user_id = ?1 AND profile = ?2",
    )
    .bind(user)
    .bind(profile)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(data
        .as_deref()
        .map(parse_stored))
}

async fn write_row(
    conn: &mut SqliteConnection,
    user: Uuid,
    profile: &str,
    data: &Profile,
    by: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO moonfin_settings (user_id, profile, data, updated_at, updated_by) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(user_id, profile) DO UPDATE SET \
         data = excluded.data, updated_at = excluded.updated_at, \
         updated_by = excluded.updated_by",
    )
    .bind(user)
    .bind(profile)
    .bind(Value::Object(data.clone()).to_string())
    .bind(now_ms())
    .bind(by)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn has_any_row(
    conn: &mut SqliteConnection,
    user: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM moonfin_settings WHERE user_id = ?1)",
    )
    .bind(user)
    .fetch_one(&mut *conn)
    .await
}

async fn user_exists(db: &sqlx::SqlitePool, user: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = ?1)")
        .bind(user)
        .fetch_one(db)
        .await
}

/// The ids in `ids` that are users, in order.
async fn existing_users(
    db: &sqlx::SqlitePool,
    ids: &[Uuid],
) -> Result<Vec<Uuid>, sqlx::Error> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if user_exists(db, *id).await? {
            out.push(*id);
        }
    }
    Ok(out)
}

enum SaveOutcome {
    Saved { created: bool },
    TooLarge,
}

/// Saves `writes` for one user. Merge mode folds each profile into the stored
/// one (same rules as a profile save); `replace_all` makes the stored
/// profiles exactly `writes`, dropping any the request leaves out. A user with
/// nothing stored and nothing to write still gets an empty `global`, so the
/// save is visible (Moonbase writes its settings file regardless).
async fn save_profiles(
    state: &AppState,
    user: Uuid,
    writes: Vec<(String, Profile)>,
    client: &str,
    replace_all: bool,
) -> Result<SaveOutcome, sqlx::Error> {
    let hub = &state
        .ctx
        .moonfin_settings;
    let _write = hub
        .write_lock()
        .await;
    let mut tx = state
        .ctx
        .db
        .begin()
        .await?;
    let had_any = has_any_row(&mut tx, user).await?;
    let mut changed = false;

    if replace_all {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT profile, data FROM moonfin_settings WHERE user_id = ?1",
        )
        .bind(user)
        .fetch_all(&mut *tx)
        .await?;
        let before: std::collections::HashMap<String, Profile> = rows
            .into_iter()
            .map(|(p, d)| (p, parse_stored(&d)))
            .collect();
        let mut next: BTreeMap<String, Profile> = BTreeMap::new();
        for (name, incoming) in writes {
            let mut stored = Profile::new();
            merge_profile(&mut stored, &incoming);
            if !within_profile_caps(&stored) {
                return Ok(SaveOutcome::TooLarge);
            }
            next.insert(name, stored);
        }
        if next.is_empty() && !had_any {
            next.insert("global".into(), Profile::new());
        }
        let same = before.len() == next.len()
            && next
                .iter()
                .all(|(name, p)| {
                    before
                        .get(name)
                        .is_some_and(|b| b == p)
                });
        if !same {
            changed = true;
            sqlx::query("DELETE FROM moonfin_settings WHERE user_id = ?1")
                .bind(user)
                .execute(&mut *tx)
                .await?;
            for (name, p) in &next {
                write_row(&mut tx, user, name, p, client).await?;
            }
        }
    } else {
        let mut writes = writes;
        if writes.is_empty() && !had_any {
            writes.push(("global".into(), Profile::new()));
        }
        for (name, incoming) in writes {
            let row = read_row(&mut tx, user, &name).await?;
            let before = row
                .clone()
                .unwrap_or_default();
            let mut after = before.clone();
            merge_profile(&mut after, &incoming);
            let differs = after != before;
            if differs && !within_profile_caps(&after) {
                return Ok(SaveOutcome::TooLarge);
            }
            if differs || row.is_none() {
                write_row(&mut tx, user, &name, &after, client).await?;
            }
            changed |= differs;
        }
    }
    tx.commit()
        .await?;
    if changed {
        hub.notify(user, StreamEvent::SettingsUpdated);
    }
    Ok(SaveOutcome::Saved { created: !had_any })
}

fn too_large() -> Response {
    error_response(StatusCode::PAYLOAD_TOO_LARGE, "Merged profile too large")
}

fn save_response(user: Uuid, created: bool) -> Response {
    Json(json!({
        "Success": true,
        "Created": created,
        "UserId": user.to_string(),
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Whole-blob settings
// ---------------------------------------------------------------------------

/// `GET /Moonfin/Settings/{userId}` (admin only, like Moonbase's elevation
/// policy): the stored envelope of any user.
#[get("/moonfin/settings/{user_id}")]
pub async fn moonfin_settings_get_user(
    State(state): State<AppState>,
    session: AuthSession,
    Path(user_id): Path<String>,
) -> Response {
    if let Some(denied) = require_admin(&session) {
        return denied;
    }
    let Ok(user) = Uuid::parse_str(&user_id) else {
        return error_response(StatusCode::BAD_REQUEST, "Invalid user id");
    };
    match settings_envelope(
        &state
            .ctx
            .db,
        user,
    )
    .await
    {
        Ok(Some(envelope)) => Json(envelope).into_response(),
        Ok(None) => settings_not_found(user),
        Err(e) => internal_error(e),
    }
}

/// Parses a `{ settings, clientId, mergeMode }` request into the profiles to
/// write, whether it replaces everything, and the writer id.
async fn parse_envelope_save(
    req: Request<Body>,
) -> Result<(Vec<(String, Profile)>, bool, String), Response> {
    let body = read_settings_body(req, "Settings are required").await?;
    let settings = match field(&body, "settings") {
        Some(Value::Object(map)) => map,
        Some(Value::Null) | None => {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "Settings are required",
            ));
        }
        Some(_) => {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "Settings must be a JSON object",
            ));
        }
    };
    let mut writes = Vec::new();
    for name in VALID_PROFILES {
        match field(settings, name) {
            Some(Value::Object(p)) => writes.push((name.to_string(), p.clone())),
            Some(Value::Null) | None => {}
            Some(_) => {
                return Err(error_response(
                    StatusCode::BAD_REQUEST,
                    format!("Profile '{name}' must be a JSON object"),
                ));
            }
        }
    }
    // Anything but "merge" replaces, as in Moonbase.
    let replace = field(&body, "mergeMode")
        .and_then(Value::as_str)
        .is_some_and(|m| m != "merge");
    Ok((writes, replace, client_id(&body, "unknown")))
}

async fn finish_envelope_save(
    state: &AppState,
    user: Uuid,
    req: Request<Body>,
) -> Response {
    let (writes, replace, client) = match parse_envelope_save(req).await {
        Ok(parsed) => parsed,
        Err(resp) => return resp,
    };
    match save_profiles(state, user, writes, &client, replace).await {
        Ok(SaveOutcome::Saved { created }) => save_response(user, created),
        Ok(SaveOutcome::TooLarge) => too_large(),
        Err(e) => internal_error(e),
    }
}

/// `POST /Moonfin/Settings`: saves the caller's whole settings envelope.
#[post("/moonfin/settings")]
pub async fn moonfin_settings_post(
    State(state): State<AppState>,
    session: AuthSession,
    req: Request<Body>,
) -> Response {
    finish_envelope_save(
        &state,
        session
            .user
            .id,
        req,
    )
    .await
}

/// `POST /Moonfin/Settings/{userId}` (admin only): saves another user's
/// whole settings envelope.
#[post("/moonfin/settings/{user_id}")]
pub async fn moonfin_settings_post_user(
    State(state): State<AppState>,
    session: AuthSession,
    Path(user_id): Path<String>,
    req: Request<Body>,
) -> Response {
    if let Some(denied) = require_admin(&session) {
        return denied;
    }
    let Ok(user) = Uuid::parse_str(&user_id) else {
        return error_response(StatusCode::BAD_REQUEST, "Invalid user id");
    };
    match user_exists(
        &state
            .ctx
            .db,
        user,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::NOT_FOUND, "User not found"),
        Err(e) => return internal_error(e),
    }
    finish_envelope_save(&state, user, req).await
}

// ---------------------------------------------------------------------------
// Details screen blur and opacity
// ---------------------------------------------------------------------------

/// The profile a GET names: the route's, else `global`.
fn read_profile_name(profile: Option<&str>) -> Result<String, Response> {
    let name = profile
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map_or_else(|| "global".to_string(), str::to_ascii_lowercase);
    parse_profile(&name).ok_or_else(|| invalid_profile(&name))
}

/// The profile a POST targets: the route's, else the body's, else `global`.
fn write_profile_name(
    route: Option<&str>,
    body: &Map<String, Value>,
) -> Result<String, Response> {
    let named = |s: &str| {
        (!s.trim()
            .is_empty())
        .then(|| s.to_ascii_lowercase())
    };
    let name = route
        .and_then(named)
        .or_else(|| {
            field(body, "profile")
                .and_then(Value::as_str)
                .and_then(named)
        })
        .unwrap_or_else(|| "global".to_string());
    parse_profile(&name).ok_or_else(|| invalid_profile(&name))
}

async fn get_blur(state: &AppState, user: Uuid, profile: Option<&str>) -> Response {
    let name = match read_profile_name(profile) {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let resolved = match resolved_profile(state, user, &name).await {
        Ok(r) => r,
        Err(e) => return internal_error(e),
    };
    let blur = resolved
        .get("detailsBackdropBlur")
        .and_then(as_whole)
        .or_else(|| {
            resolved
                .get("detailsScreenBlur")
                .and_then(Value::as_str)
                .and_then(|s| {
                    s.trim()
                        .parse()
                        .ok()
                })
        })
        .unwrap_or(0)
        .clamp(0, MAX_DETAILS_BACKDROP_BLUR);
    Json(json!({ "Profile": name, "DetailsScreenBlur": blur.to_string() }))
        .into_response()
}

async fn save_blur(
    state: &AppState,
    user: Uuid,
    route_profile: Option<&str>,
    req: Request<Body>,
) -> Response {
    let body = match read_settings_body(req, "detailsScreenBlur is required").await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    // A number is accepted where Moonbase wants a numeric string.
    let raw = match field(&body, "detailsScreenBlur") {
        Some(Value::String(s))
            if !s
                .trim()
                .is_empty() =>
        {
            s.clone()
        }
        Some(Value::Number(n)) => n.to_string(),
        _ => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "detailsScreenBlur is required",
            );
        }
    };
    let profile = match write_profile_name(route_profile, &body) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let Ok(parsed) = raw
        .trim()
        .parse::<i32>()
    else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "detailsScreenBlur must be a numeric string",
        );
    };
    let blur = i64::from(parsed).clamp(0, MAX_DETAILS_BACKDROP_BLUR);
    let mut patch = Profile::new();
    patch.insert("detailsBackdropBlur".into(), json!(blur));
    patch.insert("detailsScreenBlur".into(), json!(blur.to_string()));
    let client = client_id(&body, "moonfin-detailsScreenBlur-endpoint");
    match save_profiles(state, user, vec![(profile.clone(), patch)], &client, false)
        .await
    {
        Ok(SaveOutcome::Saved { created }) => Json(json!({
            "Profile": profile,
            "DetailsScreenBlur": blur.to_string(),
            "Success": true,
            "Created": created,
            "UserId": user.to_string(),
        }))
        .into_response(),
        Ok(SaveOutcome::TooLarge) => too_large(),
        Err(e) => internal_error(e),
    }
}

async fn get_opacity(state: &AppState, user: Uuid, profile: Option<&str>) -> Response {
    let name = match read_profile_name(profile) {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    let resolved = match resolved_profile(state, user, &name).await {
        Ok(r) => r,
        Err(e) => return internal_error(e),
    };
    let opacity = resolved
        .get("detailsBackdropOpacity")
        .and_then(as_whole)
        .unwrap_or(DEFAULT_DETAILS_OPACITY)
        .clamp(0, 100);
    Json(json!({ "Profile": name, "DetailsScreenOpacity": opacity })).into_response()
}

async fn save_opacity(
    state: &AppState,
    user: Uuid,
    route_profile: Option<&str>,
    req: Request<Body>,
) -> Response {
    let body = match read_settings_body(req, "detailsScreenOpacity is required").await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let value = match field(&body, "detailsScreenOpacity") {
        None | Some(Value::Null) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "detailsScreenOpacity is required",
            );
        }
        Some(v) => v,
    };
    let profile = match write_profile_name(route_profile, &body) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let Some(whole) = as_whole(value) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "detailsScreenOpacity must be an integer",
        );
    };
    let opacity = whole.clamp(0, 100);
    let mut patch = Profile::new();
    patch.insert("detailsBackdropOpacity".into(), json!(opacity));
    let client = client_id(&body, "moonfin-detailsScreenOpacity-endpoint");
    match save_profiles(state, user, vec![(profile.clone(), patch)], &client, false)
        .await
    {
        Ok(SaveOutcome::Saved { created }) => Json(json!({
            "Profile": profile,
            "DetailsScreenOpacity": opacity,
            "Success": true,
            "Created": created,
            "UserId": user.to_string(),
        }))
        .into_response(),
        Ok(SaveOutcome::TooLarge) => too_large(),
        Err(e) => internal_error(e),
    }
}

#[get("/moonfin/settings/detailsscreenblur")]
pub async fn moonfin_details_blur_get(
    State(state): State<AppState>,
    session: AuthSession,
) -> Response {
    get_blur(
        &state,
        session
            .user
            .id,
        None,
    )
    .await
}

#[get("/moonfin/settings/detailsscreenblur/{profile}")]
pub async fn moonfin_details_blur_get_profile(
    State(state): State<AppState>,
    session: AuthSession,
    Path(profile): Path<String>,
) -> Response {
    get_blur(
        &state,
        session
            .user
            .id,
        Some(&profile),
    )
    .await
}

#[post("/moonfin/settings/detailsscreenblur")]
pub async fn moonfin_details_blur_post(
    State(state): State<AppState>,
    session: AuthSession,
    req: Request<Body>,
) -> Response {
    save_blur(
        &state,
        session
            .user
            .id,
        None,
        req,
    )
    .await
}

#[post("/moonfin/settings/detailsscreenblur/{profile}")]
pub async fn moonfin_details_blur_post_profile(
    State(state): State<AppState>,
    session: AuthSession,
    Path(profile): Path<String>,
    req: Request<Body>,
) -> Response {
    save_blur(
        &state,
        session
            .user
            .id,
        Some(&profile),
        req,
    )
    .await
}

#[get("/moonfin/settings/detailsscreenopacity")]
pub async fn moonfin_details_opacity_get(
    State(state): State<AppState>,
    session: AuthSession,
) -> Response {
    get_opacity(
        &state,
        session
            .user
            .id,
        None,
    )
    .await
}

#[get("/moonfin/settings/detailsscreenopacity/{profile}")]
pub async fn moonfin_details_opacity_get_profile(
    State(state): State<AppState>,
    session: AuthSession,
    Path(profile): Path<String>,
) -> Response {
    get_opacity(
        &state,
        session
            .user
            .id,
        Some(&profile),
    )
    .await
}

#[post("/moonfin/settings/detailsscreenopacity")]
pub async fn moonfin_details_opacity_post(
    State(state): State<AppState>,
    session: AuthSession,
    req: Request<Body>,
) -> Response {
    save_opacity(
        &state,
        session
            .user
            .id,
        None,
        req,
    )
    .await
}

#[post("/moonfin/settings/detailsscreenopacity/{profile}")]
pub async fn moonfin_details_opacity_post_profile(
    State(state): State<AppState>,
    session: AuthSession,
    Path(profile): Path<String>,
    req: Request<Body>,
) -> Response {
    save_opacity(
        &state,
        session
            .user
            .id,
        Some(&profile),
        req,
    )
    .await
}

// ---------------------------------------------------------------------------
// Defaults
// ---------------------------------------------------------------------------

/// `GET /Moonfin/Defaults`: the admin defaults (an empty object when none).
#[get("/moonfin/defaults")]
pub async fn moonfin_defaults_get(
    State(state): State<AppState>,
    _session: AuthSession,
) -> Response {
    match load_defaults(
        &state
            .ctx
            .db,
    )
    .await
    {
        Ok(stored) => Json(Value::Object(
            stored
                .map(|d| d.settings)
                .unwrap_or_default(),
        ))
        .into_response(),
        Err(e) => internal_error(e),
    }
}

/// The profile names a request asks for, lowercased; every profile when none
/// were given, `None` when one is not valid.
fn profiles_or_all(requested: Option<Vec<String>>) -> Option<Vec<String>> {
    match requested {
        Some(list) if !list.is_empty() => {
            let lowered: Vec<String> = list
                .iter()
                .map(|p| p.to_ascii_lowercase())
                .collect();
            lowered
                .iter()
                .all(|p| VALID_PROFILES.contains(&p.as_str()))
                .then_some(lowered)
        }
        _ => Some(
            VALID_PROFILES
                .iter()
                .map(|p| p.to_string())
                .collect(),
        ),
    }
}

/// `profile` narrowed to `keys` (case-insensitive); everything when `None`.
fn keep_only(profile: &Profile, keys: Option<&[String]>) -> Profile {
    let Some(keys) = keys else {
        return profile.clone();
    };
    profile
        .iter()
        .filter(|(k, _)| {
            keys.iter()
                .any(|want| want.eq_ignore_ascii_case(k))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// `profile` without nulls, for the "any values at all" test.
fn set_values_only(profile: Profile) -> Profile {
    profile
        .into_iter()
        .filter(|(_, v)| !v.is_null())
        .collect()
}

struct ApplyRequest {
    overwrite: bool,
    /// `None` is every user.
    user_ids: Option<Vec<Uuid>>,
    profiles: Option<Vec<String>>,
    keys: Option<Vec<String>>,
}

async fn apply_defaults(
    state: &AppState,
    session: &AuthSession,
    request: ApplyRequest,
) -> Response {
    if let Some(denied) = require_admin(session) {
        return denied;
    }
    let Some(profiles) = profiles_or_all(request.profiles) else {
        return unknown_profile();
    };
    let db = &state
        .ctx
        .db;
    // Remux's one defaults blob is the `global` profile's.
    let defaults = if profiles
        .iter()
        .any(|p| p == "global")
    {
        match load_defaults(db).await {
            Ok(d) => d
                .map(|d| d.settings)
                .unwrap_or_default(),
            Err(e) => return internal_error(e),
        }
    } else {
        Profile::new()
    };
    let defaults = set_values_only(defaults);
    if defaults.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "No default user settings configured",
        );
    }
    if request.overwrite
        && request
            .keys
            .is_some()
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "A full reset applies every default, so it can't take a list of settings",
        );
    }
    if let Some(ids) = &request.user_ids
        && (ids.is_empty() || ids.contains(&Uuid::nil()))
    {
        return json_error(StatusCode::BAD_REQUEST, "A valid userId is required");
    }

    let all_users = request
        .user_ids
        .is_none();
    let targets: Vec<Uuid> = match &request.user_ids {
        Some(ids) => match existing_users(db, ids).await {
            Ok(t) => t,
            Err(e) => return internal_error(e),
        },
        // A merge only needs users with settings: the others already
        // resolve to the defaults. A reset covers every user.
        None if request.overwrite => {
            match sqlx::query_scalar::<_, Uuid>("SELECT id FROM users")
                .fetch_all(db)
                .await
            {
                Ok(t) => t,
                Err(e) => return internal_error(e),
            }
        }
        None => {
            match sqlx::query_scalar::<_, Uuid>(
                "SELECT DISTINCT user_id FROM moonfin_settings",
            )
            .fetch_all(db)
            .await
            {
                Ok(t) => t,
                Err(e) => return internal_error(e),
            }
        }
    };
    let push = keep_only(
        &defaults,
        request
            .keys
            .as_deref(),
    );

    let hub = &state
        .ctx
        .moonfin_settings;
    let _write = hub
        .write_lock()
        .await;
    let result: Result<usize, sqlx::Error> = async {
        let mut tx = db
            .begin()
            .await?;
        let mut users_affected = 0;
        for user in &targets {
            if request.overwrite {
                sqlx::query("DELETE FROM moonfin_settings WHERE user_id = ?1")
                    .bind(user)
                    .execute(&mut *tx)
                    .await?;
                let mut fresh = Profile::new();
                merge_profile(&mut fresh, &push);
                write_row(&mut tx, *user, "global", &fresh, "admin-reset").await?;
                users_affected += 1;
                continue;
            }
            if push.is_empty() {
                continue;
            }
            // A device profile wins over global, so the defaults also go
            // into every device profile the user already has.
            let mut names = vec!["global".to_string()];
            for device in VALID_PROFILES
                .iter()
                .filter(|p| **p != "global")
            {
                if read_row(&mut tx, *user, device)
                    .await?
                    .is_some()
                {
                    names.push(device.to_string());
                }
            }
            let mut staged = Vec::with_capacity(names.len());
            let mut fits = true;
            for name in names {
                let mut after = read_row(&mut tx, *user, &name)
                    .await?
                    .unwrap_or_default();
                merge_profile(&mut after, &push);
                fits &= within_profile_caps(&after);
                staged.push((name, after));
            }
            if !fits {
                continue;
            }
            for (name, after) in staged {
                write_row(&mut tx, *user, &name, &after, "admin-default-merge").await?;
            }
            users_affected += 1;
        }
        tx.commit()
            .await?;
        Ok(users_affected)
    }
    .await;
    let users_affected = match result {
        Ok(n) => n,
        Err(e) => return internal_error(e),
    };

    let live_refresh_deliveries = if all_users {
        hub.notify_all(StreamEvent::SettingsUpdated)
    } else {
        for user in &targets {
            hub.notify(*user, StreamEvent::SettingsUpdated);
        }
        0
    };
    Json(json!({
        "success": true,
        "overwrite": request.overwrite,
        "usersAffected": users_affected,
        "orphansDeleted": 0,
        "liveRefreshDeliveries": live_refresh_deliveries,
    }))
    .into_response()
}

/// `POST /Moonfin/Admin/ApplyDefaults` (3.1.0): pushes the admin defaults
/// onto chosen users and settings. Merge writes the defaults (optionally only
/// some `keys`) over what the users have and keeps the rest of their values;
/// `overwrite` resets each user to a file holding only the defaults.
#[post("/moonfin/admin/applydefaults")]
pub async fn moonfin_admin_apply_defaults(
    State(state): State<AppState>,
    session: AuthSession,
    req: Request<Body>,
) -> Response {
    if let Some(denied) = require_admin(&session) {
        return denied;
    }
    let body = match read_admin_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let bad =
        |what: &str| json_error(StatusCode::BAD_REQUEST, format!("Invalid {what}"));
    let Ok(user_ids) = uuid_list(&body, "userIds") else {
        return json_error(StatusCode::BAD_REQUEST, "A valid userId is required");
    };
    let Ok(profiles) = string_list(&body, "profiles") else {
        return bad("profiles");
    };
    let Ok(keys) = string_list(&body, "keys") else {
        return bad("keys");
    };
    let overwrite = field(&body, "overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    apply_defaults(
        &state,
        &session,
        ApplyRequest {
            overwrite,
            user_ids,
            profiles,
            keys,
        },
    )
    .await
}

#[derive(Deserialize)]
pub struct PushQuery {
    #[serde(default, alias = "Overwrite")]
    overwrite: bool,
}

/// `POST /Moonfin/Admin/PushDefaults`: the pre-3.1.0 route, applying the
/// defaults to every user.
#[post("/moonfin/admin/pushdefaults")]
pub async fn moonfin_admin_push_defaults(
    State(state): State<AppState>,
    session: AuthSession,
    Query(query): Query<PushQuery>,
) -> Response {
    apply_defaults(
        &state,
        &session,
        ApplyRequest {
            overwrite: query.overwrite,
            user_ids: None,
            profiles: None,
            keys: None,
        },
    )
    .await
}

/// `POST /Moonfin/Admin/PushDefaults/{userId}`: the same for one user.
#[post("/moonfin/admin/pushdefaults/{user_id}")]
pub async fn moonfin_admin_push_defaults_user(
    State(state): State<AppState>,
    session: AuthSession,
    Path(user_id): Path<String>,
    Query(query): Query<PushQuery>,
) -> Response {
    if let Some(denied) = require_admin(&session) {
        return denied;
    }
    let Ok(user) = Uuid::parse_str(&user_id) else {
        return json_error(StatusCode::BAD_REQUEST, "A valid userId is required");
    };
    apply_defaults(
        &state,
        &session,
        ApplyRequest {
            overwrite: query.overwrite,
            user_ids: Some(vec![user]),
            profiles: None,
            keys: None,
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// Copy settings
// ---------------------------------------------------------------------------

/// `POST /Moonfin/Admin/CopySettings` (3.1.0): copies one user's saved
/// profiles onto other users. Merge keeps each target's other values; replace
/// makes each copied profile an exact copy. API keys and hidden items always
/// stay with their owner.
#[post("/moonfin/admin/copysettings")]
pub async fn moonfin_admin_copy_settings(
    State(state): State<AppState>,
    session: AuthSession,
    req: Request<Body>,
) -> Response {
    if let Some(denied) = require_admin(&session) {
        return denied;
    }
    let body = match read_admin_body(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let need_users = || {
        json_error(
            StatusCode::BAD_REQUEST,
            "A user to copy from and at least one other user to copy to are required",
        )
    };
    let from = match field(&body, "fromUserId") {
        None | Some(Value::Null) => Uuid::nil(),
        Some(Value::String(s)) => match Uuid::parse_str(s) {
            Ok(id) => id,
            Err(_) => return need_users(),
        },
        Some(_) => return need_users(),
    };
    let Ok(to_ids) = uuid_list(&body, "toUserIds") else {
        return need_users();
    };
    let mut seen = HashSet::new();
    let targets: Vec<Uuid> = to_ids
        .unwrap_or_default()
        .into_iter()
        .filter(|id| !id.is_nil() && *id != from && seen.insert(*id))
        .collect();
    if from.is_nil() || targets.is_empty() {
        return need_users();
    }
    let Ok(profiles) = string_list(&body, "profiles") else {
        return unknown_profile();
    };
    let Some(profiles) = profiles_or_all(profiles) else {
        return unknown_profile();
    };
    let Ok(keys) = string_list(&body, "keys") else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid keys");
    };
    let replace = field(&body, "replace")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if replace && keys.is_some() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Replace copies whole profiles, so it can't take a list of settings",
        );
    }

    let db = &state
        .ctx
        .db;
    let source = match load_profiles(db, from).await {
        Ok(s) if !s.is_empty() => s,
        Ok(_) => {
            return json_error(
                StatusCode::NOT_FOUND,
                "That user has no saved Moonfin settings",
            );
        }
        Err(e) => return internal_error(e),
    };
    let mut copies: Vec<(String, Profile)> = Vec::new();
    for name in &profiles {
        let Some((profile, ..)) = source.get(name) else {
            continue;
        };
        let mut copy = keep_only(profile, keys.as_deref());
        copy.retain(|k, _| !is_personal_key(k));
        if replace || !set_values_only(copy.clone()).is_empty() {
            copies.push((name.clone(), copy));
        }
    }
    if copies.is_empty() {
        return Json(
            json!({ "success": true, "replace": replace, "usersAffected": 0 }),
        )
        .into_response();
    }
    let targets = match existing_users(db, &targets).await {
        Ok(t) => t,
        Err(e) => return internal_error(e),
    };

    let hub = &state
        .ctx
        .moonfin_settings;
    let _write = hub
        .write_lock()
        .await;
    let result: Result<usize, sqlx::Error> = async {
        let mut tx = db
            .begin()
            .await?;
        let mut affected = 0;
        'users: for user in &targets {
            let mut staged = Vec::with_capacity(copies.len());
            for (name, copy) in &copies {
                let existing = read_row(&mut tx, *user, name).await?;
                let after = match (replace, existing) {
                    (true, existing) => {
                        let mut exact = Profile::new();
                        merge_profile(&mut exact, copy);
                        // A replace swaps preferences only.
                        for (k, v) in existing
                            .iter()
                            .flatten()
                            .filter(|(k, _)| is_personal_key(k))
                        {
                            exact.insert(k.clone(), v.clone());
                        }
                        exact
                    }
                    (false, existing) => {
                        let mut merged = existing.unwrap_or_default();
                        merge_profile(&mut merged, copy);
                        merged
                    }
                };
                if !within_profile_caps(&after) {
                    continue 'users;
                }
                staged.push((name, after));
            }
            for (name, after) in staged {
                write_row(&mut tx, *user, name, &after, "admin-copy").await?;
            }
            affected += 1;
        }
        tx.commit()
            .await?;
        Ok(affected)
    }
    .await;
    match result {
        Ok(users_affected) => {
            for user in &targets {
                hub.notify(*user, StreamEvent::SettingsUpdated);
            }
            Json(json!({
                "success": true,
                "replace": replace,
                "usersAffected": users_affected,
            }))
            .into_response()
        }
        Err(e) => internal_error(e),
    }
}

// ---------------------------------------------------------------------------
// Config backup
// ---------------------------------------------------------------------------

/// `GET /Moonfin/Admin/ConfigBackup`. Moonbase keeps a spare copy of its
/// plugin XML because Jellyfin can silently reset that file. Remux's
/// equivalents (admin defaults, server settings) live in the database and
/// have no such failure, so there is never a backup and never a reset to
/// recover from.
#[get("/moonfin/admin/configbackup")]
pub async fn moonfin_admin_config_backup(session: AuthSession) -> Response {
    if let Some(denied) = require_admin(&session) {
        return denied;
    }
    Json(json!({ "looksReset": false, "backupPath": null })).into_response()
}

/// `POST /Moonfin/Admin/RestoreConfig`: with no backup to restore, the same
/// `404` Moonbase gives when its backup file is missing.
#[post("/moonfin/admin/restoreconfig")]
pub async fn moonfin_admin_restore_config(session: AuthSession) -> Response {
    if let Some(denied) = require_admin(&session) {
        return denied;
    }
    json_error(StatusCode::NOT_FOUND, "No configuration backup was found.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::moonfin_settings::{StreamEvent, load_profiles, save_defaults};
    use crate::api::moonfin_test_support::Harness;

    async fn uid(h: &Harness, name: &str) -> Uuid {
        sqlx::query_scalar("SELECT id FROM users WHERE username = ?1")
            .bind(name)
            .fetch_one(
                &h.ctx
                    .db,
            )
            .await
            .unwrap()
    }

    async fn set_defaults(h: &Harness, settings: Value) {
        let Value::Object(map) = settings else {
            panic!("defaults must be an object")
        };
        let admin = uid(h, "test").await;
        save_defaults(&h.ctx, map, admin)
            .await
            .unwrap();
    }

    async fn stored(h: &Harness, user: Uuid, profile: &str) -> Option<Profile> {
        load_profiles(
            &h.ctx
                .db,
            user,
        )
        .await
        .unwrap()
        .remove(profile)
        .map(|(p, ..)| p)
    }

    async fn push_profile(h: &Harness, token: &str, profile: &str, settings: Value) {
        h.post(
            token,
            &format!("/Moonfin/Settings/Profile/{profile}"),
            &json!({ "profile": settings, "clientId": "t" }),
        )
        .await
        .assert_status_ok();
    }

    #[tokio::test]
    async fn get_user_settings_is_admin_only_and_404_without_settings() {
        let h = Harness::new().await;
        let other = h
            .second_user()
            .await;
        let id = uid(&h, "second").await;
        let path = format!("/Moonfin/Settings/{}", id.simple());

        h.server
            .get(&path)
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let denied = h
            .get(&other, &path)
            .await;
        denied.assert_status(StatusCode::FORBIDDEN);
        assert_eq!(denied.json::<Value>()["error"], "Admin access required");

        let missing = h
            .get(&h.token, &path)
            .await;
        missing.assert_status(StatusCode::NOT_FOUND);
        let body = missing.json::<Value>();
        assert_eq!(body["Error"], "No settings found for user");
        assert_eq!(body["UserId"], id.to_string());

        h.get(&h.token, "/Moonfin/Settings/not-a-guid")
            .await
            .assert_status(StatusCode::BAD_REQUEST);

        push_profile(&h, &other, "global", json!({ "showClock": true })).await;
        let found = h
            .get(&h.token, &path)
            .await;
        found.assert_status_ok();
        let body = found.json::<Value>();
        assert_eq!(body["schemaVersion"], 2);
        assert_eq!(body["global"]["showClock"], true);
    }

    #[tokio::test]
    async fn post_settings_merges_by_default_and_replaces_on_request() {
        let h = Harness::new().await;
        let admin = uid(&h, "test").await;

        let created = h
            .post(
                &h.token,
                "/Moonfin/Settings",
                &json!({
                    "settings": { "global": { "showClock": true, "navbarPosition": "top" } },
                    "clientId": "c1",
                }),
            )
            .await;
        created.assert_status_ok();
        let body = created.json::<Value>();
        assert_eq!(body["Success"], true);
        assert_eq!(body["Created"], true);
        assert_eq!(body["UserId"], admin.to_string());

        // PascalCase body, merge keeps untouched keys, second save is not "created".
        let merged = h
            .post(
                &h.token,
                "/Moonfin/Settings",
                &json!({
                    "Settings": { "Global": { "showClock": false }, "Tv": { "x": 1 } },
                    "MergeMode": "merge",
                }),
            )
            .await;
        merged.assert_status_ok();
        assert_eq!(merged.json::<Value>()["Created"], false);
        let global = stored(&h, admin, "global")
            .await
            .unwrap();
        assert_eq!(global["showClock"], false);
        assert_eq!(global["navbarPosition"], "top");
        assert_eq!(
            stored(&h, admin, "tv")
                .await
                .unwrap()["x"],
            1
        );

        // Replace drops the profiles and keys the request leaves out.
        h.post(
            &h.token,
            "/Moonfin/Settings",
            &json!({ "settings": { "global": { "only": 1 } }, "mergeMode": "replace" }),
        )
        .await
        .assert_status_ok();
        let global = stored(&h, admin, "global")
            .await
            .unwrap();
        assert_eq!(global.len(), 1);
        assert_eq!(global["only"], 1);
        assert!(
            stored(&h, admin, "tv")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn post_settings_rejects_missing_settings_and_notifies_the_stream() {
        let h = Harness::new().await;
        let admin = uid(&h, "test").await;
        h.server
            .post("/Moonfin/Settings")
            .json(&json!({ "settings": {} }))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        for body in [json!({}), json!({ "settings": null }), json!([1])] {
            let resp = h
                .post(&h.token, "/Moonfin/Settings", &body)
                .await;
            resp.assert_status(StatusCode::BAD_REQUEST);
            assert_eq!(resp.json::<Value>()["Error"], "Settings are required");
        }

        let mut stream = h
            .ctx
            .moonfin_settings
            .subscribe(admin);
        h.post(
            &h.token,
            "/Moonfin/Settings",
            &json!({ "settings": { "global": { "a": 1 } } }),
        )
        .await
        .assert_status_ok();
        assert!(matches!(
            stream.try_event(),
            Some(StreamEvent::SettingsUpdated)
        ));
    }

    #[tokio::test]
    async fn post_user_settings_needs_admin_and_an_existing_user() {
        let h = Harness::new().await;
        let other = h
            .second_user()
            .await;
        let id = uid(&h, "second").await;
        let path = format!("/Moonfin/Settings/{}", id.simple());
        let body = json!({ "settings": { "global": { "a": 1 } } });

        h.server
            .post(&path)
            .json(&body)
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        h.post(&other, &path, &body)
            .await
            .assert_status(StatusCode::FORBIDDEN);
        h.post(
            &h.token,
            &format!("/Moonfin/Settings/{}", Uuid::new_v4().simple()),
            &body,
        )
        .await
        .assert_status(StatusCode::NOT_FOUND);

        let ok = h
            .post(&h.token, &path, &body)
            .await;
        ok.assert_status_ok();
        let resp = ok.json::<Value>();
        assert_eq!(resp["UserId"], id.to_string());
        assert_eq!(resp["Created"], true);
        assert_eq!(
            stored(&h, id, "global")
                .await
                .unwrap()["a"],
            1
        );
    }

    #[tokio::test]
    async fn details_blur_round_trips_clamps_and_validates() {
        let h = Harness::new().await;
        let admin = uid(&h, "test").await;

        let initial = h
            .get(&h.token, "/Moonfin/Settings/detailsScreenBlur")
            .await;
        initial.assert_status_ok();
        assert_eq!(
            initial.json::<Value>(),
            json!({ "Profile": "global", "DetailsScreenBlur": "0" })
        );

        let saved = h
            .post(
                &h.token,
                "/Moonfin/Settings/detailsScreenBlur",
                &json!({ "detailsScreenBlur": "12", "clientId": "c" }),
            )
            .await;
        saved.assert_status_ok();
        assert_eq!(
            saved.json::<Value>(),
            json!({
                "Profile": "global",
                "DetailsScreenBlur": "12",
                "Success": true,
                "Created": true,
                "UserId": admin.to_string(),
            })
        );
        let global = stored(&h, admin, "global")
            .await
            .unwrap();
        assert_eq!(global["detailsBackdropBlur"], 12);
        assert_eq!(global["detailsScreenBlur"], "12");

        // Route profile wins over the body's and the value clamps to 40.
        let tv = h
            .post(
                &h.token,
                "/Moonfin/Settings/detailsScreenBlur/TV",
                &json!({ "profile": "mobile", "detailsScreenBlur": "99" }),
            )
            .await;
        tv.assert_status_ok();
        let tv = tv.json::<Value>();
        assert_eq!(tv["Profile"], "tv");
        assert_eq!(tv["DetailsScreenBlur"], "40");
        assert_eq!(tv["Created"], false);

        // A device profile resolves over global; others fall back to global.
        let get = |p: &str| {
            let path = format!("/Moonfin/Settings/detailsScreenBlur/{p}");
            let h = &h;
            async move {
                h.get(&h.token, &path)
                    .await
                    .json::<Value>()
            }
        };
        assert_eq!(get("tv").await["DetailsScreenBlur"], "40");
        assert_eq!(get("mobile").await["DetailsScreenBlur"], "12");

        // Profile in the body when the route has none.
        let body_profile = h
            .post(
                &h.token,
                "/Moonfin/Settings/detailsScreenBlur",
                &json!({ "profile": "desktop", "detailsScreenBlur": "-5" }),
            )
            .await
            .json::<Value>();
        assert_eq!(body_profile["Profile"], "desktop");
        assert_eq!(body_profile["DetailsScreenBlur"], "0");

        for (body, msg) in [
            (json!({}), "detailsScreenBlur is required"),
            (
                json!({ "detailsScreenBlur": " " }),
                "detailsScreenBlur is required",
            ),
            (
                json!({ "detailsScreenBlur": "abc" }),
                "detailsScreenBlur must be a numeric string",
            ),
            (
                json!({ "detailsScreenBlur": "1.5" }),
                "detailsScreenBlur must be a numeric string",
            ),
        ] {
            let resp = h
                .post(&h.token, "/Moonfin/Settings/detailsScreenBlur", &body)
                .await;
            resp.assert_status(StatusCode::BAD_REQUEST);
            assert_eq!(resp.json::<Value>()["Error"], msg);
        }
        let bad = h
            .post(
                &h.token,
                "/Moonfin/Settings/detailsScreenBlur/watch",
                &json!({ "detailsScreenBlur": "1" }),
            )
            .await;
        bad.assert_status(StatusCode::BAD_REQUEST);
        assert!(
            bad.json::<Value>()["Error"]
                .as_str()
                .unwrap()
                .starts_with("Invalid profile: watch.")
        );
        h.get(&h.token, "/Moonfin/Settings/detailsScreenBlur/watch")
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        h.server
            .get("/Moonfin/Settings/detailsScreenBlur")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn details_opacity_round_trips_clamps_and_validates() {
        let h = Harness::new().await;
        let admin = uid(&h, "test").await;

        let initial = h
            .get(&h.token, "/Moonfin/Settings/detailsScreenOpacity")
            .await;
        assert_eq!(
            initial.json::<Value>(),
            json!({ "Profile": "global", "DetailsScreenOpacity": 90 })
        );

        let saved = h
            .post(
                &h.token,
                "/Moonfin/Settings/detailsScreenOpacity/mobile",
                &json!({ "DetailsScreenOpacity": 140 }),
            )
            .await;
        saved.assert_status_ok();
        assert_eq!(
            saved.json::<Value>(),
            json!({
                "Profile": "mobile",
                "DetailsScreenOpacity": 100,
                "Success": true,
                "Created": true,
                "UserId": admin.to_string(),
            })
        );
        assert_eq!(
            stored(&h, admin, "mobile")
                .await
                .unwrap()["detailsBackdropOpacity"],
            100
        );
        let read = h
            .get(&h.token, "/Moonfin/Settings/detailsScreenOpacity/mobile")
            .await
            .json::<Value>();
        assert_eq!(read["DetailsScreenOpacity"], 100);
        // Global was never set.
        let global = h
            .get(&h.token, "/Moonfin/Settings/detailsScreenOpacity")
            .await
            .json::<Value>();
        assert_eq!(global["DetailsScreenOpacity"], 90);

        let negative = h
            .post(
                &h.token,
                "/Moonfin/Settings/detailsScreenOpacity",
                &json!({ "detailsScreenOpacity": -3 }),
            )
            .await
            .json::<Value>();
        assert_eq!(negative["DetailsScreenOpacity"], 0);

        let missing = h
            .post(
                &h.token,
                "/Moonfin/Settings/detailsScreenOpacity",
                &json!({}),
            )
            .await;
        missing.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(
            missing.json::<Value>()["Error"],
            "detailsScreenOpacity is required"
        );
        let bad = h
            .post(
                &h.token,
                "/Moonfin/Settings/detailsScreenOpacity/nope",
                &json!({ "detailsScreenOpacity": 5 }),
            )
            .await;
        bad.assert_status(StatusCode::BAD_REQUEST);
        h.server
            .post("/Moonfin/Settings/detailsScreenOpacity")
            .json(&json!({ "detailsScreenOpacity": 5 }))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn defaults_are_visible_to_any_user() {
        let h = Harness::new().await;
        let other = h
            .second_user()
            .await;
        h.server
            .get("/Moonfin/Defaults")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let empty = h
            .get(&other, "/Moonfin/Defaults")
            .await;
        empty.assert_status_ok();
        assert_eq!(empty.json::<Value>(), json!({}));

        set_defaults(&h, json!({ "showClock": true, "navbarPosition": "left" })).await;
        let got = h
            .get(&other, "/Moonfin/Defaults")
            .await;
        got.assert_status_ok();
        assert_eq!(
            got.json::<Value>(),
            json!({ "showClock": true, "navbarPosition": "left" })
        );
    }

    #[tokio::test]
    async fn every_admin_tool_needs_an_admin() {
        let h = Harness::new().await;
        let other = h
            .second_user()
            .await;
        let id = uid(&h, "second")
            .await
            .simple();
        let gets = ["/Moonfin/Admin/ConfigBackup".to_string()];
        let posts = [
            "/Moonfin/Admin/RestoreConfig".to_string(),
            "/Moonfin/Admin/ApplyDefaults".to_string(),
            "/Moonfin/Admin/CopySettings".to_string(),
            "/Moonfin/Admin/PushDefaults".to_string(),
            format!("/Moonfin/Admin/PushDefaults/{id}"),
        ];
        for path in &gets {
            h.server
                .get(path)
                .await
                .assert_status(StatusCode::UNAUTHORIZED);
            h.get(&other, path)
                .await
                .assert_status(StatusCode::FORBIDDEN);
        }
        for path in &posts {
            h.server
                .post(path)
                .json(&json!({}))
                .await
                .assert_status(StatusCode::UNAUTHORIZED);
            let denied = h
                .post(&other, path, &json!({}))
                .await;
            denied.assert_status(StatusCode::FORBIDDEN);
            assert_eq!(denied.json::<Value>()["error"], "Admin access required");
        }
    }

    #[tokio::test]
    async fn config_backup_reports_nothing_to_restore() {
        let h = Harness::new().await;
        let status = h
            .get(&h.token, "/Moonfin/Admin/ConfigBackup")
            .await;
        status.assert_status_ok();
        assert_eq!(
            status.json::<Value>(),
            json!({ "looksReset": false, "backupPath": null })
        );
        let restore = h
            .post_empty(&h.token, "/Moonfin/Admin/RestoreConfig")
            .await;
        restore.assert_status(StatusCode::NOT_FOUND);
        assert_eq!(
            restore.json::<Value>()["error"],
            "No configuration backup was found."
        );
    }

    #[tokio::test]
    async fn apply_defaults_merges_chosen_keys_and_keeps_the_rest() {
        let h = Harness::new().await;
        let other = h
            .second_user()
            .await;
        let admin = uid(&h, "test").await;
        let second = uid(&h, "second").await;
        set_defaults(
            &h,
            json!({ "showClock": true, "navbarPosition": "left", "theme": "dark" }),
        )
        .await;
        push_profile(
            &h,
            &other,
            "global",
            json!({ "showClock": false, "navbarPosition": "top", "mine": 1 }),
        )
        .await;
        push_profile(&h, &other, "tv", json!({ "own": 1 })).await;

        // Only the picked key, only the picked user.
        let resp = h
            .post(
                &h.token,
                "/Moonfin/Admin/ApplyDefaults",
                &json!({ "userIds": [second.to_string()], "keys": ["showclock"] }),
            )
            .await;
        resp.assert_status_ok();
        assert_eq!(
            resp.json::<Value>(),
            json!({
                "success": true,
                "overwrite": false,
                "usersAffected": 1,
                "orphansDeleted": 0,
                "liveRefreshDeliveries": 0,
            })
        );
        let global = stored(&h, second, "global")
            .await
            .unwrap();
        assert_eq!(global["showClock"], true);
        assert_eq!(global["navbarPosition"], "top");
        assert_eq!(global["mine"], 1);
        // Device profiles the user has get the defaults too; others stay absent.
        let tv = stored(&h, second, "tv")
            .await
            .unwrap();
        assert_eq!(tv["showClock"], true);
        assert_eq!(tv["own"], 1);
        assert!(
            stored(&h, second, "mobile")
                .await
                .is_none()
        );
        // The admin has no stored settings, so an "all users" merge skips them.
        let all = h
            .post(&h.token, "/Moonfin/Admin/ApplyDefaults", &json!({}))
            .await;
        all.assert_status_ok();
        assert_eq!(all.json::<Value>()["usersAffected"], 1);
        assert!(
            stored(&h, admin, "global")
                .await
                .is_none()
        );
        let global = stored(&h, second, "global")
            .await
            .unwrap();
        assert_eq!(global["navbarPosition"], "left");
        assert_eq!(global["theme"], "dark");
        assert_eq!(global["mine"], 1);
    }

    #[tokio::test]
    async fn apply_defaults_overwrite_resets_users_to_the_defaults_only() {
        let h = Harness::new().await;
        let other = h
            .second_user()
            .await;
        let admin = uid(&h, "test").await;
        let second = uid(&h, "second").await;
        set_defaults(&h, json!({ "showClock": true })).await;
        push_profile(&h, &other, "global", json!({ "mine": 1 })).await;
        push_profile(&h, &other, "desktop", json!({ "mine": 2 })).await;
        let mut stream = h
            .ctx
            .moonfin_settings
            .subscribe(second);

        let resp = h
            .post(
                &h.token,
                "/Moonfin/Admin/ApplyDefaults",
                &json!({ "overwrite": true }),
            )
            .await;
        resp.assert_status_ok();
        let body = resp.json::<Value>();
        assert_eq!(body["overwrite"], true);
        assert_eq!(body["usersAffected"], 2);
        assert_eq!(body["liveRefreshDeliveries"], 1);
        assert!(matches!(
            stream.try_event(),
            Some(StreamEvent::SettingsUpdated)
        ));
        let global = stored(&h, second, "global")
            .await
            .unwrap();
        assert_eq!(global.len(), 1);
        assert_eq!(global["showClock"], true);
        assert!(
            stored(&h, second, "desktop")
                .await
                .is_none()
        );
        // Everyone gets a file, including users who had none.
        assert!(
            stored(&h, admin, "global")
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn apply_defaults_validates_its_request() {
        let h = Harness::new().await;
        let second = h
            .second_user()
            .await;
        let _ = second;
        let post = |body: Value| {
            let h = &h;
            async move {
                h.post(&h.token, "/Moonfin/Admin/ApplyDefaults", &body)
                    .await
            }
        };
        let none = post(json!({})).await;
        none.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(
            none.json::<Value>()["error"],
            "No default user settings configured"
        );

        set_defaults(&h, json!({ "showClock": true })).await;
        let unknown = post(json!({ "profiles": ["watch"] })).await;
        unknown.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(
            unknown.json::<Value>()["error"],
            "Unknown profile. Valid profiles: global, desktop, mobile, tv"
        );
        // Defaults only exist for global.
        let device_only = post(json!({ "profiles": ["tv"] })).await;
        device_only.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(
            device_only.json::<Value>()["error"],
            "No default user settings configured"
        );
        let reset_keys =
            post(json!({ "overwrite": true, "keys": ["showClock"] })).await;
        reset_keys.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(
            reset_keys.json::<Value>()["error"],
            "A full reset applies every default, so it can't take a list of settings"
        );
        for ids in [json!([]), json!([Uuid::nil().to_string()]), json!(["nope"])] {
            let resp = post(json!({ "userIds": ids })).await;
            resp.assert_status(StatusCode::BAD_REQUEST);
            assert_eq!(resp.json::<Value>()["error"], "A valid userId is required");
        }
    }

    #[tokio::test]
    async fn push_defaults_applies_to_all_users_or_one_and_can_overwrite() {
        let h = Harness::new().await;
        let other = h
            .second_user()
            .await;
        let second = uid(&h, "second").await;
        set_defaults(&h, json!({ "showClock": true })).await;
        push_profile(
            &h,
            &other,
            "global",
            json!({ "showClock": false, "mine": 1 }),
        )
        .await;

        let one = h
            .post_empty(
                &h.token,
                &format!("/Moonfin/Admin/PushDefaults/{}", second.simple()),
            )
            .await;
        one.assert_status_ok();
        let body = one.json::<Value>();
        assert_eq!(body["usersAffected"], 1);
        assert_eq!(body["overwrite"], false);
        let global = stored(&h, second, "global")
            .await
            .unwrap();
        assert_eq!(global["showClock"], true);
        assert_eq!(global["mine"], 1);

        push_profile(&h, &other, "global", json!({ "showClock": false })).await;
        let all = h
            .post_empty(&h.token, "/Moonfin/Admin/PushDefaults?overwrite=true")
            .await;
        all.assert_status_ok();
        let body = all.json::<Value>();
        assert_eq!(body["overwrite"], true);
        assert_eq!(body["usersAffected"], 2);
        let global = stored(&h, second, "global")
            .await
            .unwrap();
        assert_eq!(global.len(), 1);
        assert_eq!(global["showClock"], true);

        h.post_empty(&h.token, "/Moonfin/Admin/PushDefaults/not-a-guid")
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        let nil = h
            .post_empty(
                &h.token,
                &format!("/Moonfin/Admin/PushDefaults/{}", Uuid::nil()),
            )
            .await;
        nil.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(nil.json::<Value>()["error"], "A valid userId is required");
    }

    #[tokio::test]
    async fn copy_settings_merges_filters_keys_and_never_moves_personal_data() {
        let h = Harness::new().await;
        let other = h
            .second_user()
            .await;
        let admin = uid(&h, "test").await;
        let second = uid(&h, "second").await;
        push_profile(
            &h,
            &h.token,
            "global",
            json!({ "showClock": true, "navbarPosition": "left", "tmdbApiKey": "secret" }),
        )
        .await;
        push_profile(&h, &h.token, "tv", json!({ "tvOnly": 1 })).await;
        push_profile(
            &h,
            &other,
            "global",
            json!({ "navbarPosition": "top", "mine": 1, "tmdbApiKey": "theirs" }),
        )
        .await;

        let resp = h
            .post(
                &h.token,
                "/Moonfin/Admin/CopySettings",
                &json!({
                    "fromUserId": admin.to_string(),
                    "toUserIds": [second.to_string(), second.to_string(), admin.to_string()],
                    "profiles": ["global"],
                    "keys": ["showClock"],
                }),
            )
            .await;
        resp.assert_status_ok();
        assert_eq!(
            resp.json::<Value>(),
            json!({ "success": true, "replace": false, "usersAffected": 1 })
        );
        let global = stored(&h, second, "global")
            .await
            .unwrap();
        assert_eq!(global["showClock"], true);
        assert_eq!(global["navbarPosition"], "top");
        assert_eq!(global["tmdbApiKey"], "theirs");
        assert!(
            stored(&h, second, "tv")
                .await
                .is_none()
        );

        // Copying every profile, merge: the key stays out, the tv profile arrives.
        h.post(
            &h.token,
            "/Moonfin/Admin/CopySettings",
            &json!({ "fromUserId": admin.to_string(), "toUserIds": [second.to_string()] }),
        )
        .await
        .assert_status_ok();
        let global = stored(&h, second, "global")
            .await
            .unwrap();
        assert_eq!(global["navbarPosition"], "left");
        assert_eq!(global["tmdbApiKey"], "theirs");
        assert_eq!(
            stored(&h, second, "tv")
                .await
                .unwrap()["tvOnly"],
            1
        );
    }

    #[tokio::test]
    async fn copy_settings_replace_swaps_preferences_but_keeps_personal_keys() {
        let h = Harness::new().await;
        let other = h
            .second_user()
            .await;
        let admin = uid(&h, "test").await;
        let second = uid(&h, "second").await;
        push_profile(
            &h,
            &h.token,
            "global",
            json!({ "showClock": true, "tmdbApiKey": "secret" }),
        )
        .await;
        push_profile(
            &h,
            &other,
            "global",
            json!({ "mine": 1, "tmdbApiKey": "theirs", "hiddenNextUpSeries": "a" }),
        )
        .await;
        let resp = h
            .post(
                &h.token,
                "/Moonfin/Admin/CopySettings",
                &json!({
                    "FromUserId": admin.to_string(),
                    "ToUserIds": [second.to_string()],
                    "Replace": true,
                }),
            )
            .await;
        resp.assert_status_ok();
        assert_eq!(
            resp.json::<Value>(),
            json!({ "success": true, "replace": true, "usersAffected": 1 })
        );
        let global = stored(&h, second, "global")
            .await
            .unwrap();
        assert_eq!(global["showClock"], true);
        assert_eq!(global["tmdbApiKey"], "theirs");
        assert_eq!(global["hiddenNextUpSeries"], "a");
        assert!(!global.contains_key("mine"));
    }

    #[tokio::test]
    async fn copy_settings_validates_its_request() {
        let h = Harness::new().await;
        let _other = h
            .second_user()
            .await;
        let admin = uid(&h, "test").await;
        let second = uid(&h, "second").await;
        let post = |body: Value| {
            let h = &h;
            async move {
                h.post(&h.token, "/Moonfin/Admin/CopySettings", &body)
                    .await
            }
        };
        let need =
            "A user to copy from and at least one other user to copy to are required";
        for body in [
            json!({}),
            json!({ "fromUserId": admin.to_string() }),
            json!({ "fromUserId": admin.to_string(), "toUserIds": [admin.to_string()] }),
            json!({ "toUserIds": [second.to_string()] }),
        ] {
            let resp = post(body).await;
            resp.assert_status(StatusCode::BAD_REQUEST);
            assert_eq!(resp.json::<Value>()["error"], need);
        }
        let to = json!([second.to_string()]);
        let bad_profile = post(
            json!({ "fromUserId": admin.to_string(), "toUserIds": to, "profiles": ["x"] }),
        )
        .await;
        bad_profile.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(
            bad_profile.json::<Value>()["error"],
            "Unknown profile. Valid profiles: global, desktop, mobile, tv"
        );
        let replace_keys = post(json!({
            "fromUserId": admin.to_string(), "toUserIds": to, "replace": true, "keys": ["a"],
        }))
        .await;
        replace_keys.assert_status(StatusCode::BAD_REQUEST);
        assert_eq!(
            replace_keys.json::<Value>()["error"],
            "Replace copies whole profiles, so it can't take a list of settings"
        );
        let none =
            post(json!({ "fromUserId": admin.to_string(), "toUserIds": to })).await;
        none.assert_status(StatusCode::NOT_FOUND);
        assert_eq!(
            none.json::<Value>()["error"],
            "That user has no saved Moonfin settings"
        );
    }
}
