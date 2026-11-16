//! Moonfin/Moonbase TMDB read proxy: `EpisodeRating`, `SeasonRatings`,
//! `PersonLinks`, `Reviews`, `Details`, `Thumb`, `StudioImage/{companyId}` and
//! the networked half of `ProductionCompanies`.
//!
//! Wire behaviour follows Moonbase's `TmdbController` (build 9e05034f4e5c):
//!
//! * The key stays server-side. The user's own `tmdbApiKey` (synced settings)
//!   wins, then the server-wide `Config::tmdb_api_key` (`TMDB_API_KEY`). A
//!   `eyJ...` key is a v4 bearer token, anything else a v3 `api_key`.
//! * Without a key the JSON routes answer `200 {success:false, error:
//!   "No TMDB API key configured. ..."}`; `Thumb` and `Details` answer a bare
//!   `404`. A missing `tmdbId` is `400 {"Error":...}` and wins over the key
//!   check. Upstream trouble is `200 {success:false, error}` (a `404` there
//!   would make the client think the route is gone).
//! * Successful answers are cached in the shared [`Store`], failures never
//!   are, so a bad minute does not stick for a day.
//!
//! Where Remux differs from Moonbase: logos are fetched lazily and kept in
//! memory instead of a disk cache, `hasLogo` means "TMDB lists a logo" (no
//! eager download), and `logoUrl` is never the white-tinted variant (that needs
//! Moonbase's PNG tone analysis).

use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use regex::Regex;
use remux_macros::get;
use remux_utils::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    AppState, Config,
    api::moonfin_settings::{error_response, resolved_profile},
    db::{self, auth::AuthSession},
};

pub(crate) const NO_KEY_MESSAGE: &str = "No TMDB API key configured. Add your key in Moonfin Settings, or ask your server admin to set a server-wide key.";
pub(super) const STUDIO_NO_KEY_MESSAGE: &str = "No TMDB API key configured.";
const MISSING_TMDB_ID: &str = "Missing required parameter: tmdbId";

const RATINGS_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const ENTRY_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
pub(super) const STUDIO_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const LOGO_CACHE_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const LOGO_SIZE: &str = "w500";
const THUMB_SIZE: &str = "w1280";
const AVATAR_BASE: &str = "https://image.tmdb.org/t/p/w185";
const TICKS_PER_MINUTE: i64 = 600_000_000;

pub(super) static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    // No redirects: a v3 key travels in the query string and must never follow
    // a redirect to another host.
    reqwest::Client::builder()
        .user_agent(concat!("Remux/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("failed to build TMDB client")
});

/// Mapped responses and small lookups, keyed by request.
pub(super) static CACHE: LazyLock<Store> = LazyLock::new(|| Store::new(10_000));
/// Studio logo PNGs.
pub(super) static LOGOS: LazyLock<Store> =
    LazyLock::new(|| Store::new_weighted(LOGO_CACHE_BYTES));

// ---------------------------------------------------------------------------
// Upstream access
// ---------------------------------------------------------------------------

/// Why an upstream call produced nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Failure {
    RateLimited,
    Status(u16),
    Other(String),
}

impl Failure {
    fn is_not_found(&self) -> bool {
        matches!(self, Failure::Status(404))
    }

    /// Moonbase's wording for the `error` field.
    pub(super) fn message(&self) -> String {
        match self {
            Failure::RateLimited => "TMDB rate limit reached. Try again later.".into(),
            Failure::Status(code) => format!("TMDB returned status {code}"),
            Failure::Other(m) => format!("Failed to fetch from TMDB: {m}"),
        }
    }
}

fn is_bearer(key: &str) -> bool {
    key.starts_with("eyJ")
}

/// `base/segment/...?query[&api_key=...]`, every segment percent-encoded.
fn build_url(
    base: &str,
    segments: &[&str],
    query: &[(&str, &str)],
    key: &str,
) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(base).map_err(|e| e.to_string())?;
    url.path_segments_mut()
        .map_err(|_| "invalid TMDB base URL".to_string())?
        .pop_if_empty()
        .extend(segments);
    if !query.is_empty() || !is_bearer(key) {
        let mut pairs = url.query_pairs_mut();
        pairs.extend_pairs(query);
        if !is_bearer(key) {
            pairs.append_pair("api_key", key);
        }
    }
    Ok(url)
}

pub(super) async fn get_json(
    config: &Config,
    key: &str,
    segments: &[&str],
    query: &[(&str, &str)],
) -> Result<Value, Failure> {
    let url = build_url(&config.tmdb_base_url, segments, query, key)
        .map_err(Failure::Other)?;
    let mut request = HTTP.get(url);
    if is_bearer(key) {
        request = request.bearer_auth(key);
    }
    // `without_url`: the URL carries the v3 key.
    let other = |e: reqwest::Error| {
        Failure::Other(
            e.without_url()
                .to_string(),
        )
    };
    let response = request
        .send()
        .await
        .map_err(other)?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(Failure::RateLimited);
    }
    if !status.is_success() {
        return Err(Failure::Status(status.as_u16()));
    }
    response
        .json::<Value>()
        .await
        .map_err(other)
}

fn cache_get<T: Clone + Send + Sync + 'static>(key: &str) -> Option<T> {
    CACHE
        .get::<T>(key)
        .map(|v| (*v).clone())
}

fn cache_put<T: Send + Sync + 'static>(key: String, value: T, ttl: Duration) {
    CACHE.save(key, value, ttl);
}

/// The key to use for this user: their own synced `tmdbApiKey`, else the
/// server-wide one.
pub(super) async fn key_for(state: &AppState, user: Uuid) -> Option<String> {
    let own = match resolved_profile(state, user, "global").await {
        Ok(profile) => profile
            .get("tmdbApiKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string),
        Err(e) => {
            tracing::warn!(err = %e, "TMDB proxy could not load user settings");
            None
        }
    };
    own.or_else(|| {
        state
            .ctx
            .config
            .tmdb_key()
            .map(str::to_string)
    })
}

fn blank(value: Option<&str>) -> bool {
    value.is_none_or(|v| {
        v.trim()
            .is_empty()
    })
}

fn media_type(raw: Option<&str>) -> &'static str {
    match raw {
        Some(t)
            if t.trim()
                .eq_ignore_ascii_case("tv") =>
        {
            "tv"
        }
        _ => "movie",
    }
}

/// An absent or empty number is `0` (ASP.NET's default for an `int`); text that
/// is not a number is a `400`.
fn int_param(raw: Option<&str>, name: &str) -> Result<i32, Response> {
    match raw.map(str::trim) {
        None | Some("") => Ok(0),
        Some(v) => v
            .parse()
            .map_err(|_| {
                error_response(
                    StatusCode::BAD_REQUEST,
                    format!("The value '{v}' is not valid for {name}."),
                )
            }),
    }
}

fn optional_id(raw: Option<&str>, name: &str) -> Result<Option<i64>, Response> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(v) => v
            .parse()
            .map(Some)
            .map_err(|_| {
                error_response(
                    StatusCode::BAD_REQUEST,
                    format!("The value '{v}' is not valid for {name}."),
                )
            }),
    }
}

/// Text field, trimmed; `None` when absent, not a string or empty.
fn text(obj: &Value, name: &str) -> Option<String> {
    let t = obj
        .get(name)?
        .as_str()?
        .trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn web_address(value: Option<String>) -> Option<String> {
    let url = reqwest::Url::parse(&value?).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

// ---------------------------------------------------------------------------
// EpisodeRating / SeasonRatings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct EpisodeRating {
    success: bool,
    error: Option<String>,
    vote_average: Option<f32>,
    vote_count: Option<i32>,
    name: Option<String>,
    air_date: Option<String>,
    season_number: Option<i32>,
    episode_number: Option<i32>,
    still_path: Option<String>,
}

impl EpisodeRating {
    fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            vote_average: None,
            vote_count: None,
            name: None,
            air_date: None,
            season_number: None,
            episode_number: None,
            still_path: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SeasonRatings {
    success: bool,
    error: Option<String>,
    season_name: Option<String>,
    episodes: Vec<EpisodeRating>,
}

impl SeasonRatings {
    fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            season_name: None,
            episodes: Vec::new(),
        }
    }
}

/// An episode as TMDB reports it (the season payload nests the same shape).
#[derive(Debug, Default, Deserialize)]
struct UpstreamEpisode {
    name: Option<String>,
    vote_average: Option<f32>,
    vote_count: Option<i32>,
    season_number: Option<i32>,
    episode_number: Option<i32>,
    air_date: Option<String>,
    still_path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct UpstreamSeason {
    name: Option<String>,
    episodes: Option<Vec<UpstreamEpisode>>,
}

impl From<UpstreamEpisode> for EpisodeRating {
    fn from(ep: UpstreamEpisode) -> Self {
        Self {
            success: true,
            error: None,
            vote_average: ep.vote_average,
            vote_count: ep.vote_count,
            name: ep.name,
            air_date: ep.air_date,
            season_number: ep.season_number,
            episode_number: ep.episode_number,
            still_path: ep.still_path,
        }
    }
}

impl From<UpstreamSeason> for SeasonRatings {
    fn from(season: UpstreamSeason) -> Self {
        Self {
            success: true,
            error: None,
            season_name: season.name,
            episodes: season
                .episodes
                .unwrap_or_default()
                .into_iter()
                .map(EpisodeRating::from)
                .collect(),
        }
    }
}

#[derive(Deserialize)]
pub struct EpisodeRatingQuery {
    #[serde(rename = "tmdbId", alias = "tmdbid", alias = "TmdbId")]
    tmdb_id: Option<String>,
    #[serde(alias = "Season")]
    season: Option<String>,
    #[serde(alias = "Episode")]
    episode: Option<String>,
}

#[get("/moonfin/tmdb/episoderating")]
pub async fn moonfin_tmdb_episode_rating(
    State(state): State<AppState>,
    session: AuthSession,
    Query(q): Query<EpisodeRatingQuery>,
) -> Response {
    if blank(
        q.tmdb_id
            .as_deref(),
    ) {
        return error_response(StatusCode::BAD_REQUEST, MISSING_TMDB_ID);
    }
    let (season, episode) = match (
        int_param(
            q.season
                .as_deref(),
            "season",
        ),
        int_param(
            q.episode
                .as_deref(),
            "episode",
        ),
    ) {
        (Ok(s), Ok(e)) => (s, e),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let Some(key) = key_for(
        &state,
        session
            .user
            .id,
    )
    .await
    else {
        return Json(EpisodeRating::failed(NO_KEY_MESSAGE)).into_response();
    };
    let id = q
        .tmdb_id
        .as_deref()
        .unwrap_or_default()
        .trim();
    Json(
        episode_rating(
            &state
                .ctx
                .config,
            &key,
            id,
            season,
            episode,
        )
        .await,
    )
    .into_response()
}

fn episode_cache_key(id: &str, season: i32, episode: i32) -> String {
    format!("tmdb:episode:{id}:{season}:{episode}")
}

async fn episode_rating(
    config: &Config,
    key: &str,
    id: &str,
    season: i32,
    episode: i32,
) -> EpisodeRating {
    let cache_key = episode_cache_key(id, season, episode);
    if let Some(hit) = cache_get::<EpisodeRating>(&cache_key) {
        return hit;
    }
    let path = [
        "tv",
        id,
        "season",
        &season.to_string(),
        "episode",
        &episode.to_string(),
    ];
    let upstream = match get_json(config, key, &path, &[]).await {
        Ok(v) => v,
        Err(f) => return EpisodeRating::failed(f.message()),
    };
    match serde_json::from_value::<UpstreamEpisode>(upstream) {
        Ok(ep) => {
            let result = EpisodeRating::from(ep);
            cache_put(cache_key, result.clone(), RATINGS_TTL);
            result
        }
        Err(e) => EpisodeRating::failed(Failure::Other(e.to_string()).message()),
    }
}

#[derive(Deserialize)]
pub struct SeasonRatingsQuery {
    #[serde(rename = "tmdbId", alias = "tmdbid", alias = "TmdbId")]
    tmdb_id: Option<String>,
    #[serde(alias = "Season")]
    season: Option<String>,
}

#[get("/moonfin/tmdb/seasonratings")]
pub async fn moonfin_tmdb_season_ratings(
    State(state): State<AppState>,
    session: AuthSession,
    Query(q): Query<SeasonRatingsQuery>,
) -> Response {
    if blank(
        q.tmdb_id
            .as_deref(),
    ) {
        return error_response(StatusCode::BAD_REQUEST, MISSING_TMDB_ID);
    }
    let season = match int_param(
        q.season
            .as_deref(),
        "season",
    ) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Some(key) = key_for(
        &state,
        session
            .user
            .id,
    )
    .await
    else {
        return Json(SeasonRatings::failed(NO_KEY_MESSAGE)).into_response();
    };
    let id = q
        .tmdb_id
        .as_deref()
        .unwrap_or_default()
        .trim();
    let cache_key = format!("tmdb:season:{id}:{season}");
    if let Some(hit) = cache_get::<SeasonRatings>(&cache_key) {
        return Json(hit).into_response();
    }
    let upstream = match get_json(
        &state
            .ctx
            .config,
        &key,
        &["tv", id, "season", &season.to_string()],
        &[],
    )
    .await
    {
        Ok(v) => v,
        Err(f) => return Json(SeasonRatings::failed(f.message())).into_response(),
    };
    let result = match serde_json::from_value::<UpstreamSeason>(upstream) {
        Ok(s) => SeasonRatings::from(s),
        Err(e) => {
            return Json(SeasonRatings::failed(
                Failure::Other(e.to_string()).message(),
            ))
            .into_response();
        }
    };
    // A season fetch also answers the per-episode route for the same season.
    for ep in &result.episodes {
        if let Some(n) = ep.episode_number {
            cache_put(episode_cache_key(id, season, n), ep.clone(), RATINGS_TTL);
        }
    }
    cache_put(cache_key, result.clone(), RATINGS_TTL);
    Json(result).into_response()
}

// ---------------------------------------------------------------------------
// PersonLinks
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
struct PersonLinks {
    success: bool,
    error: Option<String>,
    imdb_id: Option<String>,
    homepage: Option<String>,
    instagram: Option<String>,
    twitter: Option<String>,
    facebook: Option<String>,
    #[serde(rename = "tiktok")]
    tik_tok: Option<String>,
    #[serde(rename = "youtube")]
    you_tube: Option<String>,
}

impl PersonLinks {
    fn failed(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Default::default()
        }
    }
}

/// A profile handle as the app puts it into an address: `@?[A-Za-z0-9._-]{1,100}`.
/// Anything that could step out of that path is dropped.
fn valid_handle(value: &str) -> bool {
    let body = value
        .strip_prefix('@')
        .unwrap_or(value);
    (1..=100).contains(&body.len())
        && body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn valid_imdb_person(value: &str) -> bool {
    value
        .strip_prefix("nm")
        .is_some_and(|d| {
            !d.is_empty()
                && d.chars()
                    .all(|c| c.is_ascii_digit())
        })
}

/// Reads a person payload fetched with `append_to_response=external_ids`.
fn parse_person_links(person: &Value) -> PersonLinks {
    let empty = Value::Null;
    let ids = person
        .get("external_ids")
        .filter(|v| v.is_object())
        .unwrap_or(&empty);
    let handle = |name: &str| text(ids, name).filter(|v| valid_handle(v));
    PersonLinks {
        success: true,
        error: None,
        imdb_id: text(person, "imdb_id")
            .or_else(|| text(ids, "imdb_id"))
            .filter(|v| valid_imdb_person(v)),
        homepage: web_address(text(person, "homepage")),
        instagram: handle("instagram_id"),
        twitter: handle("twitter_id"),
        facebook: handle("facebook_id"),
        tik_tok: handle("tiktok_id"),
        you_tube: handle("youtube_id"),
    }
}

#[derive(Deserialize)]
pub struct PersonLinksQuery {
    #[serde(rename = "tmdbId", alias = "tmdbid", alias = "TmdbId")]
    tmdb_id: Option<String>,
}

#[get("/moonfin/tmdb/personlinks")]
pub async fn moonfin_tmdb_person_links(
    State(state): State<AppState>,
    session: AuthSession,
    Query(q): Query<PersonLinksQuery>,
) -> Response {
    if blank(
        q.tmdb_id
            .as_deref(),
    ) {
        return error_response(StatusCode::BAD_REQUEST, MISSING_TMDB_ID);
    }
    let Some(key) = key_for(
        &state,
        session
            .user
            .id,
    )
    .await
    else {
        return Json(PersonLinks::failed(NO_KEY_MESSAGE)).into_response();
    };
    let id = q
        .tmdb_id
        .as_deref()
        .unwrap_or_default()
        .trim();
    let cache_key = format!("tmdb:person:{id}");
    if let Some(hit) = cache_get::<PersonLinks>(&cache_key) {
        return Json(hit).into_response();
    }
    match get_json(
        &state
            .ctx
            .config,
        &key,
        &["person", id],
        &[("append_to_response", "external_ids")],
    )
    .await
    {
        Ok(person) => {
            let result = parse_person_links(&person);
            cache_put(cache_key, result.clone(), RATINGS_TTL);
            Json(result).into_response()
        }
        Err(f) => Json(PersonLinks::failed(f.message())).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Reviews
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Review {
    id: String,
    author: String,
    rating: Option<f64>,
    content: String,
    created_at: Option<String>,
    avatar_url: Option<String>,
    url: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Reviews {
    success: bool,
    error: Option<String>,
    total_results: i64,
    reviews: Vec<Review>,
}

impl Reviews {
    fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            total_results: 0,
            reviews: Vec::new(),
        }
    }
}

macro_rules! lazy_regex {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($pattern).expect("valid regex"));
    };
}

lazy_regex!(LINE_BREAK, r"(?i)<br\s*/?>");
lazy_regex!(PARAGRAPH, r"(?i)</?p(\s[^>]*)?>");
lazy_regex!(BOLD_STRONG, r"(?is)<strong>(.*?)</strong>");
lazy_regex!(BOLD_B, r"(?is)<b>(.*?)</b>");
lazy_regex!(ITALIC_EM, r"(?is)<em>(.*?)</em>");
lazy_regex!(ITALIC_I, r"(?is)<i>(.*?)</i>");
lazy_regex!(
    LINK,
    r#"(?is)<a\s[^>]*?href\s*=\s*["']([^"']+)["'][^>]*>(.*?)</a>"#
);
lazy_regex!(ANY_TAG, r"</?[a-zA-Z][^>]*>");
lazy_regex!(TRAILING_SPACE, r"[ \t]+\n");
lazy_regex!(EXTRA_BLANK_LINES, r"\n{3,}");
lazy_regex!(
    ENTITY,
    r"&(#[0-9]+|#[xX][0-9a-fA-F]+|[A-Za-z][A-Za-z0-9]*);"
);

fn decode_entity(entity: &str) -> Option<String> {
    if let Some(num) = entity.strip_prefix('#') {
        let code = match num
            .strip_prefix('x')
            .or_else(|| num.strip_prefix('X'))
        {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => num
                .parse()
                .ok()?,
        };
        return char::from_u32(code).map(String::from);
    }
    let c = match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201c}',
        "rdquo" => '\u{201d}',
        "hellip" => '\u{2026}',
        "copy" => '\u{a9}',
        "reg" => '\u{ae}',
        "trade" => '\u{2122}',
        "eacute" => '\u{e9}',
        "egrave" => '\u{e8}',
        "agrave" => '\u{e0}',
        "aacute" => '\u{e1}',
        "ouml" => '\u{f6}',
        "uuml" => '\u{fc}',
        "auml" => '\u{e4}',
        "ntilde" => '\u{f1}',
        _ => return None,
    };
    Some(c.to_string())
}

/// Turns TMDB's review HTML into plain CommonMark.
fn clean_content(raw: Option<&str>) -> String {
    let Some(raw) = raw.filter(|r| {
        !r.trim()
            .is_empty()
    }) else {
        return String::new();
    };
    let t = raw
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let t = LINE_BREAK.replace_all(&t, "\n");
    let t = PARAGRAPH.replace_all(&t, "\n\n");
    let t = BOLD_STRONG.replace_all(&t, "**$1**");
    let t = BOLD_B.replace_all(&t, "**$1**");
    let t = ITALIC_EM.replace_all(&t, "*$1*");
    let t = ITALIC_I.replace_all(&t, "*$1*");
    let t = LINK.replace_all(&t, |caps: &regex::Captures| {
        match web_address(Some(caps[1].to_string())) {
            Some(href) => format!("[{}]({href})", &caps[2]),
            None => caps[2].to_string(),
        }
    });
    let t = ANY_TAG.replace_all(&t, "");
    let t = ENTITY.replace_all(&t, |caps: &regex::Captures| {
        decode_entity(&caps[1]).unwrap_or_else(|| caps[0].to_string())
    });
    let t = TRAILING_SPACE.replace_all(&t, "\n");
    let t = EXTRA_BLANK_LINES.replace_all(&t, "\n\n");
    t.trim()
        .to_string()
}

/// TMDB gives either its own image path or a whole Gravatar address behind a
/// stray slash.
fn avatar(path: Option<String>) -> Option<String> {
    let path = path?;
    let rest = path.strip_prefix('/')?;
    if rest
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("http"))
    {
        web_address(Some(rest.to_string()))
    } else {
        Some(format!("{AVATAR_BASE}{path}"))
    }
}

fn total_results(page: &Value) -> i64 {
    page.get("total_results")
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

/// The reviews on a page, leaving out any without text.
fn parse_reviews(page: &Value) -> Vec<Review> {
    let Some(results) = page
        .get("results")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let empty = Value::Null;
    results
        .iter()
        .filter_map(|result| {
            let content = clean_content(text(result, "content").as_deref());
            if content.is_empty() {
                return None;
            }
            let details = result
                .get("author_details")
                .filter(|v| v.is_object())
                .unwrap_or(&empty);
            Some(Review {
                id: text(result, "id").unwrap_or_default(),
                author: text(details, "name")
                    .or_else(|| text(result, "author"))
                    .or_else(|| text(details, "username"))
                    .unwrap_or_default(),
                rating: details
                    .get("rating")
                    .and_then(Value::as_f64),
                content,
                created_at: text(result, "created_at"),
                avatar_url: avatar(text(details, "avatar_path")),
                url: web_address(text(result, "url")),
            })
        })
        .collect()
}

/// Anything that isn't a plain language code (an app's "system", say) is asked
/// in English.
fn request_language(asked: Option<&str>) -> String {
    let valid = asked
        .map(str::trim)
        .filter(|code| {
            let b = code.as_bytes();
            match b.len() {
                2 => b
                    .iter()
                    .all(u8::is_ascii_lowercase),
                5 => {
                    b[..2]
                        .iter()
                        .all(u8::is_ascii_lowercase)
                        && b[2] == b'-'
                        && b[3..]
                            .iter()
                            .all(u8::is_ascii_uppercase)
                }
                _ => false,
            }
        });
    valid
        .unwrap_or("en-US")
        .to_string()
}

/// TMDB has far fewer reviews outside English, so an empty page is asked again
/// in English.
fn should_ask_in_english(total: i64, language: &str) -> bool {
    total == 0 && !language.starts_with("en")
}

async fn fetch_reviews(
    config: &Config,
    key: &str,
    media: &str,
    id: &str,
    language: &str,
) -> Reviews {
    match get_json(
        config,
        key,
        &[media, id, "reviews"],
        &[("language", language)],
    )
    .await
    {
        Ok(page) => Reviews {
            success: true,
            error: None,
            total_results: total_results(&page),
            reviews: parse_reviews(&page),
        },
        Err(f) => Reviews::failed(f.message()),
    }
}

#[derive(Deserialize)]
pub struct ReviewsQuery {
    #[serde(rename = "tmdbId", alias = "tmdbid", alias = "TmdbId")]
    tmdb_id: Option<String>,
    #[serde(rename = "type", alias = "Type")]
    kind: Option<String>,
    #[serde(alias = "Language")]
    language: Option<String>,
}

#[get("/moonfin/tmdb/reviews")]
pub async fn moonfin_tmdb_reviews(
    State(state): State<AppState>,
    session: AuthSession,
    Query(q): Query<ReviewsQuery>,
) -> Response {
    if blank(
        q.tmdb_id
            .as_deref(),
    ) {
        return error_response(StatusCode::BAD_REQUEST, MISSING_TMDB_ID);
    }
    let Some(key) = key_for(
        &state,
        session
            .user
            .id,
    )
    .await
    else {
        return Json(Reviews::failed(NO_KEY_MESSAGE)).into_response();
    };
    let id = q
        .tmdb_id
        .as_deref()
        .unwrap_or_default()
        .trim();
    let media = media_type(
        q.kind
            .as_deref(),
    );
    let language = request_language(
        q.language
            .as_deref(),
    );
    let cache_key = format!("tmdb:reviews:{media}:{id}:{language}");
    if let Some(hit) = cache_get::<Reviews>(&cache_key) {
        return Json(hit).into_response();
    }
    let config = &state
        .ctx
        .config;
    let mut result = fetch_reviews(config, &key, media, id, &language).await;
    if result.success && should_ask_in_english(result.total_results, &language) {
        result = fetch_reviews(config, &key, media, id, "en-US").await;
    }
    if result.success {
        cache_put(cache_key, result.clone(), RATINGS_TTL);
    }
    Json(result).into_response()
}

// ---------------------------------------------------------------------------
// Details / Thumb
// ---------------------------------------------------------------------------

/// What a client shows for a title the server does not have.
#[derive(Debug, Clone, Serialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
struct TitleDetails {
    overview: Option<String>,
    /// TMDB score out of 10, `None` when nobody has voted.
    rating: Option<f64>,
    genres: Vec<String>,
    run_time_ticks: Option<i64>,
    backdrop_path: Option<String>,
    logo_path: Option<String>,
    trailer_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    thumb_path: Option<String>,
    details: TitleDetails,
}

/// `language=xx` plus English and untagged images and videos for titles with
/// none in that language.
fn details_query(language: &str) -> Vec<(&'static str, String)> {
    let langs = format!("{language},en,null");
    vec![
        ("language", language.to_string()),
        ("append_to_response", "images,videos".to_string()),
        ("include_image_language", langs.clone()),
        ("include_video_language", langs),
    ]
}

/// The two-letter metadata language, `en` when unset or not a two-letter code.
fn metadata_language(configured: Option<&str>) -> String {
    let code = configured
        .unwrap_or_default()
        .split('-')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if code.len() == 2 {
        code
    } else {
        "en".to_string()
    }
}

pub(super) fn str_of<'a>(v: &'a Value, name: &str) -> Option<&'a str> {
    v.get(name)?
        .as_str()
}

pub(super) fn array_of<'a>(v: &'a Value, name: &str) -> &'a [Value] {
    v.get(name)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// A movie has one runtime, a show lists what its episodes run.
fn runtime_minutes(details: &Value) -> i64 {
    if let Some(m) = details
        .get("runtime")
        .and_then(Value::as_i64)
    {
        return m;
    }
    array_of(details, "episode_run_time")
        .iter()
        .find_map(Value::as_i64)
        .unwrap_or(0)
}

fn textless_backdrop(images: &Value) -> Option<String> {
    array_of(images, "backdrops")
        .iter()
        .filter(|b| str_of(b, "iso_639_1").is_none())
        .filter_map(|b| str_of(b, "file_path"))
        .find(|p| !p.is_empty())
        .map(str::to_string)
}

/// Most apps cannot draw an SVG, so those logos are skipped. Preference is the
/// metadata language, then English, then untagged.
fn pick_logo(images: &Value, language: &str) -> Option<String> {
    let usable: Vec<(Option<&str>, &str)> = array_of(images, "logos")
        .iter()
        .filter_map(|l| Some((str_of(l, "iso_639_1"), str_of(l, "file_path")?)))
        .filter(|(_, path)| {
            !path.is_empty()
                && !path
                    .to_ascii_lowercase()
                    .ends_with(".svg")
        })
        .collect();
    [Some(language), Some("en"), None]
        .into_iter()
        .find_map(|wanted| {
            usable
                .iter()
                .find(|(lang, _)| *lang == wanted)
        })
        .map(|(_, path)| path.to_string())
}

/// A trailer beats a teaser, then an official upload, then one in the asked
/// language.
fn pick_trailer(details: &Value, language: &str) -> Option<String> {
    let results = details
        .get("videos")
        .map(|v| array_of(v, "results"))
        .unwrap_or_default();
    let mut candidates: Vec<(&Value, &str)> = results
        .iter()
        .filter(|v| {
            str_of(v, "site").is_some_and(|s| s.eq_ignore_ascii_case("YouTube"))
                && str_of(v, "key").is_some_and(|k| !k.is_empty())
        })
        .filter_map(|v| str_of(v, "type").map(|t| (v, t)))
        .filter(|(_, t)| matches!(*t, "Trailer" | "Teaser"))
        .collect();
    candidates.sort_by_key(|(v, kind)| {
        (
            u8::from(*kind != "Trailer"),
            u8::from(v.get("official") != Some(&Value::Bool(true))),
            u8::from(str_of(v, "iso_639_1") != Some(language)),
        )
    });
    candidates
        .first()
        .and_then(|(v, _)| str_of(v, "key"))
        .map(|key| format!("https://www.youtube.com/watch?v={key}"))
}

fn parse_title_details(details: &Value, language: &str) -> TitleDetails {
    let overview = str_of(details, "overview")
        .map(str::trim)
        .filter(|o| !o.is_empty())
        .map(str::to_string);
    let rating = (details
        .get("vote_count")
        .and_then(Value::as_i64)
        .is_some_and(|c| c > 0))
    .then(|| {
        details
            .get("vote_average")
            .and_then(Value::as_f64)
    })
    .flatten()
    .map(|avg| (avg * 10.0).round_ties_even() / 10.0);
    let genres = array_of(details, "genres")
        .iter()
        .filter_map(|g| str_of(g, "name"))
        .filter(|n| {
            !n.trim()
                .is_empty()
        })
        .map(str::to_string)
        .collect();
    let minutes = runtime_minutes(details);
    let images = details
        .get("images")
        .filter(|i| i.is_object());
    TitleDetails {
        overview,
        rating,
        genres,
        run_time_ticks: (minutes > 0).then(|| minutes * TICKS_PER_MINUTE),
        backdrop_path: images
            .and_then(textless_backdrop)
            .or_else(|| str_of(details, "backdrop_path").map(str::to_string)),
        logo_path: images.and_then(|i| pick_logo(i, language)),
        trailer_url: pick_trailer(details, language),
    }
}

/// The wide image: a backdrop in the metadata language (those carry the title
/// the way a library thumb does), else the main backdrop.
fn pick_thumb_path(details: &Value, language: &str) -> Option<String> {
    let titled = details
        .get("images")
        .map(|i| array_of(i, "backdrops"))
        .unwrap_or_default()
        .iter()
        .find(|b| {
            str_of(b, "iso_639_1").is_some_and(|l| l.eq_ignore_ascii_case(language))
        })
        .and_then(|b| str_of(b, "file_path"));
    titled
        .or_else(|| str_of(details, "backdrop_path"))
        .map(str::to_string)
}

/// First result of a `find` answer: movies before shows.
fn first_find_match(found: &Value) -> Option<(&'static str, i64)> {
    [("movie_results", "movie"), ("tv_results", "tv")]
        .into_iter()
        .find_map(|(field, kind)| {
            array_of(found, field)
                .first()
                .and_then(|r| {
                    r.get("id")
                        .and_then(Value::as_i64)
                })
                .map(|id| (kind, id))
        })
}

async fn find_by_imdb(
    config: &Config,
    key: &str,
    imdb: &str,
) -> Option<(&'static str, i64)> {
    let cache_key = format!("tmdb:find:{imdb}");
    if let Some(hit) = cache_get::<Option<(&'static str, i64)>>(&cache_key) {
        return hit;
    }
    let found = get_json(
        config,
        key,
        &["find", imdb],
        &[("external_source", "imdb_id")],
    )
    .await
    .ok()?;
    let result = first_find_match(&found);
    cache_put(cache_key, result, ENTRY_TTL);
    result
}

/// The wide image and details of a title, `None` when TMDB does not know it or
/// cannot be reached. An IMDb id is only used when there is no TMDB id.
async fn title_entry(
    state: &AppState,
    key: &str,
    mut media: &'static str,
    mut tmdb_id: Option<i64>,
    imdb: Option<&str>,
) -> Option<Entry> {
    let config = &state
        .ctx
        .config;
    if tmdb_id.is_none()
        && let Some(imdb) = imdb
            .map(str::trim)
            .filter(|i| !i.is_empty())
    {
        let (found_media, found_id) = find_by_imdb(config, key, imdb).await?;
        media = found_media;
        tmdb_id = Some(found_id);
    }
    let id = tmdb_id?;
    let cache_key = format!("tmdb:entry:{media}:{id}");
    if let Some(hit) = cache_get::<Option<Entry>>(&cache_key) {
        return hit;
    }
    let language = metadata_language(
        db::Settings::get_config_or_default(
            &state
                .ctx
                .db,
        )
        .await
        .preferred_metadata_language
        .as_deref(),
    );
    let query = details_query(&language);
    let query: Vec<(&str, &str)> = query
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect();
    match get_json(config, key, &[media, &id.to_string()], &query).await {
        Ok(details) => {
            let entry = Entry {
                thumb_path: pick_thumb_path(&details, &language),
                details: parse_title_details(&details, &language),
            };
            cache_put(cache_key, Some(entry.clone()), ENTRY_TTL);
            Some(entry)
        }
        Err(f) if f.is_not_found() => {
            cache_put(cache_key, None::<Entry>, ENTRY_TTL);
            None
        }
        Err(_) => None,
    }
}

#[derive(Deserialize)]
pub struct TitleQuery {
    #[serde(rename = "type", alias = "Type")]
    kind: Option<String>,
    #[serde(rename = "tmdbId", alias = "tmdbid", alias = "TmdbId")]
    tmdb_id: Option<String>,
    #[serde(rename = "imdbId", alias = "imdbid", alias = "ImdbId")]
    imdb_id: Option<String>,
    #[serde(alias = "Scheme")]
    scheme: Option<String>,
}

fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// Looks the title up for `Thumb` and `Details`; the `Err` is the answer to
/// send straight back.
async fn lookup_title(
    state: &AppState,
    session: &AuthSession,
    q: &TitleQuery,
) -> Result<Entry, Response> {
    let tmdb_id = optional_id(
        q.tmdb_id
            .as_deref(),
        "tmdbId",
    )?;
    let key = key_for(
        state,
        session
            .user
            .id,
    )
    .await
    .ok_or_else(not_found)?;
    title_entry(
        state,
        &key,
        media_type(
            q.kind
                .as_deref(),
        ),
        tmdb_id,
        q.imdb_id
            .as_deref(),
    )
    .await
    .ok_or_else(not_found)
}

/// Where a client loads the wide image from. A client that cannot follow an
/// http-to-https redirect (a Roku on a plain http server) asks for `scheme=http`.
fn thumb_location(image_base: &str, path: &str, scheme: Option<&str>) -> String {
    let base = image_base.trim_end_matches('/');
    let base = match (scheme, base.strip_prefix("https://")) {
        (Some(s), Some(rest)) if s.eq_ignore_ascii_case("http") => {
            format!("http://{rest}")
        }
        _ => base.to_string(),
    };
    format!("{base}/{THUMB_SIZE}{path}")
}

#[get("/moonfin/tmdb/thumb")]
pub async fn moonfin_tmdb_thumb(
    State(state): State<AppState>,
    session: AuthSession,
    Query(q): Query<TitleQuery>,
) -> Response {
    let entry = match lookup_title(&state, &session, &q).await {
        Ok(e) => e,
        Err(r) => return r,
    };
    let Some(path) = entry.thumb_path else {
        return not_found();
    };
    (
        StatusCode::FOUND,
        [
            (
                header::LOCATION,
                thumb_location(
                    &state
                        .ctx
                        .config
                        .tmdb_image_base_url,
                    &path,
                    q.scheme
                        .as_deref(),
                ),
            ),
            (header::CACHE_CONTROL, "public,max-age=86400".to_string()),
        ],
    )
        .into_response()
}

#[get("/moonfin/tmdb/details")]
pub async fn moonfin_tmdb_details(
    State(state): State<AppState>,
    session: AuthSession,
    Query(q): Query<TitleQuery>,
) -> Response {
    match lookup_title(&state, &session, &q).await {
        Ok(entry) => Json(entry.details).into_response(),
        Err(r) => r,
    }
}

// ---------------------------------------------------------------------------
// Studios
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct StudioCompany {
    pub(super) id: i64,
    pub(super) name: String,
    pub(super) has_logo: bool,
    pub(super) logo_url: Option<String>,
}

#[derive(Debug, Serialize, PartialEq)]
pub(super) struct StudioCompaniesResponse {
    pub(super) success: bool,
    pub(super) error: Option<String>,
    pub(super) companies: Vec<StudioCompany>,
}

impl StudioCompaniesResponse {
    pub(super) fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            companies: Vec::new(),
        }
    }
}

/// TMDB numbers networks and companies in separate spaces, so a network id can
/// equal an unrelated company id. Networks are negated to keep them apart.
fn network_cache_id(network_id: i64) -> i64 {
    -network_id
}

pub(super) fn logo_path_key(company_id: i64) -> String {
    format!("tmdb:studio-logo-path:{company_id}")
}

/// Companies then networks of a title, with the logo path of each that has one.
/// Entries without a name are dropped.
pub(super) fn parse_companies(details: &Value) -> Vec<(i64, String, Option<String>)> {
    let companies = array_of(details, "production_companies")
        .iter()
        .map(|c| (c, false));
    let networks = array_of(details, "networks")
        .iter()
        .map(|n| (n, true));
    companies
        .chain(networks)
        .filter_map(|(c, is_network)| {
            let name = str_of(c, "name")
                .map(str::trim)
                .filter(|n| !n.is_empty())?;
            let id = c
                .get("id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let logo = str_of(c, "logo_path")
                .filter(|p| {
                    !p.trim()
                        .is_empty()
                })
                .map(str::to_string);
            Some((
                if is_network { network_cache_id(id) } else { id },
                name.to_string(),
                logo,
            ))
        })
        .collect()
}

fn logo_url(image_base: &str, path: &str) -> String {
    format!("{}/{LOGO_SIZE}{path}", image_base.trim_end_matches('/'))
}

/// `GET /moonfin/tmdb/productioncompanies`, past the `tmdbId` check.
pub(crate) async fn production_companies(
    state: &AppState,
    user: Uuid,
    tmdb_id: &str,
    kind: Option<&str>,
) -> Response {
    let Some(key) = key_for(state, user).await else {
        return Json(StudioCompaniesResponse::failed(STUDIO_NO_KEY_MESSAGE))
            .into_response();
    };
    let media = media_type(kind);
    let id = tmdb_id.trim();
    let cache_key = format!("tmdb:studios:{media}:{id}");
    if let Some(companies) = cache_get::<Vec<StudioCompany>>(&cache_key) {
        return Json(StudioCompaniesResponse {
            success: true,
            error: None,
            companies,
        })
        .into_response();
    }
    let config = &state
        .ctx
        .config;
    let details = match get_json(config, &key, &[media, id], &[]).await {
        Ok(d) => d,
        Err(Failure::Other(m)) => {
            return Json(StudioCompaniesResponse::failed(Failure::Other(m).message()))
                .into_response();
        }
        Err(_) => {
            return Json(StudioCompaniesResponse::failed(
                "Failed to fetch from TMDB.",
            ))
            .into_response();
        }
    };
    let companies: Vec<StudioCompany> = parse_companies(&details)
        .into_iter()
        .map(|(company_id, name, logo)| {
            if let Some(path) = &logo {
                CACHE.save(logo_path_key(company_id), path.clone(), STUDIO_TTL);
            }
            StudioCompany {
                id: company_id,
                name,
                has_logo: logo.is_some(),
                logo_url: logo
                    .as_deref()
                    .map(|p| logo_url(&config.tmdb_image_base_url, p)),
            }
        })
        .collect();
    cache_put(cache_key, companies.clone(), STUDIO_TTL);
    Json(StudioCompaniesResponse {
        success: true,
        error: None,
        companies,
    })
    .into_response()
}

/// A company's logo path: remembered from `ProductionCompanies`, else asked of
/// TMDB (`company/{id}` or, for a negated network id, `network/{id}`).
async fn studio_logo_path(
    config: &Config,
    key: &str,
    company_id: i64,
) -> Option<String> {
    if let Some(path) = cache_get::<String>(&logo_path_key(company_id)) {
        return Some(path);
    }
    let (kind, id) = if company_id < 0 {
        ("network", -company_id)
    } else {
        ("company", company_id)
    };
    let found = get_json(config, key, &[kind, &id.to_string()], &[])
        .await
        .ok()?;
    let path = str_of(&found, "logo_path")
        .filter(|p| {
            !p.trim()
                .is_empty()
        })?
        .to_string();
    cache_put(logo_path_key(company_id), path.clone(), STUDIO_TTL);
    Some(path)
}

async fn download_logo(config: &Config, path: &str) -> Option<Vec<u8>> {
    let response = HTTP
        .get(logo_url(&config.tmdb_image_base_url, path))
        .send()
        .await
        .ok()?;
    if !response
        .status()
        .is_success()
    {
        return None;
    }
    let bytes = response
        .bytes()
        .await
        .ok()?;
    (!bytes.is_empty()).then(|| bytes.to_vec())
}

#[get("/moonfin/tmdb/studioimage/{company_id}")]
pub async fn moonfin_tmdb_studio_image(
    State(state): State<AppState>,
    session: AuthSession,
    Path(company_id): Path<i32>,
) -> Response {
    let company_id = i64::from(company_id);
    let cache_key = format!("{company_id}");
    let bytes: Arc<Vec<u8>> = match LOGOS.get::<Vec<u8>>(cache_key.clone()) {
        Some(hit) => hit,
        None => {
            let config = &state
                .ctx
                .config;
            let Some(key) = key_for(
                &state,
                session
                    .user
                    .id,
            )
            .await
            else {
                return not_found();
            };
            let Some(path) = studio_logo_path(config, &key, company_id).await else {
                return not_found();
            };
            let Some(bytes) = download_logo(config, &path).await else {
                return not_found();
            };
            let weight = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
            let shared = Arc::new(bytes);
            LOGOS.save_arc_with_weight(cache_key, shared.clone(), weight, STUDIO_TTL);
            shared
        }
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public,max-age=31536000,immutable"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes.to_vec(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;
    use crate::api::moonfin_test_support::Harness;
    use httpmock::{Method::GET, MockServer};
    use serde_json::json;

    const KEY: &str = "fake-v3-key";

    async fn configured(base: &MockServer) -> Harness {
        let api = format!("{}/3/", base.base_url());
        let images = format!("{}/img/", base.base_url());
        Harness::new_with(move |c| {
            c.tmdb_api_key = Some(Secret::new(KEY));
            c.tmdb_base_url = api;
            c.tmdb_image_base_url = images;
        })
        .await
    }

    // ---- pure helpers ----------------------------------------------------

    #[test]
    fn handles_reject_anything_that_could_leave_the_profile_path() {
        for ok in ["nolan", "@nolan", "a.b_c-d", "x"] {
            assert!(valid_handle(ok), "{ok}");
        }
        for bad in ["", "@", "a/b", "a b", "../x", "a?b", &"a".repeat(101)] {
            assert!(!valid_handle(bad), "{bad}");
        }
        assert!(valid_imdb_person("nm0634240"));
        assert!(!valid_imdb_person("tt0133093"));
        assert!(!valid_imdb_person("nm"));
        assert!(!valid_imdb_person("nm12a"));
    }

    #[test]
    fn person_links_keep_only_what_is_valid() {
        let person = json!({
            "imdb_id": "nm0634240",
            "homepage": "https://example.com/x",
            "external_ids": {
                "instagram_id": "chrisnolan",
                "twitter_id": "bad handle",
                "facebook_id": "",
                "tiktok_id": "@tok",
                "youtube_id": null
            }
        });
        let links = parse_person_links(&person);
        assert!(links.success);
        assert_eq!(
            links
                .imdb_id
                .as_deref(),
            Some("nm0634240")
        );
        assert_eq!(
            links
                .homepage
                .as_deref(),
            Some("https://example.com/x")
        );
        assert_eq!(
            links
                .instagram
                .as_deref(),
            Some("chrisnolan")
        );
        assert_eq!(links.twitter, None);
        assert_eq!(links.facebook, None);
        assert_eq!(
            links
                .tik_tok
                .as_deref(),
            Some("@tok")
        );
        assert_eq!(links.you_tube, None);

        let ids_only = json!({ "external_ids": { "imdb_id": "nm1" }, "homepage": "javascript:alert(1)" });
        let links = parse_person_links(&ids_only);
        assert_eq!(
            links
                .imdb_id
                .as_deref(),
            Some("nm1")
        );
        assert_eq!(links.homepage, None);

        // An invalid top-level imdb id does not fall back to external_ids.
        let invalid = json!({ "imdb_id": "tt1", "external_ids": { "imdb_id": "nm1" } });
        assert_eq!(parse_person_links(&invalid).imdb_id, None);
    }

    #[test]
    fn person_links_serialize_with_moonbase_names() {
        let value = serde_json::to_value(parse_person_links(&json!({}))).unwrap();
        assert_eq!(
            value,
            json!({
                "success": true, "error": null, "imdbId": null, "homepage": null,
                "instagram": null, "twitter": null, "facebook": null,
                "tiktok": null, "youtube": null
            })
        );
    }

    #[test]
    fn review_html_becomes_commonmark() {
        let raw = "<p>Great <strong>film</strong> &amp; <em>fun</em>.</p><p>See <a href=\"https://x.test/a\">this</a> or <a href=\"javascript:x\">that</a>.<br/>Bye &#8211; &mdash;</p>";
        assert_eq!(
            clean_content(Some(raw)),
            "Great **film** & *fun*.\n\nSee [this](https://x.test/a) or that.\nBye \u{2013} \u{2014}"
        );
        assert_eq!(clean_content(Some("   ")), "");
        assert_eq!(clean_content(None), "");
        assert_eq!(clean_content(Some("a\r\n\r\n\r\n\r\nb  \nc")), "a\n\nb\nc");
    }

    #[test]
    fn review_languages_and_avatars() {
        assert_eq!(request_language(Some("de")), "de");
        assert_eq!(request_language(Some(" pt-BR ")), "pt-BR");
        for bad in ["system", "EN", "en-us", "eng", "", "en_US"] {
            assert_eq!(request_language(Some(bad)), "en-US", "{bad}");
        }
        assert_eq!(request_language(None), "en-US");
        assert!(should_ask_in_english(0, "de"));
        assert!(!should_ask_in_english(0, "en-US"));
        assert!(!should_ask_in_english(3, "de"));

        assert_eq!(
            avatar(Some("/abc.jpg".into())).as_deref(),
            Some("https://image.tmdb.org/t/p/w185/abc.jpg")
        );
        assert_eq!(
            avatar(Some("/https://secure.gravatar.com/avatar/1".into())).as_deref(),
            Some("https://secure.gravatar.com/avatar/1")
        );
        assert_eq!(avatar(Some("abc.jpg".into())), None);
        assert_eq!(avatar(None), None);
    }

    #[test]
    fn reviews_without_text_are_dropped_and_author_falls_back() {
        let page = json!({
            "total_results": 3,
            "results": [
                { "id": "1", "author": "u1", "content": "  ",
                  "author_details": { "name": "N", "rating": 8.0 } },
                { "id": "2", "author": "u2", "content": "<p>ok</p>",
                  "created_at": "2024-01-01T00:00:00.000Z", "url": "https://t.test/r/2",
                  "author_details": { "name": "", "username": "un", "rating": 7.5,
                                      "avatar_path": "/a.png" } },
                { "id": "3", "content": "x", "author_details": { "username": "only" } }
            ]
        });
        assert_eq!(total_results(&page), 3);
        let reviews = parse_reviews(&page);
        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[0].author, "u2");
        assert_eq!(reviews[0].rating, Some(7.5));
        assert_eq!(reviews[0].content, "ok");
        assert_eq!(
            reviews[0]
                .avatar_url
                .as_deref(),
            Some("https://image.tmdb.org/t/p/w185/a.png")
        );
        assert_eq!(reviews[1].author, "only");
        assert_eq!(reviews[1].rating, None);
    }

    fn sample_details() -> Value {
        json!({
            "overview": "  A heist.  ",
            "vote_count": 100, "vote_average": 8.349,
            "genres": [ { "name": "Action" }, { "name": " " }, { "name": "Sci-Fi" } ],
            "runtime": 148,
            "backdrop_path": "/main.jpg",
            "images": {
                "backdrops": [
                    { "iso_639_1": "en", "file_path": "/en.jpg" },
                    { "iso_639_1": null, "file_path": "/plain.jpg" }
                ],
                "logos": [
                    { "iso_639_1": "fr", "file_path": "/fr.png" },
                    { "iso_639_1": "en", "file_path": "/en.svg" },
                    { "iso_639_1": "en", "file_path": "/en.png" }
                ]
            },
            "videos": { "results": [
                { "site": "YouTube", "key": "tease", "type": "Teaser", "official": true, "iso_639_1": "en" },
                { "site": "Vimeo", "key": "vim", "type": "Trailer" },
                { "site": "YouTube", "key": "unoff", "type": "Trailer", "official": false, "iso_639_1": "en" },
                { "site": "YouTube", "key": "off", "type": "Trailer", "official": true, "iso_639_1": "fr" },
                { "site": "YouTube", "key": "clip", "type": "Clip", "official": true }
            ] }
        })
    }

    #[test]
    fn details_map_the_way_moonbase_does() {
        let d = parse_title_details(&sample_details(), "en");
        assert_eq!(
            d.overview
                .as_deref(),
            Some("A heist.")
        );
        assert_eq!(d.rating, Some(8.3));
        assert_eq!(d.genres, ["Action", "Sci-Fi"]);
        assert_eq!(d.run_time_ticks, Some(148 * TICKS_PER_MINUTE));
        assert_eq!(
            d.backdrop_path
                .as_deref(),
            Some("/plain.jpg")
        );
        assert_eq!(
            d.logo_path
                .as_deref(),
            Some("/en.png")
        );
        // official beats unofficial among trailers; the trailer beats the teaser.
        assert_eq!(
            d.trailer_url
                .as_deref(),
            Some("https://www.youtube.com/watch?v=off")
        );
        let fr = parse_title_details(&sample_details(), "fr");
        assert_eq!(
            fr.logo_path
                .as_deref(),
            Some("/fr.png")
        );
    }

    #[test]
    fn details_edge_cases() {
        let none =
            parse_title_details(&json!({ "vote_count": 0, "vote_average": 9.0 }), "en");
        assert_eq!(none, TitleDetails::default());
        let tv = parse_title_details(&json!({ "episode_run_time": [45, 50] }), "en");
        assert_eq!(tv.run_time_ticks, Some(45 * TICKS_PER_MINUTE));
        let fallback = parse_title_details(&json!({ "backdrop_path": "/b.jpg" }), "en");
        assert_eq!(
            fallback
                .backdrop_path
                .as_deref(),
            Some("/b.jpg")
        );
    }

    #[test]
    fn thumb_prefers_a_titled_backdrop() {
        assert_eq!(
            pick_thumb_path(&sample_details(), "en").as_deref(),
            Some("/en.jpg")
        );
        assert_eq!(
            pick_thumb_path(&sample_details(), "de").as_deref(),
            Some("/main.jpg")
        );
        assert_eq!(pick_thumb_path(&json!({}), "en"), None);
        assert_eq!(
            thumb_location("https://image.tmdb.org/t/p/", "/x.jpg", None),
            "https://image.tmdb.org/t/p/w1280/x.jpg"
        );
        assert_eq!(
            thumb_location("https://image.tmdb.org/t/p/", "/x.jpg", Some("HTTP")),
            "http://image.tmdb.org/t/p/w1280/x.jpg"
        );
    }

    #[test]
    fn language_find_and_companies() {
        assert_eq!(metadata_language(Some("de-DE")), "de");
        assert_eq!(metadata_language(Some("eng")), "en");
        assert_eq!(metadata_language(None), "en");
        assert_eq!(
            first_find_match(
                &json!({ "movie_results": [], "tv_results": [ { "id": 7 } ] })
            ),
            Some(("tv", 7))
        );
        assert_eq!(
            first_find_match(
                &json!({ "movie_results": [ { "id": 1 } ], "tv_results": [ { "id": 7 } ] })
            ),
            Some(("movie", 1))
        );
        assert_eq!(first_find_match(&json!({})), None);

        let companies = parse_companies(&json!({
            "production_companies": [
                { "id": 10, "name": "Studio", "logo_path": "/s.png" },
                { "id": 11, "name": " ", "logo_path": "/x.png" },
                { "id": 12, "name": "No Logo", "logo_path": null }
            ],
            "networks": [ { "id": 10, "name": "Net", "logo_path": "/n.png" } ]
        }));
        assert_eq!(
            companies,
            vec![
                (10, "Studio".to_string(), Some("/s.png".to_string())),
                (12, "No Logo".to_string(), None),
                (-10, "Net".to_string(), Some("/n.png".to_string())),
            ]
        );
    }

    #[test]
    fn season_payload_maps_every_episode() {
        let season: UpstreamSeason = serde_json::from_value(json!({
            "name": "Season 1",
            "episodes": [
                { "name": "Pilot", "vote_average": 8.1, "vote_count": 12, "season_number": 1,
                  "episode_number": 1, "air_date": "2008-01-20", "still_path": "/p.jpg" },
                { "name": "Next", "vote_average": 0.0, "air_date": null }
            ]
        }))
        .unwrap();
        let mapped = SeasonRatings::from(season);
        assert!(mapped.success);
        assert_eq!(
            mapped
                .season_name
                .as_deref(),
            Some("Season 1")
        );
        assert_eq!(
            mapped
                .episodes
                .len(),
            2
        );
        let value: Value =
            serde_json::from_str(&serde_json::to_string(&mapped.episodes[0]).unwrap())
                .unwrap();
        assert_eq!(
            value,
            json!({
                "success": true, "error": null, "voteAverage": 8.1, "voteCount": 12,
                "name": "Pilot", "airDate": "2008-01-20", "seasonNumber": 1,
                "episodeNumber": 1, "stillPath": "/p.jpg"
            })
        );
    }

    #[test]
    fn urls_encode_segments_and_never_put_a_bearer_token_in_the_query() {
        let v3 = build_url("https://t.test/3/", &["tv", "1/2"], &[("a", "b")], "k3")
            .unwrap();
        assert_eq!(v3.as_str(), "https://t.test/3/tv/1%2F2?a=b&api_key=k3");
        let v4 =
            build_url("https://t.test/3/", &["person", "5"], &[], "eyJabc").unwrap();
        assert_eq!(v4.as_str(), "https://t.test/3/person/5");
        assert_eq!(
            Failure::RateLimited.message(),
            "TMDB rate limit reached. Try again later."
        );
        assert_eq!(Failure::Status(500).message(), "TMDB returned status 500");
    }

    // ---- not configured / bad requests -------------------------------------

    fn no_key_body() -> Value {
        json!({ "success": false, "error": NO_KEY_MESSAGE })
    }

    #[tokio::test]
    async fn json_routes_answer_not_configured_without_a_key() {
        let h = Harness::new().await;
        for (path, extra) in [
            (
                "/Moonfin/Tmdb/EpisodeRating?tmdbId=1&season=1&episode=1",
                json!({
                "voteAverage": null, "voteCount": null, "name": null, "airDate": null,
                "seasonNumber": null, "episodeNumber": null, "stillPath": null }),
            ),
            (
                "/Moonfin/Tmdb/SeasonRatings?tmdbId=1&season=1",
                json!({
                "seasonName": null, "episodes": [] }),
            ),
            (
                "/Moonfin/Tmdb/PersonLinks?tmdbId=1",
                json!({
                "imdbId": null, "homepage": null, "instagram": null, "twitter": null,
                "facebook": null, "tiktok": null, "youtube": null }),
            ),
            (
                "/Moonfin/Tmdb/Reviews?tmdbId=1&type=tv",
                json!({
                "totalResults": 0, "reviews": [] }),
            ),
        ] {
            let resp = h
                .get(&h.token, path)
                .await;
            resp.assert_status_ok();
            let mut expected = no_key_body();
            for (k, v) in extra
                .as_object()
                .unwrap()
            {
                expected[k] = v.clone();
            }
            assert_eq!(resp.json::<Value>(), expected, "{path}");
        }
    }

    #[tokio::test]
    async fn thumb_details_and_studio_image_are_404_without_a_key() {
        let h = Harness::new().await;
        for path in [
            "/Moonfin/Tmdb/Thumb?type=movie&tmdbId=603",
            "/Moonfin/Tmdb/Details?type=movie&tmdbId=603",
            "/Moonfin/Tmdb/StudioImage/420",
        ] {
            h.get(&h.token, path)
                .await
                .assert_status(StatusCode::NOT_FOUND);
        }
    }

    #[tokio::test]
    async fn missing_tmdb_id_is_400_and_routes_need_auth() {
        let h = Harness::new().await;
        for path in [
            "/Moonfin/Tmdb/EpisodeRating?season=1&episode=1",
            "/Moonfin/Tmdb/SeasonRatings?season=1",
            "/Moonfin/Tmdb/PersonLinks",
            "/Moonfin/Tmdb/Reviews?tmdbId=%20",
        ] {
            let resp = h
                .get(&h.token, path)
                .await;
            resp.assert_status(StatusCode::BAD_REQUEST);
            assert_eq!(
                resp.json::<Value>(),
                json!({ "Error": "Missing required parameter: tmdbId" }),
                "{path}"
            );
            h.server
                .get(path)
                .await
                .assert_status(StatusCode::UNAUTHORIZED);
        }
        h.get(&h.token, "/Moonfin/Tmdb/EpisodeRating?tmdbId=1&season=x")
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        h.get(&h.token, "/Moonfin/Tmdb/Thumb?tmdbId=abc")
            .await
            .assert_status(StatusCode::BAD_REQUEST);
    }

    // ---- configured, against a local mock of TMDB --------------------------

    #[tokio::test]
    async fn episode_rating_is_proxied_mapped_and_cached() {
        let mock = MockServer::start();
        let m = mock.mock(|when, then| {
            when.method(GET)
                .path("/3/tv/9001/season/2/episode/3")
                .query_param("api_key", KEY);
            then.status(200).json_body(json!({
                "name": "Ep", "vote_average": 7.5, "vote_count": 40, "season_number": 2,
                "episode_number": 3, "air_date": "2020-05-05", "still_path": "/s.jpg",
                "unrelated": true
            }));
        });
        let h = configured(&mock).await;
        let url = "/Moonfin/Tmdb/EpisodeRating?tmdbId=9001&season=2&episode=3";
        for _ in 0..2 {
            let resp = h
                .get(&h.token, url)
                .await;
            resp.assert_status_ok();
            assert_eq!(
                resp.json::<Value>(),
                json!({
                    "success": true, "error": null, "voteAverage": 7.5, "voteCount": 40,
                    "name": "Ep", "airDate": "2020-05-05", "seasonNumber": 2,
                    "episodeNumber": 3, "stillPath": "/s.jpg"
                })
            );
        }
        m.assert_hits(1);
    }

    #[tokio::test]
    async fn upstream_failures_are_200_success_false_and_not_cached() {
        let mock = MockServer::start();
        let mut limited = mock.mock(|when, then| {
            when.method(GET)
                .path("/3/person/9002");
            then.status(429);
        });
        let h = configured(&mock).await;
        let resp = h
            .get(&h.token, "/Moonfin/Tmdb/PersonLinks?tmdbId=9002")
            .await;
        resp.assert_status_ok();
        let body = resp.json::<Value>();
        assert_eq!(body["success"], false);
        assert_eq!(body["error"], "TMDB rate limit reached. Try again later.");
        limited.delete();

        mock.mock(|when, then| {
            when.method(GET)
                .path("/3/tv/9003/season/1");
            then.status(404);
        });
        let resp = h
            .get(&h.token, "/Moonfin/Tmdb/SeasonRatings?tmdbId=9003&season=1")
            .await;
        resp.assert_status_ok();
        assert_eq!(resp.json::<Value>()["error"], "TMDB returned status 404");
    }

    #[tokio::test]
    async fn season_ratings_prime_the_episode_route() {
        let mock = MockServer::start();
        mock.mock(|when, then| {
            when.method(GET)
                .path("/3/tv/9004/season/1");
            then.status(200)
                .json_body(json!({
                    "name": "S1",
                    "episodes": [ { "name": "A", "vote_average": 9.0, "vote_count": 3,
                                    "season_number": 1, "episode_number": 1 } ]
                }));
        });
        let h = configured(&mock).await;
        let resp = h
            .get(&h.token, "/Moonfin/Tmdb/SeasonRatings?tmdbId=9004&season=1")
            .await;
        resp.assert_status_ok();
        let body = resp.json::<Value>();
        assert_eq!(body["seasonName"], "S1");
        assert_eq!(body["episodes"][0]["voteAverage"], 9.0);
        // No mock exists for the episode URL: it can only be answered from cache.
        let ep = h
            .get(
                &h.token,
                "/Moonfin/Tmdb/EpisodeRating?tmdbId=9004&season=1&episode=1",
            )
            .await;
        ep.assert_status_ok();
        assert_eq!(ep.json::<Value>()["name"], "A");
    }

    #[tokio::test]
    async fn person_links_are_fetched_with_external_ids() {
        let mock = MockServer::start();
        let m = mock.mock(|when, then| {
            when.method(GET)
                .path("/3/person/9005")
                .query_param("append_to_response", "external_ids");
            then.status(200)
                .json_body(json!({
                    "imdb_id": "nm9", "homepage": "https://p.test/",
                    "external_ids": { "instagram_id": "ig" }
                }));
        });
        let h = configured(&mock).await;
        let resp = h
            .get(&h.token, "/Moonfin/Tmdb/PersonLinks?tmdbId=9005")
            .await;
        resp.assert_status_ok();
        let body = resp.json::<Value>();
        assert_eq!(body["success"], true);
        assert_eq!(body["imdbId"], "nm9");
        assert_eq!(body["instagram"], "ig");
        assert_eq!(body["twitter"], Value::Null);
        m.assert_hits(1);
    }

    #[tokio::test]
    async fn reviews_fall_back_to_english_when_the_language_has_none() {
        let mock = MockServer::start();
        let de = mock.mock(|when, then| {
            when.method(GET)
                .path("/3/tv/9006/reviews")
                .query_param("language", "de");
            then.status(200)
                .json_body(json!({ "total_results": 0, "results": [] }));
        });
        let en = mock.mock(|when, then| {
            when.method(GET)
                .path("/3/tv/9006/reviews")
                .query_param("language", "en-US");
            then.status(200).json_body(json!({
                "total_results": 1,
                "results": [ { "id": "r", "author": "a", "content": "<p>Fine</p>" } ]
            }));
        });
        let h = configured(&mock).await;
        let resp = h
            .get(
                &h.token,
                "/Moonfin/Tmdb/Reviews?tmdbId=9006&type=tv&language=de",
            )
            .await;
        resp.assert_status_ok();
        let body = resp.json::<Value>();
        assert_eq!(body["success"], true);
        assert_eq!(body["totalResults"], 1);
        assert_eq!(body["reviews"][0]["content"], "Fine");
        de.assert_hits(1);
        en.assert_hits(1);
    }

    #[tokio::test]
    async fn details_and_thumb_share_one_upstream_call() {
        let mock = MockServer::start();
        let m = mock.mock(|when, then| {
            when.method(GET)
                .path("/3/movie/9007")
                .query_param("append_to_response", "images,videos");
            then.status(200).json_body(json!({
                "overview": "Plot", "vote_count": 5, "vote_average": 6.04,
                "genres": [ { "name": "Drama" } ], "runtime": 100,
                "backdrop_path": "/b.jpg",
                "images": { "backdrops": [ { "iso_639_1": "en", "file_path": "/t.jpg" } ], "logos": [] },
                "videos": { "results": [] }
            }));
        });
        let h = configured(&mock).await;
        let details = h
            .get(&h.token, "/Moonfin/Tmdb/Details?type=movie&tmdbId=9007")
            .await;
        details.assert_status_ok();
        assert_eq!(
            details.json::<Value>(),
            json!({
                "overview": "Plot", "rating": 6.0, "genres": ["Drama"],
                "runTimeTicks": 100i64 * TICKS_PER_MINUTE, "backdropPath": "/b.jpg",
                "logoPath": null, "trailerUrl": null
            })
        );
        let thumb = h
            .get(&h.token, "/Moonfin/Tmdb/Thumb?type=movie&tmdbId=9007")
            .await;
        thumb.assert_status(StatusCode::FOUND);
        assert_eq!(
            thumb
                .header(header::LOCATION)
                .to_str()
                .unwrap(),
            format!("{}/img/w1280/t.jpg", mock.base_url())
        );
        assert_eq!(
            thumb
                .header(header::CACHE_CONTROL)
                .to_str()
                .unwrap(),
            "public,max-age=86400"
        );
        m.assert_hits(1);
    }

    #[tokio::test]
    async fn details_resolve_an_imdb_id_and_unknown_titles_are_404() {
        let mock = MockServer::start();
        mock.mock(|when, then| {
            when.method(GET)
                .path("/3/find/tt9008")
                .query_param("external_source", "imdb_id");
            then.status(200)
                .json_body(json!({
                    "movie_results": [], "tv_results": [ { "id": 9008 } ]
                }));
        });
        mock.mock(|when, then| {
            when.method(GET)
                .path("/3/tv/9008");
            then.status(200)
                .json_body(json!({ "overview": "Show" }));
        });
        mock.mock(|when, then| {
            when.method(GET)
                .path("/3/movie/9009");
            then.status(404);
        });
        let h = configured(&mock).await;
        let resp = h
            .get(&h.token, "/Moonfin/Tmdb/Details?imdbId=tt9008")
            .await;
        resp.assert_status_ok();
        assert_eq!(resp.json::<Value>()["overview"], "Show");
        h.get(&h.token, "/Moonfin/Tmdb/Details?type=movie&tmdbId=9009")
            .await
            .assert_status(StatusCode::NOT_FOUND);
        h.get(&h.token, "/Moonfin/Tmdb/Thumb")
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn production_companies_and_studio_images_round_trip() {
        let mock = MockServer::start();
        mock.mock(|when, then| {
            when.method(GET).path("/3/tv/9010");
            then.status(200).json_body(json!({
                "production_companies": [ { "id": 9011, "name": "Studio", "logo_path": "/s.png" } ],
                "networks": [ { "id": 9012, "name": "Net", "logo_path": null } ]
            }));
        });
        let logo = mock.mock(|when, then| {
            when.method(GET)
                .path("/img/w500/s.png");
            then.status(200)
                .body("PNGDATA");
        });
        let h = configured(&mock).await;
        let resp = h
            .get(
                &h.token,
                "/Moonfin/Tmdb/ProductionCompanies?tmdbId=9010&type=tv",
            )
            .await;
        resp.assert_status_ok();
        assert_eq!(
            resp.json::<Value>(),
            json!({
                "success": true, "error": null,
                "companies": [
                    { "id": 9011, "name": "Studio", "hasLogo": true,
                      "logoUrl": format!("{}/img/w500/s.png", mock.base_url()) },
                    { "id": -9012, "name": "Net", "hasLogo": false, "logoUrl": null }
                ]
            })
        );
        for _ in 0..2 {
            let image = h
                .get(&h.token, "/Moonfin/Tmdb/StudioImage/9011")
                .await;
            image.assert_status_ok();
            assert_eq!(
                image
                    .header(header::CONTENT_TYPE)
                    .to_str()
                    .unwrap(),
                "image/png"
            );
            assert_eq!(
                image
                    .header(header::CACHE_CONTROL)
                    .to_str()
                    .unwrap(),
                "public,max-age=31536000,immutable"
            );
            assert_eq!(
                image
                    .as_bytes()
                    .as_ref(),
                b"PNGDATA"
            );
        }
        logo.assert_hits(1);
        h.get(&h.token, "/Moonfin/Tmdb/StudioImage/-9012")
            .await
            .assert_status(StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn ping_tmdb_flags_all_follow_the_server_key() {
        const FLAGS: [&str; 5] = [
            "tmdbAvailable",
            "tmdbThumbsSupported",
            "tmdbPersonLinksSupported",
            "tmdbReviewsSupported",
            "tmdbDetailsSupported",
        ];
        let without = Harness::new().await;
        let body = without
            .get(&without.token, "/Moonfin/Ping")
            .await
            .json::<Value>();
        for flag in FLAGS {
            assert_eq!(body[flag], false, "{flag} without a key");
        }
        let mock = MockServer::start();
        let with = configured(&mock).await;
        let body = with
            .get(&with.token, "/Moonfin/Ping")
            .await
            .json::<Value>();
        for flag in FLAGS {
            assert_eq!(body[flag], true, "{flag} with a key");
        }
        // A blank key is no key.
        let blank =
            Harness::new_with(|c| c.tmdb_api_key = Some(Secret::new("  "))).await;
        let body = blank
            .get(&blank.token, "/Moonfin/Ping")
            .await
            .json::<Value>();
        assert_eq!(body["tmdbThumbsSupported"], false);
    }

    #[tokio::test]
    async fn the_users_own_key_wins_and_a_bearer_token_goes_in_a_header() {
        let mock = MockServer::start();
        let m = mock.mock(|when, then| {
            when.method(GET)
                .path("/3/person/9013")
                .header("authorization", "Bearer eyJuser")
                .matches(|req| {
                    !req.query_params
                        .as_ref()
                        .is_some_and(|q| {
                            q.iter()
                                .any(|(k, _)| k == "api_key")
                        })
                });
            then.status(200)
                .json_body(json!({}));
        });
        let h = configured(&mock).await;
        h.server
            .post("/Moonfin/Settings/Profile/global")
            .add_header(
                http::header::AUTHORIZATION,
                http::HeaderValue::from_str(
                    &crate::integration_test::auth_header_with_token(&h.token),
                )
                .unwrap(),
            )
            .json(&json!({ "profile": { "tmdbApiKey": "eyJuser" }, "clientId": "t" }))
            .await
            .assert_status_ok();
        h.get(&h.token, "/Moonfin/Tmdb/PersonLinks?tmdbId=9013")
            .await
            .assert_status_ok();
        m.assert_hits(1);
    }
}
