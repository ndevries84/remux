//! Moonfin home rows: MDBList official lists, "Watching now" and custom
//! chart rows.
//!
//! * `GET /Moonfin/MdbList/Lists`: the catalog of MDBList official lists.
//! * `GET /Moonfin/MdbList/Lists/{slug}/Items[?mediatype=movie|show]`
//! * `GET /Moonfin/MdbList/WatchingNow[?profile=]`
//! * `GET /Moonfin/CustomRows/Items?source=&type=&params=<json>[&language=][&refresh=]`
//!   with the sources `mdblist`, `tmdb`, `tmdb_chart`, `tmdb_discover` (named
//!   charts, see `moonfin_charts`) and `justwatch` (MDBList's JustWatch
//!   streaming charts, `type` `movie` or `show`, `region` param).
//!
//! Wire shapes follow Moonbase 3.1.0 (`MdbListController`,
//! `CustomRowController`): always `200 {success, error, ...}` for anything the
//! client should read as "no row" (no key, upstream failure), `400
//! {"Error": ...}` only for malformed requests, never a 404.
//!
//! Deliberate deviation: Moonbase returns the whole external list and lets
//! the client match titles against the library. Here the server matches by
//! IMDb / TMDB / TVDB id and returns **only titles the caller owns and may
//! see**, using the same policy filters as browsing (`apply_user_policy` +
//! `get_by_filter`), so a parental limit or tag/filter-rule policy can never
//! be bypassed by an external chart. Each returned item carries
//! `remux.itemId`, the library item to open.
//!
//! Upstream data (the unmatched, shared list) is cached in memory per request
//! shape; matching runs per user on every request. MDBList lists are cached
//! six hours, custom rows 24 hours, Watching now 4.5 minutes. A 429 gates the
//! API key through the shared MDBList service.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use dashmap::DashMap;
use regex::Regex;
use remux_macros::get;
use remux_sdks::remux::AnyProviderIds;
use remux_utils::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum_macros::EnumString;
use tracing::warn;
use uuid::Uuid;

use crate::{
    AppState,
    api::{
        items::apply_user_policy,
        moonfin_charts,
        moonfin_mdblist::{
            NO_KEY_MESSAGE, RATE_LIMIT_MESSAGE, normalize_profile, retry_after,
        },
        moonfin_settings::{error_response, internal_error, resolved_profile},
        moonfin_tmdb_proxy,
    },
    db::{self, auth::AuthSession},
};

const LISTS_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const ROWS_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const WATCHING_TTL: Duration = Duration::from_secs(270);
/// Items kept from an official list (Moonbase's default).
const OFFICIAL_MAX_ITEMS: usize = 250;
/// Items kept from a custom MDBList row (Moonbase's `MdbListMaxItems`).
const ROW_MAX_ITEMS: usize = 500;
const PAGE_SIZE: &str = "100";
const MAX_PAGES: usize = 10;
/// Library lookups per query, so the id lists stay small.
const MATCH_CHUNK: usize = 100;
const TICKS_PER_SECOND: i64 = 10_000_000;

/// Moonbase's wording when the lists were never fetched.
const LISTS_NOT_CACHED: &str = "No MDBList lists cached yet. Ask your server admin to set a server-wide MDBList key and run the Moonfin MDBList Official Lists Sync task.";
const LIST_NOT_CACHED: &str = "This list is not cached yet. It may sync on the next run of the Moonfin MDBList Official Lists Sync task.";
const MDBLIST_ROW_NO_KEY: &str = "MDBList API key is not configured.";
const TMDB_ROW_NO_KEY: &str = "TMDB API key is not configured.";
const WATCHING_DISABLED: &str =
    "MDBList Watching Now is turned off in Moonfin settings.";

static CACHE: LazyLock<Store> = LazyLock::new(|| Store::new(2_000));
/// One lock per cache key so concurrent requests share a single fetch.
static IN_FLIGHT: LazyLock<DashMap<String, Arc<tokio::sync::Mutex<()>>>> =
    LazyLock::new(DashMap::new);

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// A title's kind in external lists. Parses every spelling the upstream
/// services use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumString)]
#[strum(ascii_case_insensitive)]
enum Kind {
    #[strum(serialize = "movie", serialize = "movies")]
    Movie,
    #[strum(
        serialize = "show",
        serialize = "shows",
        serialize = "series",
        serialize = "tv"
    )]
    Show,
}

impl Kind {
    fn parse(raw: &str) -> Option<Self> {
        raw.trim()
            .parse()
            .ok()
    }

    /// MDBList's wording (`movie` / `show`).
    fn mdblist(self) -> &'static str {
        match self {
            Kind::Movie => "movie",
            Kind::Show => "show",
        }
    }

    /// Custom-row wording (`Movie` / `Series`).
    fn row(self) -> &'static str {
        match self {
            Kind::Movie => "Movie",
            Kind::Show => "Series",
        }
    }

    fn media_kind(self) -> db::MediaKind {
        match self {
            Kind::Movie => db::MediaKind::Movie,
            Kind::Show => db::MediaKind::Series,
        }
    }
}

/// One title of an external list, before library matching.
#[derive(Clone, Debug, PartialEq)]
struct ExtItem {
    tmdb: Option<i64>,
    imdb: Option<String>,
    tvdb: Option<i64>,
    title: String,
    kind: Kind,
    year: Option<i64>,
    rank: Option<i64>,
    poster: Option<String>,
    backdrop: Option<String>,
}

/// Casing matches the client's `providerIds` (Imdb/Tmdb/Tvdb).
#[derive(Serialize)]
struct ProviderIdsOut {
    #[serde(rename = "Imdb")]
    imdb: Option<String>,
    #[serde(rename = "Tmdb")]
    tmdb: Option<String>,
    #[serde(rename = "Tvdb")]
    tvdb: Option<String>,
}

impl ProviderIdsOut {
    fn of(item: &ExtItem) -> Self {
        Self {
            imdb: item
                .imdb
                .clone(),
            tmdb: item
                .tmdb
                .map(|v| v.to_string()),
            tvdb: item
                .tvdb
                .map(|v| v.to_string()),
        }
    }
}

/// Additive Remux extension carried by every returned item.
#[derive(Serialize)]
struct RemuxExt {
    #[serde(rename = "itemId")]
    item_id: String,
}

impl RemuxExt {
    fn of(media: &db::Media) -> Self {
        Self {
            item_id: media
                .id
                .simple()
                .to_string(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListItemOut {
    id: Option<i64>,
    name: String,
    #[serde(rename = "type")]
    kind: &'static str,
    production_year: Option<i64>,
    rank: Option<i64>,
    poster: Option<String>,
    provider_ids: ProviderIdsOut,
    remux: RemuxExt,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RowItemOut {
    id: Option<i64>,
    name: String,
    #[serde(rename = "type")]
    kind: &'static str,
    production_year: Option<i64>,
    rank: Option<i64>,
    provider_ids: ProviderIdsOut,
    user_rating: Option<String>,
    rating: Option<f64>,
    official_rating: Option<String>,
    poster_url: Option<String>,
    backdrop_url: Option<String>,
    overview: Option<String>,
    genres: Option<Vec<String>>,
    run_time_ticks: Option<i64>,
    remux: RemuxExt,
}

#[derive(Serialize)]
struct Envelope<T: Serialize> {
    success: bool,
    error: Option<String>,
    #[serde(flatten)]
    body: T,
}

#[derive(Serialize)]
struct ItemsBody<T: Serialize> {
    items: Vec<T>,
}

#[derive(Serialize)]
struct ListItemsBody {
    slug: String,
    items: Vec<ListItemOut>,
}

#[derive(Serialize)]
struct CatalogBody {
    lists: Vec<CatalogEntry>,
}

#[derive(Clone, Serialize)]
struct CatalogEntry {
    slug: String,
    name: String,
    mediatype: Option<String>,
    count: i64,
}

fn ok_json<T: Serialize>(body: T) -> Response {
    Json(Envelope {
        success: true,
        error: None,
        body,
    })
    .into_response()
}

fn failed_json<T: Serialize>(error: impl Into<String>, body: T) -> Response {
    Json(Envelope {
        success: false,
        error: Some(error.into()),
        body,
    })
    .into_response()
}

fn bad_request(message: &str) -> Response {
    error_response(StatusCode::BAD_REQUEST, message)
}

// ---------------------------------------------------------------------------
// Pure helpers: parsing
// ---------------------------------------------------------------------------

/// A JSON number or numeric string as an integer.
fn lenient_i64(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| {
                n.as_f64()
                    .map(|f| f as i64)
            }),
        Value::String(s) => s
            .trim()
            .parse()
            .ok(),
        _ => None,
    }
}

fn non_blank(v: Option<&Value>) -> Option<String> {
    v?.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// MDBList's `append_to_response=poster` returns full TMDB image URLs at a
/// fixed size; clients want the relative path (`/abc.jpg`) to pick their own.
fn normalize_tmdb_image_path(url: Option<String>) -> Option<String> {
    let url = url?;
    if !url
        .to_ascii_lowercase()
        .starts_with("http")
    {
        return Some(url);
    }
    let lower = url.to_ascii_lowercase();
    let Some(marker) = lower.find("/t/p/") else {
        return Some(url);
    };
    let after = marker + 5;
    match url[after..].find('/') {
        Some(i) => Some(url[after + i..].to_string()),
        None => Some(url),
    }
}

/// Titles of one MDBList list page: `movies` and `shows` buckets (or a bare
/// array, the older shape). Returns how many titles the page held (so paging
/// stops at an empty page, not at one holding only the other type) and the
/// titles, restricted to `only` when set.
fn parse_mdblist_page(page: &Value, only: Option<Kind>) -> (usize, Vec<ExtItem>) {
    let mut count = 0;
    let mut items = Vec::new();
    if let Some(arr) = page.as_array() {
        return (arr.len(), parse_mdblist_items(arr, None, only));
    }
    for (property, bucket) in [("movies", Kind::Movie), ("shows", Kind::Show)] {
        if let Some(arr) = page
            .get(property)
            .and_then(Value::as_array)
        {
            count += arr.len();
            items.extend(parse_mdblist_items(arr, Some(bucket), only));
        }
    }
    (count, items)
}

fn parse_mdblist_items(
    arr: &[Value],
    bucket: Option<Kind>,
    only: Option<Kind>,
) -> Vec<ExtItem> {
    arr.iter()
        .filter_map(|raw| {
            let ids = raw.get("ids");
            let tmdb = lenient_i64(ids.and_then(|i| i.get("tmdb")))
                .or_else(|| lenient_i64(raw.get("id")));
            let imdb = non_blank(ids.and_then(|i| i.get("imdb")))
                .or_else(|| non_blank(raw.get("imdb_id")));
            let tvdb = lenient_i64(ids.and_then(|i| i.get("tvdb")))
                .or_else(|| lenient_i64(raw.get("tvdb_id")));
            let kind = non_blank(raw.get("mediatype"))
                .and_then(|m| Kind::parse(&m))
                .or(bucket)
                .unwrap_or(Kind::Movie);
            if only.is_some_and(|o| o != kind) {
                return None;
            }
            Some(ExtItem {
                tmdb,
                imdb,
                tvdb,
                title: non_blank(raw.get("title")).unwrap_or_else(|| "Unknown".into()),
                kind,
                // A JustWatch chart row names its year `year`.
                year: lenient_i64(raw.get("release_year"))
                    .or_else(|| lenient_i64(raw.get("year"))),
                rank: lenient_i64(raw.get("rank")),
                poster: normalize_tmdb_image_path(non_blank(raw.get("poster"))),
                backdrop: None,
            })
        })
        .collect()
}

/// Titles of a TMDB list/collection/chart. `default_kind` is what the
/// results hold when they do not say (only trending marks each result).
fn parse_tmdb_results(arr: &[Value], default_kind: Kind) -> Vec<ExtItem> {
    arr.iter()
        .enumerate()
        .map(|(i, raw)| {
            let kind = non_blank(raw.get("media_type"))
                .and_then(|m| Kind::parse(&m))
                .unwrap_or(default_kind);
            let date = non_blank(raw.get("release_date"))
                .or_else(|| non_blank(raw.get("first_air_date")));
            ExtItem {
                tmdb: lenient_i64(raw.get("id")),
                imdb: None,
                tvdb: None,
                title: non_blank(raw.get("title"))
                    .or_else(|| non_blank(raw.get("name")))
                    .unwrap_or_default(),
                kind,
                year: date
                    .as_deref()
                    .and_then(|d| d.get(..4))
                    .and_then(|y| {
                        y.parse()
                            .ok()
                    }),
                rank: Some(i as i64 + 1),
                poster: non_blank(raw.get("poster_path")),
                backdrop: non_blank(raw.get("backdrop_path")),
            }
        })
        .collect()
}

/// What a TMDB chart holds when its results do not say: a path naming `tv`
/// is shows, anything else movies.
fn chart_kind(path: &str) -> Kind {
    if path
        .split('?')
        .next()
        .unwrap_or_default()
        .split('/')
        .any(|s| s == "tv")
    {
        Kind::Show
    } else {
        Kind::Movie
    }
}

/// Titles of an MDBList JustWatch chart: rows under `results`, in chart
/// order. A title MDBList could not match carries no ids and cannot become a
/// card, so it is dropped. Every title takes the chart's `kind` and its place
/// in the chart as rank.
fn parse_justwatch_chart(body: &Value, kind: Kind) -> Vec<ExtItem> {
    let rows = body
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    parse_mdblist_items(rows, None, None)
        .into_iter()
        .filter(|i| {
            i.tmdb
                .is_some()
                || i.imdb
                    .is_some()
        })
        .enumerate()
        .map(|(n, mut item)| {
            item.kind = kind;
            item.rank = Some(n as i64 + 1);
            item
        })
        .collect()
}

/// Merges the results of several TMDB reads into one chart by popularity
/// (stable, so equal popularity keeps read order), ranked from 1. Each read
/// is `(results, what they hold when they do not say)`.
fn merge_tmdb_charts(reads: &[(Vec<Value>, Kind)]) -> Vec<ExtItem> {
    let mut all: Vec<(&Value, Kind)> = reads
        .iter()
        .flat_map(|(results, kind)| {
            results
                .iter()
                .map(move |r| (r, *kind))
        })
        .collect();
    if reads.len() > 1 {
        all.sort_by(|a, b| {
            let pop = |v: &Value| {
                v.get("popularity")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
            };
            pop(b.0).total_cmp(&pop(a.0))
        });
    }
    all.into_iter()
        .enumerate()
        .flat_map(|(n, (raw, kind))| {
            parse_tmdb_results(std::slice::from_ref(raw), kind)
                .into_iter()
                .map(move |mut item| {
                    item.rank = Some(n as i64 + 1);
                    item
                })
        })
        .collect()
}

/// Orders by rank (unranked last), keeps `max`.
fn rank_and_truncate(mut items: Vec<ExtItem>, max: usize) -> Vec<ExtItem> {
    items.sort_by_key(|i| {
        i.rank
            .unwrap_or(i64::MAX)
    });
    items.truncate(max);
    items
}

/// A plain BCP 47 tag turned into the `lang` / `lang-REGION` form MDBList and
/// TMDB take, or `None` when it is not a plain tag (so a made-up value cannot
/// open new cache entries).
fn normalize_language(raw: Option<&str>) -> Option<String> {
    static TAG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([A-Za-z]{2,3})(?:-([A-Za-z]{4}))?(?:-([A-Za-z]{2}|[0-9]{3}))?$")
            .expect("valid regex")
    });
    let tag = raw?
        .trim()
        .replace('_', "-");
    let caps = TAG.captures(&tag)?;
    let lang = caps[1].to_ascii_lowercase();
    let script = caps
        .get(2)
        .map(|m| m.as_str());
    let mut region = caps
        .get(3)
        .map(|m| {
            m.as_str()
                .to_ascii_uppercase()
        })
        .unwrap_or_default();
    // TMDB has no numeric regions; its Latin American Spanish is es-MX.
    if region.len() == 3 {
        region = if lang == "es" && region == "419" {
            "MX".into()
        } else {
            String::new()
        };
    }
    // TMDB tells the Chinese scripts apart by region alone.
    if region.is_empty()
        && lang == "zh"
        && let Some(script) = script
    {
        region = if script.eq_ignore_ascii_case("Hant") {
            "TW".into()
        } else {
            "CN".into()
        };
    }
    Some(if region.is_empty() {
        lang
    } else {
        format!("{lang}-{region}")
    })
}

/// Fingerprint of a key for cache scoping; never the key itself.
fn fingerprint(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    h.finish()
}

// ---------------------------------------------------------------------------
// Library matching
// ---------------------------------------------------------------------------

fn ids_match(item: &ExtItem, media: &db::Media) -> bool {
    if media.kind
        != item
            .kind
            .media_kind()
    {
        return false;
    }
    let ids = &media.external_ids;
    if let (Some(a), Some(b)) = (item.tmdb, ids.tmdb)
        && a == b
    {
        return true;
    }
    if let (Some(a), Some(b)) = (
        item.imdb
            .as_deref(),
        ids.imdb
            .as_ref(),
    ) && a.eq_ignore_ascii_case(b.as_ref())
    {
        return true;
    }
    item.kind == Kind::Show
        && matches!((item.tvdb, ids.tvdb), (Some(a), Some(b)) if a == b)
}

/// For each item, the library title the caller owns and may see (`None` when
/// they do not own it or their policy hides it).
async fn match_library(
    state: &AppState,
    user: &db::User,
    items: &[ExtItem],
) -> Result<Vec<Option<db::Media>>, String> {
    let mut out: Vec<Option<db::Media>> = vec![None; items.len()];
    for (chunk_no, chunk) in items
        .chunks(MATCH_CHUNK)
        .enumerate()
    {
        let mut ids = AnyProviderIds::default();
        for item in chunk {
            ids.tmdb
                .extend(item.tmdb);
            ids.imdb
                .extend(
                    item.imdb
                        .clone(),
                );
            if item.kind == Kind::Show {
                ids.tvdb
                    .extend(item.tvdb);
            }
        }
        if ids.is_empty() {
            continue;
        }
        let mut filter = db::MediaFilter {
            kind: Some(vec![db::MediaKind::Movie, db::MediaKind::Series]),
            any_provider_ids: Some(ids),
            user_id: Some(user.id),
            ..Default::default()
        };
        apply_user_policy(&mut filter, user);
        let found = db::Media::get_by_filter(
            &state
                .ctx
                .db,
            &filter,
        )
        .await
        .map_err(|e| format!("{e:?}"))?
        .records;
        for (i, item) in chunk
            .iter()
            .enumerate()
        {
            out[chunk_no * MATCH_CHUNK + i] = found
                .iter()
                .find(|m| ids_match(item, m))
                .cloned();
        }
    }
    Ok(out)
}

/// Items in list order paired with the library title they matched; unowned
/// and hidden titles are dropped, and a title listed twice appears once.
fn owned<'a>(
    items: &'a [ExtItem],
    matches: Vec<Option<db::Media>>,
) -> Vec<(&'a ExtItem, db::Media)> {
    let mut seen = std::collections::HashSet::new();
    items
        .iter()
        .zip(matches)
        .filter_map(|(item, m)| m.map(|m| (item, m)))
        .filter(|(_, m)| seen.insert(m.id))
        .collect()
}

// ---------------------------------------------------------------------------
// Upstream access
// ---------------------------------------------------------------------------

/// Resolves the MDBList key for a user: their own synced `mdblistApiKey`, then
/// the server-wide one. `Ok(None)` when neither is set.
async fn mdblist_key(
    state: &AppState,
    user: Uuid,
    profile: &str,
) -> Result<Option<String>, Response> {
    let own = resolved_profile(state, user, profile)
        .await
        .map_err(internal_error)?
        .get("mdblistApiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string);
    if own.is_some() {
        return Ok(own);
    }
    Ok(super::moonfin_server_settings::effective(state)
        .await
        .mdblist_key()
        .map(str::to_string))
}

/// One authenticated MDBList GET, with 429 gating shared with the ratings
/// proxy. `Err` carries a user-facing message that never contains the key.
async fn mdblist_get(
    state: &AppState,
    api_key: &str,
    segments: &[&str],
    query: &[(&str, &str)],
) -> Result<Value, String> {
    let svc = &state
        .ctx
        .mdblist;
    if svc.is_rate_limited(api_key) {
        return Err(RATE_LIMIT_MESSAGE.into());
    }
    let mut url = reqwest::Url::parse(
        &state
            .ctx
            .config
            .mdblist_base_url,
    )
    .map_err(|_| "MDBList is not configured correctly".to_string())?;
    url.path_segments_mut()
        .map_err(|_| "MDBList is not configured correctly".to_string())?
        .pop_if_empty()
        .extend(segments);
    url.query_pairs_mut()
        .extend_pairs(query)
        .append_pair("apikey", api_key);
    let resp = svc
        .http()
        .get(url)
        .send()
        .await
        .map_err(|e| {
            // `without_url`: the URL carries the API key.
            warn!(err = %e.without_url(), "MDBList request failed");
            "Failed to fetch from MDBList".to_string()
        })?;
    let status = resp.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        svc.rate_limit(
            api_key,
            retry_after(&resp).unwrap_or(Duration::from_secs(60)),
        );
        return Err(RATE_LIMIT_MESSAGE.into());
    }
    if !status.is_success() {
        warn!(status = status.as_u16(), "MDBList returned an error status");
        return Err(format!("MDBList API returned status {}", status.as_u16()));
    }
    resp.json::<Value>()
        .await
        .map_err(|e| {
            warn!(err = %e.without_url(), "MDBList returned an unreadable body");
            "Failed to fetch from MDBList".to_string()
        })
}

/// Pages through a list's items (cursor pagination, the only continuation
/// signal MDBList guarantees). An error after the first page keeps what was
/// fetched; on the first page it fails.
async fn fetch_list_items(
    state: &AppState,
    api_key: &str,
    segments: &[&str],
    language: Option<&str>,
    max: usize,
    only: Option<Kind>,
) -> Result<Vec<ExtItem>, String> {
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    for page_no in 0..MAX_PAGES {
        let mut query = vec![("limit", PAGE_SIZE), ("append_to_response", "poster")];
        if let Some(lang) = language {
            query.push(("lang", lang));
        }
        if let Some(c) = cursor.as_deref() {
            query.push(("cursor", c));
        }
        let page = match mdblist_get(state, api_key, segments, &query).await {
            Ok(p) => p,
            Err(e) if page_no == 0 => return Err(e),
            Err(_) => break,
        };
        let (count, found) = parse_mdblist_page(&page, only);
        items.extend(found);
        cursor = page
            .pointer("/pagination/next_cursor")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_string);
        if cursor.is_none() || count == 0 || items.len() >= max {
            break;
        }
    }
    Ok(rank_and_truncate(items, max))
}

/// Cache, then `fetch`, with one in-flight fetch per key. `keep` decides
/// whether a fresh answer is worth caching.
async fn cached<T, E, F>(
    key: String,
    ttl: Duration,
    refresh: bool,
    keep: impl Fn(&T) -> bool,
    fetch: F,
) -> Result<Arc<T>, E>
where
    T: Send + Sync + 'static,
    F: std::future::Future<Output = Result<T, E>>,
{
    if !refresh && let Some(hit) = CACHE.get::<T>(key.clone()) {
        return Ok(hit);
    }
    let lock = IN_FLIGHT
        .entry(key.clone())
        .or_default()
        .clone();
    let result = {
        let _guard = lock
            .lock()
            .await;
        // A concurrent request may have filled it while we waited.
        if !refresh && let Some(hit) = CACHE.get::<T>(key.clone()) {
            Ok(hit)
        } else {
            fetch
                .await
                .map(|value| {
                    let value = Arc::new(value);
                    if keep(&value) {
                        CACHE.save_arc_with_weight(key.clone(), value.clone(), 1, ttl);
                    }
                    value
                })
        }
    };
    drop(lock);
    IN_FLIGHT.remove_if(&key, |_, l| Arc::strong_count(l) == 1);
    result
}

// ---------------------------------------------------------------------------
// MDBList lists
// ---------------------------------------------------------------------------

fn parse_catalog(body: &Value) -> Vec<CatalogEntry> {
    body.as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|raw| {
            let slug = non_blank(raw.get("slug"))?;
            Some(CatalogEntry {
                name: non_blank(raw.get("name")).unwrap_or_else(|| slug.clone()),
                mediatype: non_blank(raw.get("mediatype")),
                count: lenient_i64(raw.get("items")).unwrap_or(0),
                slug,
            })
        })
        .collect()
}

#[get("/moonfin/mdblist/lists")]
pub async fn moonfin_mdblist_lists(
    State(state): State<AppState>,
    session: AuthSession,
) -> Response {
    let empty = || CatalogBody { lists: Vec::new() };
    let key = match mdblist_key(
        &state,
        session
            .user
            .id,
        "global",
    )
    .await
    {
        Ok(Some(key)) => key,
        Ok(None) => return failed_json(LISTS_NOT_CACHED, empty()),
        Err(r) => return r,
    };
    let base = state
        .ctx
        .config
        .mdblist_base_url
        .clone();
    let catalog = cached(
        format!("mdblist:catalog:{base}"),
        LISTS_TTL,
        false,
        |c: &Vec<CatalogEntry>| !c.is_empty(),
        async {
            let body = mdblist_get(&state, &key, &["lists", "official"], &[]).await?;
            Ok::<_, String>(parse_catalog(&body))
        },
    )
    .await;
    match catalog {
        Ok(lists) => ok_json(CatalogBody {
            lists: lists
                .as_ref()
                .clone(),
        }),
        Err(e) => failed_json(e, empty()),
    }
}

#[derive(Deserialize)]
pub struct ListItemsQuery {
    #[serde(alias = "Mediatype", alias = "mediaType", alias = "MediaType")]
    mediatype: Option<String>,
}

#[get("/moonfin/mdblist/lists/{slug}/items")]
pub async fn moonfin_mdblist_list_items(
    State(state): State<AppState>,
    session: AuthSession,
    Path(slug): Path<String>,
    Query(q): Query<ListItemsQuery>,
) -> Response {
    let slug = slug
        .trim()
        .to_string();
    if slug.is_empty() {
        return bad_request("Missing required path parameter: slug");
    }
    let only = match q
        .mediatype
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        None => None,
        Some(m) => match m
            .to_ascii_lowercase()
            .as_str()
        {
            "movie" => Some(Kind::Movie),
            "show" => Some(Kind::Show),
            _ => return bad_request("Invalid mediatype. Expected: movie or show"),
        },
    };
    let failed = |e: &str| {
        failed_json(
            e,
            ListItemsBody {
                slug: slug.clone(),
                items: Vec::new(),
            },
        )
    };
    let key = match mdblist_key(
        &state,
        session
            .user
            .id,
        "global",
    )
    .await
    {
        Ok(Some(key)) => key,
        Ok(None) => return failed(LIST_NOT_CACHED),
        Err(r) => return r,
    };
    let base = state
        .ctx
        .config
        .mdblist_base_url
        .clone();
    let items = cached(
        format!("mdblist:official:{base}:{slug}"),
        LISTS_TTL,
        false,
        |i: &Vec<ExtItem>| !i.is_empty(),
        fetch_list_items(
            &state,
            &key,
            &["lists", "official", &slug, "items"],
            None,
            OFFICIAL_MAX_ITEMS,
            None,
        ),
    )
    .await;
    let items = match items {
        Ok(items) => items,
        Err(e) => return failed(&e),
    };
    let wanted: Vec<ExtItem> = items
        .iter()
        .filter(|i| only.is_none_or(|o| o == i.kind))
        .cloned()
        .collect();
    let matches = match match_library(&state, &session.user, &wanted).await {
        Ok(m) => m,
        Err(e) => return internal_error(e),
    };
    let out = owned(&wanted, matches)
        .into_iter()
        .map(|(item, media)| ListItemOut {
            id: item.tmdb,
            name: item
                .title
                .clone(),
            kind: item
                .kind
                .mdblist(),
            production_year: item.year,
            rank: item.rank,
            poster: item
                .poster
                .clone(),
            provider_ids: ProviderIdsOut::of(item),
            remux: RemuxExt::of(&media),
        })
        .collect();
    ok_json(ListItemsBody {
        slug: slug.clone(),
        items: out,
    })
}

// ---------------------------------------------------------------------------
// Watching now
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct WatchingQuery {
    #[serde(alias = "Profile")]
    profile: Option<String>,
}

/// Moonbase's `MdbListWatchingNowResponse`: snake_case, no `success` field.
#[derive(Serialize, Default)]
struct WatchingNowOut {
    built_at: Option<String>,
    mode: Option<String>,
    users: i64,
    movies: i64,
    shows: i64,
    items: Vec<WatchingItemOut>,
    error: Option<String>,
}

#[derive(Serialize)]
struct WatchingItemOut {
    public_id: Option<String>,
    tmdb_id: Option<i64>,
    imdb_id: Option<String>,
    media_type: String,
    title: String,
    year: Option<i64>,
    backdrop: Option<String>,
    logo: Option<String>,
    watchers: i64,
    remux: RemuxExt,
}

fn watching_error(error: impl Into<String>) -> Response {
    Json(WatchingNowOut {
        error: Some(error.into()),
        ..Default::default()
    })
    .into_response()
}

/// The upstream titles as matchable items, index-aligned with the raw array.
fn parse_watching_items(body: &Value) -> Vec<(ExtItem, &Value)> {
    body.get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|raw| {
            let kind = non_blank(raw.get("media_type"))
                .and_then(|m| Kind::parse(&m))
                .unwrap_or(Kind::Movie);
            (
                ExtItem {
                    tmdb: lenient_i64(raw.get("tmdb_id")),
                    imdb: non_blank(raw.get("imdb_id")),
                    tvdb: None,
                    title: non_blank(raw.get("title")).unwrap_or_default(),
                    kind,
                    year: lenient_i64(raw.get("year")),
                    rank: None,
                    poster: None,
                    backdrop: None,
                },
                raw,
            )
        })
        .collect()
}

#[get("/moonfin/mdblist/watchingnow")]
pub async fn moonfin_mdblist_watching_now(
    State(state): State<AppState>,
    session: AuthSession,
    Query(q): Query<WatchingQuery>,
) -> Response {
    let user = session
        .user
        .id;
    let profile = normalize_profile(
        q.profile
            .as_deref(),
    );
    // Only an explicit `false` turns the row off.
    match resolved_profile(&state, user, profile).await {
        Ok(p) if p.get("mdblistWatchingNowEnabled") == Some(&Value::Bool(false)) => {
            return watching_error(WATCHING_DISABLED);
        }
        Ok(_) => {}
        Err(e) => return internal_error(e),
    }
    let key = match mdblist_key(&state, user, profile).await {
        Ok(Some(key)) => key,
        Ok(None) => return watching_error(NO_KEY_MESSAGE),
        Err(r) => return r,
    };
    let base = state
        .ctx
        .config
        .mdblist_base_url
        .clone();
    let upstream = cached(
        format!("mdblist:watching:{base}"),
        WATCHING_TTL,
        false,
        |v: &Value| {
            v.get("items")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        },
        mdblist_get(&state, &key, &["watching", "now"], &[]),
    )
    .await;
    let body = match upstream {
        Ok(b) => b,
        Err(e) => return watching_error(e),
    };
    let parsed = parse_watching_items(&body);
    let ext: Vec<ExtItem> = parsed
        .iter()
        .map(|(e, _)| e.clone())
        .collect();
    let matches = match match_library(&state, &session.user, &ext).await {
        Ok(m) => m,
        Err(e) => return internal_error(e),
    };
    let items = parsed
        .iter()
        .zip(matches)
        .filter_map(|((item, raw), m)| m.map(|m| (item, *raw, m)))
        .map(|(item, raw, media)| WatchingItemOut {
            public_id: non_blank(raw.get("public_id")),
            tmdb_id: item.tmdb,
            imdb_id: item
                .imdb
                .clone(),
            media_type: non_blank(raw.get("media_type")).unwrap_or_else(|| {
                item.kind
                    .mdblist()
                    .into()
            }),
            title: item
                .title
                .clone(),
            year: item.year,
            backdrop: non_blank(raw.get("backdrop")),
            logo: non_blank(raw.get("logo")),
            watchers: lenient_i64(raw.get("watchers")).unwrap_or(0),
            remux: RemuxExt::of(&media),
        })
        .collect();
    Json(WatchingNowOut {
        built_at: non_blank(body.get("built_at")),
        mode: non_blank(body.get("mode")),
        users: lenient_i64(body.get("users")).unwrap_or(0),
        movies: lenient_i64(body.get("movies")).unwrap_or(0),
        shows: lenient_i64(body.get("shows")).unwrap_or(0),
        items,
        error: None,
    })
    .into_response()
}

// ---------------------------------------------------------------------------
// Custom rows
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct CustomRowQuery {
    #[serde(alias = "Source")]
    source: Option<String>,
    #[serde(rename = "type", alias = "Type")]
    kind: Option<String>,
    #[serde(alias = "Params")]
    params: Option<String>,
    #[serde(alias = "Refresh")]
    refresh: Option<String>,
    #[serde(alias = "Language")]
    language: Option<String>,
}

/// Why a row could not be resolved.
enum RowError {
    /// The request itself is wrong (`400`).
    Unsupported(String),
    /// Anything else the client reads as an empty row (`200 success:false`).
    Failed(String),
}

impl From<String> for RowError {
    fn from(message: String) -> Self {
        RowError::Failed(message)
    }
}

/// Splits a TMDB chart path such as `discover/movie?with_genres=28` into
/// path segments and query pairs. Dot segments are refused.
fn split_chart_path(path: &str) -> Option<(Vec<String>, Vec<(String, String)>)> {
    let (path, query) = path
        .split_once('?')
        .unwrap_or((path, ""));
    let segments: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if segments.is_empty()
        || segments
            .iter()
            .any(|s| s == "." || s == "..")
    {
        return None;
    }
    let pairs = serde_urlencoded::from_str(query).ok()?;
    Some((segments, pairs))
}

async fn tmdb_key(state: &AppState, user: Uuid) -> Result<String, RowError> {
    moonfin_tmdb_proxy::key_for(state, user)
        .await
        .ok_or_else(|| RowError::Failed(TMDB_ROW_NO_KEY.into()))
}

async fn tmdb_get(
    state: &AppState,
    key: &str,
    segments: &[&str],
    language: Option<&str>,
    extra: &[(String, String)],
) -> Result<Value, RowError> {
    let mut query: Vec<(&str, &str)> = extra
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    if let Some(lang) = language {
        query.push(("language", lang));
    }
    moonfin_tmdb_proxy::get_json(
        &state
            .ctx
            .config,
        key,
        segments,
        &query,
    )
    .await
    .map_err(|f| RowError::Failed(f.message()))
}

/// The unmatched titles of a custom row.
async fn resolve_row(
    state: &AppState,
    user: Uuid,
    source: &str,
    kind: &str,
    params: &HashMap<String, String>,
    language: Option<&str>,
    refresh: bool,
) -> Result<Arc<Vec<ExtItem>>, RowError> {
    let param = |name: &str| {
        params
            .get(name)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    };
    let mut sorted: Vec<_> = params
        .iter()
        .collect();
    sorted.sort();
    let config = &state
        .ctx
        .config;
    let shape = format!(
        "{source}:{kind}:{sorted:?}:{}:{}:{}",
        language.unwrap_or_default(),
        config.mdblist_base_url,
        config.tmdb_base_url
    );
    let keep = |i: &Vec<ExtItem>| !i.is_empty();
    match source {
        "mdblist" => {
            let key = mdblist_key(state, user, "global")
                .await
                .map_err(|_| RowError::Failed("Internal error".into()))?
                .ok_or_else(|| RowError::Failed(MDBLIST_ROW_NO_KEY.into()))?;
            let (Some(username), Some(listname)) =
                (param("username"), param("listname"))
            else {
                return Err(RowError::Failed(
                    "MDBList requires both username and listname parameters.".into(),
                ));
            };
            let only = param("mediatype").and_then(|m| {
                match m
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "movie" => Some(Kind::Movie),
                    "show" => Some(Kind::Show),
                    _ => None,
                }
            });
            // Private lists are only visible to the key that owns them.
            let cache_key = format!("row:{shape}:{}", fingerprint(&key));
            cached(cache_key, ROWS_TTL, refresh, keep, async {
                let items = fetch_list_items(
                    state,
                    &key,
                    &["lists", username, listname, "items"],
                    language,
                    ROW_MAX_ITEMS,
                    only,
                )
                .await?;
                Ok(items
                    .into_iter()
                    .enumerate()
                    .map(|(i, mut item)| {
                        item.rank = Some(i as i64 + 1);
                        item
                    })
                    .collect())
            })
            .await
            .map_err(RowError::Failed)
        }
        "tmdb" => {
            let key = tmdb_key(state, user).await?;
            let Some(id) = param("id") else {
                return Err(RowError::Failed("TMDB requires id parameter.".into()));
            };
            let cache_key = format!("row:{shape}:{}", fingerprint(&key));
            cached(cache_key, ROWS_TTL, refresh, keep, async {
                if kind == "movie_collection" {
                    let body =
                        tmdb_get(state, &key, &["collection", id], language, &[])
                            .await?;
                    let parts = body
                        .get("parts")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    Ok::<_, RowError>(parse_tmdb_results(parts, Kind::Movie))
                } else {
                    let body =
                        tmdb_get(state, &key, &["list", id], language, &[]).await?;
                    let items = body
                        .get("items")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    Ok(parse_tmdb_results(items, Kind::Movie))
                }
            })
            .await
        }
        "tmdb_chart" => {
            let key = tmdb_key(state, user).await?;
            let Some((segments, extra)) = split_chart_path(kind) else {
                return Err(RowError::Failed(format!("Invalid TMDB chart: {kind}")));
            };
            let cache_key = format!("row:{shape}:{}", fingerprint(&key));
            cached(cache_key, ROWS_TTL, refresh, keep, async {
                let segs: Vec<&str> = segments
                    .iter()
                    .map(String::as_str)
                    .collect();
                let body = tmdb_get(state, &key, &segs, language, &extra).await?;
                let results = body
                    .get("results")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                Ok::<_, RowError>(parse_tmdb_results(results, chart_kind(kind)))
            })
            .await
        }
        "tmdb_discover" => {
            let region = param("region");
            let Some(paths) =
                moonfin_charts::paths(kind, region, chrono::Utc::now().date_naive())
            else {
                return Err(RowError::Unsupported(format!(
                    "Unsupported TMDB discover chart: {kind}"
                )));
            };
            let key = tmdb_key(state, user).await?;
            let cache_key = format!(
                "row:tmdb_discover:{kind}:{}:{}:{}:{}",
                moonfin_charts::region(region),
                language.unwrap_or_default(),
                config.tmdb_base_url,
                fingerprint(&key)
            );
            cached(cache_key, ROWS_TTL, refresh, keep, async {
                let mut reads = Vec::with_capacity(paths.len());
                for path in &paths {
                    let Some((segments, extra)) = split_chart_path(path) else {
                        return Err(RowError::Failed(format!(
                            "Invalid TMDB chart: {path}"
                        )));
                    };
                    let segs: Vec<&str> = segments
                        .iter()
                        .map(String::as_str)
                        .collect();
                    let body = tmdb_get(state, &key, &segs, language, &extra).await?;
                    let results = body
                        .get("results")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    reads.push((results, chart_kind(path)));
                }
                Ok::<_, RowError>(merge_tmdb_charts(&reads))
            })
            .await
        }
        "justwatch" => {
            let Some(chart) =
                Kind::parse(kind).filter(|_| matches!(kind, "movie" | "show"))
            else {
                return Err(RowError::Unsupported(format!(
                    "Unsupported JustWatch chart: {kind}"
                )));
            };
            let key = mdblist_key(state, user, "global")
                .await
                .map_err(|_| RowError::Failed("Internal error".into()))?
                .ok_or_else(|| RowError::Failed(MDBLIST_ROW_NO_KEY.into()))?;
            let country = moonfin_charts::justwatch_country(param("region"));
            let cache_key = format!(
                "row:justwatch:{kind}:{country}:{}:{}",
                config.mdblist_base_url,
                fingerprint(&key)
            );
            cached(cache_key, ROWS_TTL, refresh, keep, async {
                let body = mdblist_get(
                    state,
                    &key,
                    &["justwatch", "streaming-charts", chart.mdblist()],
                    &[("country", country), ("period", "daily"), ("x", "20")],
                )
                .await?;
                Ok(parse_justwatch_chart(&body, chart))
            })
            .await
            .map_err(RowError::Failed)
        }
        "letterboxd" | "imdb" => Err(RowError::Failed(format!(
            "Custom row source '{source}' is not supported by this server."
        ))),
        other => Err(RowError::Unsupported(format!(
            "Unsupported custom row source: {other}"
        ))),
    }
}

#[get("/moonfin/customrows/items")]
pub async fn moonfin_custom_rows_items(
    State(state): State<AppState>,
    session: AuthSession,
    Query(q): Query<CustomRowQuery>,
) -> Response {
    let blank = |v: &Option<String>| {
        v.as_deref()
            .is_none_or(|s| {
                s.trim()
                    .is_empty()
            })
    };
    if blank(&q.source) || blank(&q.kind) || blank(&q.params) {
        return bad_request("Missing required parameters: source, type, params");
    }
    let source = q
        .source
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let kind = q
        .kind
        .unwrap_or_default()
        .trim()
        .to_string();
    let Ok(mut params) = serde_json::from_str::<HashMap<String, String>>(
        &q.params
            .unwrap_or_default(),
    ) else {
        return bad_request("params must be a JSON object of string values");
    };
    let mut refresh = q
        .refresh
        .as_deref()
        .is_some_and(|r| {
            r.trim()
                .eq_ignore_ascii_case("true")
        });
    // Older clients force a refresh with a `_nocache` timestamp in params.
    // Treat that as refresh and drop underscore-prefixed keys so one list
    // always maps to one cache entry.
    if params
        .keys()
        .any(|k| k.starts_with('_'))
    {
        refresh = true;
        params.retain(|k, _| !k.starts_with('_'));
    }
    let language = normalize_language(
        q.language
            .as_deref(),
    );
    // Type names are case-insensitive for MDBList/TMDB chart paths only in
    // that Moonbase lowercases them; TMDB paths are lowercase anyway.
    let kind = kind.to_ascii_lowercase();

    let items = match resolve_row(
        &state,
        session
            .user
            .id,
        &source,
        &kind,
        &params,
        language.as_deref(),
        refresh,
    )
    .await
    {
        Ok(items) => items,
        Err(RowError::Unsupported(m)) => return bad_request(&m),
        Err(RowError::Failed(m)) => {
            return failed_json(m, ItemsBody::<RowItemOut> { items: Vec::new() });
        }
    };
    let matches = match match_library(&state, &session.user, &items).await {
        Ok(m) => m,
        Err(e) => return internal_error(e),
    };
    let out = owned(&items, matches)
        .into_iter()
        .map(|(item, media)| RowItemOut {
            id: item.tmdb,
            name: item
                .title
                .clone(),
            kind: item
                .kind
                .row(),
            production_year: item.year,
            rank: item.rank,
            provider_ids: ProviderIdsOut::of(item),
            user_rating: None,
            rating: media.rating_audience,
            official_rating: media
                .certification
                .clone(),
            poster_url: item
                .poster
                .clone(),
            backdrop_url: item
                .backdrop
                .clone(),
            overview: media
                .description
                .clone()
                .map(String::from),
            genres: None,
            run_time_ticks: media
                .runtime
                .map(|s| s * TICKS_PER_SECOND),
            remux: RemuxExt::of(&media),
        })
        .collect();
    ok_json(ItemsBody { items: out })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Secret, api::moonfin_test_support::Harness};
    use httpmock::prelude::*;
    use serde_json::json;

    /// Fake keys; never real credentials.
    const KEY: &str = "fake-mdblist-key";
    const TMDB_KEY: &str = "fake-tmdb-key";

    async fn harness(mdblist: &MockServer, tmdb: &MockServer) -> Harness {
        let (m, t) = (mdblist.base_url(), tmdb.base_url());
        Harness::new_with(move |c| {
            c.mdblist_api_key = Some(Secret::new(KEY));
            c.mdblist_base_url = m;
            c.tmdb_api_key = Some(Secret::new(TMDB_KEY));
            c.tmdb_base_url = t;
        })
        .await
    }

    async fn seed(
        h: &Harness,
        kind: db::MediaKind,
        title: &str,
        tmdb: i64,
        imdb: Option<&str>,
        age: Option<i32>,
    ) -> String {
        let external_ids = db::ExternalIds {
            tmdb: Some(tmdb),
            imdb: imdb.and_then(|i| db::NonEmptyString::try_new(i.to_string()).ok()),
            ..Default::default()
        };
        let mut media = db::Media {
            id: Uuid::from(&db::MediaIdRaw {
                kind: kind.clone(),
                external_ids: external_ids.clone(),
                season: None,
                episode: None,
            }),
            title: title.into(),
            kind,
            external_ids,
            certification_age: age,
            certification: age.map(|a| format!("age-{a}")),
            description: crate::db::NonEmptyString::try_new(format!("about {title}"))
                .ok(),
            runtime: Some(60),
            ..Default::default()
        };
        media
            .save(
                &h.ctx
                    .db,
            )
            .await
            .unwrap();
        media
            .id
            .simple()
            .to_string()
    }

    /// A second user whose policy caps the parental rating.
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

    fn names(body: &Value, field: &str) -> Vec<String> {
        body[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                i["name"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    fn official_page() -> Value {
        json!({
            "movies": [
                { "id": 910001, "rank": 1, "title": "Owned Movie", "imdb_id": "tt9100001",
                  "mediatype": "movie", "release_year": 2001,
                  "poster": "https://image.tmdb.org/t/p/w200/own.jpg",
                  "ids": { "imdb": "tt9100001", "tmdb": 910001 } },
                { "id": 910002, "rank": 2, "title": "Not Owned", "mediatype": "movie",
                  "ids": { "imdb": "tt9100002", "tmdb": 910002 } },
                { "id": 910003, "rank": 4, "title": "Adult Movie", "mediatype": "movie",
                  "ids": { "imdb": "tt9100003", "tmdb": 910003 } }
            ],
            "shows": [
                { "id": 910004, "rank": 3, "title": "Owned Show by Imdb", "mediatype": "show",
                  "ids": { "imdb": "tt9100004", "tmdb": 1 } }
            ],
            "pagination": { "next_cursor": null }
        })
    }

    async fn seed_library(h: &Harness) -> (String, String, String) {
        let movie = seed(
            h,
            db::MediaKind::Movie,
            "Owned Movie",
            910001,
            None,
            Some(7),
        )
        .await;
        // Same TMDB id as a movie elsewhere, matched here through its IMDb id.
        let show = seed(
            h,
            db::MediaKind::Series,
            "Owned Show",
            777004,
            Some("tt9100004"),
            Some(7),
        )
        .await;
        let adult = seed(
            h,
            db::MediaKind::Movie,
            "Adult Movie",
            910003,
            None,
            Some(18),
        )
        .await;
        (movie, show, adult)
    }

    #[tokio::test]
    async fn without_a_key_every_route_answers_200_never_404() {
        let h = Harness::new().await;
        for path in [
            "/Moonfin/MdbList/Lists",
            "/Moonfin/MdbList/Lists/top/Items",
            "/Moonfin/MdbList/WatchingNow",
            "/Moonfin/CustomRows/Items?source=mdblist&type=list&params=%7B%22username%22%3A%22a%22%2C%22listname%22%3A%22b%22%7D",
        ] {
            let resp = h
                .get(&h.token, path)
                .await;
            resp.assert_status_ok();
            let body = resp.json::<Value>();
            assert!(
                body["error"]
                    .as_str()
                    .is_some_and(|e| !e.is_empty()),
                "{path}: {body}"
            );
            assert_ne!(body["success"], true, "{path}");
        }
        let lists = h
            .get(&h.token, "/Moonfin/MdbList/Lists")
            .await
            .json::<Value>();
        assert_eq!(lists["success"], false);
        assert_eq!(lists["error"], LISTS_NOT_CACHED);
        assert_eq!(lists["lists"], json!([]));
        let watching = h
            .get(&h.token, "/Moonfin/MdbList/WatchingNow")
            .await
            .json::<Value>();
        assert_eq!(watching["error"], NO_KEY_MESSAGE);
        assert_eq!(watching["items"], json!([]));
        let row = h
            .get(
                &h.token,
                "/Moonfin/CustomRows/Items?source=mdblist&type=list&params=%7B%22username%22%3A%22a%22%2C%22listname%22%3A%22b%22%7D",
            )
            .await
            .json::<Value>();
        assert_eq!(row["error"], MDBLIST_ROW_NO_KEY);
    }

    #[tokio::test]
    async fn routes_require_authentication() {
        let h = Harness::new().await;
        for path in [
            "/Moonfin/MdbList/Lists",
            "/Moonfin/MdbList/Lists/top/Items",
            "/Moonfin/MdbList/WatchingNow",
            "/Moonfin/CustomRows/Items?source=a&type=b&params=%7B%7D",
        ] {
            h.server
                .get(path)
                .await
                .assert_status(StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn catalog_is_mapped_and_cached() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let mock = mdb.mock(|when, then| {
            when.method(GET)
                .path("/lists/official")
                .query_param("apikey", KEY);
            then.status(200).json_body(json!([
                { "slug": "top-250", "name": "Top 250", "mediatype": "movie", "items": 250 },
                { "slug": "mixed", "mediatype": "", "items": "12" },
                { "name": "no slug" }
            ]));
        });
        let h = harness(&mdb, &tmdb).await;
        for _ in 0..2 {
            let body = h
                .get(&h.token, "/Moonfin/MdbList/Lists")
                .await
                .json::<Value>();
            assert_eq!(body["success"], true);
            assert_eq!(body["error"], Value::Null);
            assert_eq!(
                body["lists"],
                json!([
                    { "slug": "top-250", "name": "Top 250", "mediatype": "movie", "count": 250 },
                    { "slug": "mixed", "name": "mixed", "mediatype": null, "count": 12 }
                ])
            );
        }
        mock.assert_hits(1);
    }

    #[tokio::test]
    async fn list_items_are_only_what_the_user_owns_and_may_see() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let mock = mdb.mock(|when, then| {
            when.method(GET)
                .path("/lists/official/top/items")
                .query_param("apikey", KEY)
                .query_param("append_to_response", "poster");
            then.status(200)
                .json_body(official_page());
        });
        let h = harness(&mdb, &tmdb).await;
        let (movie, show, adult) = seed_library(&h).await;

        let body = h
            .get(&h.token, "/Moonfin/MdbList/Lists/top/Items")
            .await
            .json::<Value>();
        assert_eq!(body["success"], true);
        assert_eq!(body["slug"], "top");
        // List order, unowned title dropped.
        assert_eq!(
            names(&body, "items"),
            vec!["Owned Movie", "Owned Show by Imdb", "Adult Movie"]
        );
        let first = &body["items"][0];
        assert_eq!(first["id"], 910001);
        assert_eq!(first["type"], "movie");
        assert_eq!(first["productionYear"], 2001);
        assert_eq!(first["rank"], 1);
        assert_eq!(first["poster"], "/own.jpg");
        assert_eq!(first["providerIds"]["Imdb"], "tt9100001");
        assert_eq!(first["providerIds"]["Tmdb"], "910001");
        assert_eq!(first["remux"]["itemId"], movie);
        assert_eq!(body["items"][1]["type"], "show");
        assert_eq!(body["items"][1]["remux"]["itemId"], show);
        assert_eq!(body["items"][2]["remux"]["itemId"], adult);

        // mediatype narrows; a bad one is a 400.
        let shows = h
            .get(&h.token, "/Moonfin/MdbList/Lists/top/Items?mediatype=show")
            .await
            .json::<Value>();
        assert_eq!(names(&shows, "items"), vec!["Owned Show by Imdb"]);
        h.get(&h.token, "/Moonfin/MdbList/Lists/top/Items?mediatype=anime")
            .await
            .assert_status(StatusCode::BAD_REQUEST);

        // A user whose policy caps the rating never sees the 18+ title.
        let kid = restricted_user(&h, 12).await;
        let body = h
            .get(&kid, "/Moonfin/MdbList/Lists/top/Items")
            .await
            .json::<Value>();
        assert_eq!(
            names(&body, "items"),
            vec!["Owned Movie", "Owned Show by Imdb"]
        );

        // One upstream fetch served all of it.
        mock.assert_hits(1);
    }

    #[tokio::test]
    async fn list_failure_is_a_200_with_the_reason() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        mdb.mock(|when, then| {
            when.method(GET)
                .path("/lists/official/broken/items");
            then.status(500);
        });
        let h = harness(&mdb, &tmdb).await;
        let resp = h
            .get(&h.token, "/Moonfin/MdbList/Lists/broken/Items")
            .await;
        resp.assert_status_ok();
        let body = resp.json::<Value>();
        assert_eq!(body["success"], false);
        assert_eq!(body["error"], "MDBList API returned status 500");
        assert_eq!(body["items"], json!([]));
    }

    #[tokio::test]
    async fn a_429_gates_the_key_and_answers_with_the_rate_limit_message() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let mock = mdb.mock(|when, then| {
            when.method(GET)
                .path("/lists/official");
            then.status(429)
                .header("Retry-After", "30");
        });
        let h = harness(&mdb, &tmdb).await;
        for _ in 0..2 {
            let body = h
                .get(&h.token, "/Moonfin/MdbList/Lists")
                .await
                .json::<Value>();
            assert_eq!(body["success"], false);
            assert_eq!(body["error"], RATE_LIMIT_MESSAGE);
        }
        // The second request never reached MDBList.
        mock.assert_hits(1);
    }

    fn watching_body() -> Value {
        json!({
            "built_at": "2026-11-15T10:00:00Z", "mode": "all", "users": 42,
            "movies": 30, "shows": 12,
            "items": [
                { "public_id": "a", "tmdb_id": 920001, "imdb_id": "tt9200001",
                  "media_type": "movie", "title": "Owned Now", "year": 2024,
                  "backdrop": "https://x/b.jpg", "logo": false, "watchers": 7 },
                { "public_id": "b", "tmdb_id": 920002, "media_type": "movie",
                  "title": "Not Owned Now", "watchers": 5 },
                { "public_id": "c", "tmdb_id": 920003, "media_type": "movie",
                  "title": "Adult Now", "watchers": 3 }
            ]
        })
    }

    #[tokio::test]
    async fn watching_now_keeps_only_visible_owned_titles_and_is_cached() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let mock = mdb.mock(|when, then| {
            when.method(GET)
                .path("/watching/now")
                .query_param("apikey", KEY);
            then.status(200)
                .json_body(watching_body());
        });
        let h = harness(&mdb, &tmdb).await;
        let owned =
            seed(&h, db::MediaKind::Movie, "Owned Now", 920001, None, Some(7)).await;
        seed(
            &h,
            db::MediaKind::Movie,
            "Adult Now",
            920003,
            None,
            Some(18),
        )
        .await;

        let body = h
            .get(&h.token, "/Moonfin/MdbList/WatchingNow")
            .await
            .json::<Value>();
        assert_eq!(body["error"], Value::Null);
        assert_eq!(body["users"], 42);
        assert_eq!(body["built_at"], "2026-11-15T10:00:00Z");
        let titles: Vec<_> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                i["title"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(titles, vec!["Owned Now", "Adult Now"]);
        assert_eq!(body["items"][0]["tmdb_id"], 920001);
        assert_eq!(body["items"][0]["watchers"], 7);
        assert_eq!(body["items"][0]["logo"], Value::Null);
        assert_eq!(body["items"][0]["remux"]["itemId"], owned);

        let kid = restricted_user(&h, 12).await;
        let body = h
            .get(&kid, "/Moonfin/MdbList/WatchingNow")
            .await
            .json::<Value>();
        let titles: Vec<_> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                i["title"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(titles, vec!["Owned Now"]);
        mock.assert_hits(1);
    }

    #[tokio::test]
    async fn watching_now_can_be_turned_off_in_settings() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let mock = mdb.mock(|when, then| {
            when.method(GET)
                .path("/watching/now");
            then.status(200)
                .json_body(watching_body());
        });
        let h = harness(&mdb, &tmdb).await;
        h.post(
            &h.token,
            "/Moonfin/Settings/Profile/global",
            &json!({ "profile": { "mdblistWatchingNowEnabled": false }, "clientId": "t" }),
        )
        .await
        .assert_status_ok();
        let resp = h
            .get(&h.token, "/Moonfin/MdbList/WatchingNow")
            .await;
        resp.assert_status_ok();
        let body = resp.json::<Value>();
        assert_eq!(body["error"], WATCHING_DISABLED);
        assert_eq!(body["items"], json!([]));
        mock.assert_hits(0);
    }

    fn row_uri(source: &str, kind: &str, params: Value) -> String {
        let q = serde_urlencoded::to_string([
            ("source", source),
            ("type", kind),
            ("params", &params.to_string()),
        ])
        .unwrap();
        format!("/Moonfin/CustomRows/Items?{q}")
    }

    #[tokio::test]
    async fn mdblist_row_resolves_owned_items_in_list_order() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let mock = mdb.mock(|when, then| {
            when.method(GET)
                .path("/lists/alice/favs/items")
                .query_param("apikey", KEY)
                .query_param("limit", "100")
                .query_param("append_to_response", "poster");
            then.status(200)
                .json_body(official_page());
        });
        let h = harness(&mdb, &tmdb).await;
        let (movie, show, _) = seed_library(&h).await;
        let uri = row_uri(
            "mdblist",
            "list",
            json!({ "username": "alice", "listname": "favs", "mediatype": "show" }),
        );
        let body = h
            .get(&h.token, &uri)
            .await
            .json::<Value>();
        assert_eq!(body["success"], true);
        assert_eq!(names(&body, "items"), vec!["Owned Show by Imdb"]);
        assert_eq!(body["items"][0]["type"], "Series");
        assert_eq!(body["items"][0]["remux"]["itemId"], show);
        assert_eq!(body["items"][0]["officialRating"], "age-7");
        let _ = movie;
        mock.assert_hits(1);

        // Without the type filter: both owned titles plus the adult one for
        // the admin, but not for a capped user.
        let uri = row_uri(
            "mdblist",
            "list",
            json!({ "username": "alice", "listname": "favs" }),
        );
        let body = h
            .get(&h.token, &uri)
            .await
            .json::<Value>();
        assert_eq!(
            names(&body, "items"),
            vec!["Owned Movie", "Owned Show by Imdb", "Adult Movie"]
        );
        assert_eq!(body["items"][0]["runTimeTicks"], 600_000_000i64);
        assert_eq!(body["items"][0]["overview"], "about Owned Movie");
        let kid = restricted_user(&h, 12).await;
        let body = h
            .get(&kid, &uri)
            .await
            .json::<Value>();
        assert_eq!(
            names(&body, "items"),
            vec!["Owned Movie", "Owned Show by Imdb"]
        );
        // The second shape is cached across users; `_nocache` and refresh
        // both go back upstream.
        mock.assert_hits(2);
        let nocache = row_uri(
            "mdblist",
            "list",
            json!({ "username": "alice", "listname": "favs", "_nocache": "1" }),
        );
        h.get(&h.token, &nocache)
            .await
            .assert_status_ok();
        mock.assert_hits(3);
        let refresh = format!("{uri}&refresh=true");
        h.get(&h.token, &refresh)
            .await
            .assert_status_ok();
        mock.assert_hits(4);
    }

    #[tokio::test]
    async fn mdblist_row_missing_list_params_is_a_soft_failure() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let h = harness(&mdb, &tmdb).await;
        let body = h
            .get(
                &h.token,
                &row_uri("mdblist", "list", json!({ "username": "a" })),
            )
            .await
            .json::<Value>();
        assert_eq!(body["success"], false);
        assert_eq!(
            body["error"],
            "MDBList requires both username and listname parameters."
        );
    }

    #[tokio::test]
    async fn tmdb_genre_chart_row_is_filtered_by_library_and_policy() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let mock = tmdb.mock(|when, then| {
            when.method(GET)
                .path("/discover/movie")
                .query_param("with_genres", "28")
                .query_param("api_key", TMDB_KEY)
                .query_param("language", "pt-BR");
            then.status(200).json_body(json!({ "results": [
                { "id": 930001, "title": "Action Owned", "release_date": "2020-05-01",
                  "poster_path": "/p.jpg", "backdrop_path": "/b.jpg" },
                { "id": 930002, "title": "Action Missing", "release_date": "2021-05-01" },
                { "id": 930003, "title": "Action Adult", "release_date": "2022-05-01" }
            ]}));
        });
        let h = harness(&mdb, &tmdb).await;
        let owned = seed(
            &h,
            db::MediaKind::Movie,
            "Action Owned",
            930001,
            None,
            Some(7),
        )
        .await;
        seed(
            &h,
            db::MediaKind::Movie,
            "Action Adult",
            930003,
            None,
            Some(18),
        )
        .await;
        let uri = format!(
            "{}&language=pt_BR",
            row_uri(
                "tmdb_chart",
                "discover/movie?with_genres=28",
                json!({ "k": "v" })
            )
        );
        let body = h
            .get(&h.token, &uri)
            .await
            .json::<Value>();
        assert_eq!(body["success"], true);
        assert_eq!(names(&body, "items"), vec!["Action Owned", "Action Adult"]);
        let first = &body["items"][0];
        assert_eq!(first["type"], "Movie");
        assert_eq!(first["productionYear"], 2020);
        assert_eq!(first["rank"], 1);
        assert_eq!(first["posterUrl"], "/p.jpg");
        assert_eq!(first["backdropUrl"], "/b.jpg");
        assert_eq!(first["providerIds"]["Tmdb"], "930001");
        assert_eq!(first["remux"]["itemId"], owned);

        let kid = restricted_user(&h, 12).await;
        let body = h
            .get(&kid, &uri)
            .await
            .json::<Value>();
        assert_eq!(names(&body, "items"), vec!["Action Owned"]);
        mock.assert_hits(1);
    }

    #[tokio::test]
    async fn tmdb_discover_service_chart_merges_movies_and_shows_by_popularity() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let movies = tmdb.mock(|when, then| {
            when.method(GET)
                .path("/discover/movie")
                .query_param("with_watch_providers", "8")
                .query_param("watch_region", "GB")
                .query_param("with_watch_monetization_types", "flatrate")
                .query_param("sort_by", "popularity.desc")
                .query_param("api_key", TMDB_KEY)
                .query_param("language", "fr");
            then.status(200)
                .json_body(json!({ "results": [
                    { "id": 940001, "title": "Movie Mid", "popularity": 50.0,
                      "release_date": "2024-01-01", "poster_path": "/m1.jpg" },
                    { "id": 940002, "title": "Movie Low", "popularity": 10.0,
                      "release_date": "2023-01-01" },
                    { "id": 940009, "title": "Movie Unowned", "popularity": 99.0 }
                ]}));
        });
        let shows = tmdb.mock(|when, then| {
            when.method(GET)
                .path("/discover/tv")
                .query_param("with_watch_providers", "8")
                .query_param("watch_region", "GB");
            then.status(200)
                .json_body(json!({ "results": [
                    { "id": 940003, "name": "Show Top", "popularity": 80.0,
                      "first_air_date": "2025-03-01", "backdrop_path": "/s1.jpg" }
                ]}));
        });
        let h = harness(&mdb, &tmdb).await;
        for (kind, title, id) in [
            (db::MediaKind::Movie, "Movie Mid", 940001),
            (db::MediaKind::Movie, "Movie Low", 940002),
            (db::MediaKind::Series, "Show Top", 940003),
        ] {
            seed(&h, kind, title, id, None, Some(7)).await;
        }
        let uri = format!(
            "{}&language=fr",
            row_uri(
                "tmdb_discover",
                "provider_netflix",
                json!({ "region": "gb" })
            )
        );
        let body = h
            .get(&h.token, &uri)
            .await
            .json::<Value>();
        assert_eq!(body["success"], true, "{body}");
        // Movies and shows are one chart, ordered by popularity, ranked
        // across both reads; the unowned title keeps its rank slot.
        assert_eq!(
            names(&body, "items"),
            vec!["Show Top", "Movie Mid", "Movie Low"]
        );
        let items = body["items"]
            .as_array()
            .unwrap();
        assert_eq!(items[0]["type"], "Series");
        assert_eq!(items[0]["rank"], 2);
        assert_eq!(items[0]["productionYear"], 2025);
        assert_eq!(items[0]["backdropUrl"], "/s1.jpg");
        assert_eq!(items[1]["type"], "Movie");
        assert_eq!(items[1]["rank"], 3);
        assert_eq!(items[1]["posterUrl"], "/m1.jpg");
        assert_eq!(items[2]["rank"], 4);
        // A second request is served from the cache.
        h.get(&h.token, &uri)
            .await;
        movies.assert_hits(1);
        shows.assert_hits(1);
    }

    #[tokio::test]
    async fn tmdb_discover_fixed_chart_ignores_the_region() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let mock = tmdb.mock(|when, then| {
            when.method(GET)
                .path("/discover/tv")
                .query_param("with_original_language", "ja")
                .query_param("with_genres", "16")
                .query_param("sort_by", "popularity.desc");
            then.status(200).json_body(json!({ "results": [
                { "id": 940101, "name": "Anime One", "first_air_date": "2022-04-01" }
            ]}));
        });
        let h = harness(&mdb, &tmdb).await;
        seed(&h, db::MediaKind::Series, "Anime One", 940101, None, None).await;
        let body = h
            .get(&h.token, &row_uri("tmdb_discover", "anime", json!({})))
            .await
            .json::<Value>();
        assert_eq!(body["success"], true, "{body}");
        assert_eq!(names(&body, "items"), vec!["Anime One"]);
        assert_eq!(body["items"][0]["type"], "Series");
        mock.assert_hits(1);
    }

    #[tokio::test]
    async fn tmdb_discover_unknown_chart_is_400_and_no_key_is_soft() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let h = harness(&mdb, &tmdb).await;
        h.get(
            &h.token,
            &row_uri("tmdb_discover", "no_such_chart", json!({})),
        )
        .await
        .assert_status(StatusCode::BAD_REQUEST);
        let (m, t) = (mdb.base_url(), tmdb.base_url());
        let bare = Harness::new_with(move |c| {
            c.mdblist_base_url = m;
            c.tmdb_base_url = t;
        })
        .await;
        let body = bare
            .get(&bare.token, &row_uri("tmdb_discover", "anime", json!({})))
            .await
            .json::<Value>();
        assert_eq!(body["success"], false);
        assert_eq!(body["error"], TMDB_ROW_NO_KEY);
    }

    #[tokio::test]
    async fn justwatch_row_reads_the_regional_chart_through_mdblist() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let mock = mdb.mock(|when, then| {
            when.method(GET)
                .path("/justwatch/streaming-charts/show")
                .query_param("apikey", KEY)
                .query_param("country", "GB")
                .query_param("period", "daily")
                .query_param("x", "20");
            then.status(200)
                .json_body(justwatch_chart());
        });
        let h = harness(&mdb, &tmdb).await;
        let owned =
            seed(&h, db::MediaKind::Series, "The Body", 950001, None, None).await;
        seed(&h, db::MediaKind::Series, "VisionQuest", 950003, None, None).await;
        let uri = row_uri("justwatch", "show", json!({ "region": "uk" }));
        let body = h
            .get(&h.token, &uri)
            .await
            .json::<Value>();
        assert_eq!(body["success"], true, "{body}");
        assert_eq!(names(&body, "items"), vec!["The Body", "VisionQuest"]);
        let first = &body["items"][0];
        assert_eq!(first["type"], "Series");
        assert_eq!(first["productionYear"], 2026);
        assert_eq!(first["rank"], 1);
        assert_eq!(first["providerIds"]["Tmdb"], "950001");
        assert_eq!(first["providerIds"]["Imdb"], "tt9500001");
        assert_eq!(first["remux"]["itemId"], owned);
        // The unmatched title held rank 2 in MDBList's list but is dropped
        // before ranking, so VisionQuest is second.
        assert_eq!(body["items"][1]["rank"], 2);
        h.get(&h.token, &uri)
            .await;
        mock.assert_hits(1);
    }

    #[tokio::test]
    async fn justwatch_row_refuses_other_types_and_needs_a_key() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let h = harness(&mdb, &tmdb).await;
        h.get(&h.token, &row_uri("justwatch", "list", json!({})))
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        let (m, t) = (mdb.base_url(), tmdb.base_url());
        let bare = Harness::new_with(move |c| {
            c.mdblist_base_url = m;
            c.tmdb_base_url = t;
        })
        .await;
        let body = bare
            .get(&bare.token, &row_uri("justwatch", "movie", json!({})))
            .await
            .json::<Value>();
        assert_eq!(body["success"], false);
        assert_eq!(body["error"], MDBLIST_ROW_NO_KEY);
    }

    fn justwatch_chart() -> Value {
        json!({ "media_type": "show", "count": 3, "results": [
          { "rank": 1, "title": "The Body", "year": 2026, "mediatype": "show", "matched": true,
            "ids": { "imdb": "tt9500001", "tmdb": 950001, "tvdb": 5 } },
          { "rank": 2, "title": "Nobody Knows", "year": 2025, "mediatype": "show",
            "matched": false, "ids": {} },
          { "rank": 3, "title": "VisionQuest", "year": 2026, "mediatype": "show",
            "matched": true, "ids": { "tmdb": 950003 } } ] })
    }

    #[test]
    fn justwatch_chart_keeps_matched_titles_in_order_with_their_years() {
        let items = parse_justwatch_chart(&justwatch_chart(), Kind::Show);
        assert_eq!(
            items
                .iter()
                .map(|i| i
                    .title
                    .as_str())
                .collect::<Vec<_>>(),
            vec!["The Body", "VisionQuest"]
        );
        assert!(
            items
                .iter()
                .all(|i| i.kind == Kind::Show)
        );
        assert_eq!(
            items
                .iter()
                .map(|i| i.year)
                .collect::<Vec<_>>(),
            vec![Some(2026), Some(2026)]
        );
        assert_eq!(
            items
                .iter()
                .map(|i| i.rank)
                .collect::<Vec<_>>(),
            vec![Some(1), Some(2)]
        );
        assert_eq!(items[0].tvdb, Some(5));
        assert_eq!(items[1].tmdb, Some(950003));
        // Any other shape is an empty chart, not an error.
        assert!(
            parse_justwatch_chart(&json!({ "results": "x" }), Kind::Movie).is_empty()
        );
        assert!(parse_justwatch_chart(&json!([]), Kind::Movie).is_empty());
    }

    #[test]
    fn merged_charts_order_by_popularity_and_keep_read_order_on_ties() {
        let movies = vec![
            json!({ "id": 1, "title": "A", "popularity": 5.0 }),
            json!({ "id": 2, "title": "B" }),
        ];
        let shows = vec![
            json!({ "id": 3, "name": "C", "popularity": 5.0 }),
            json!({ "id": 4, "name": "D", "popularity": 9.0, "media_type": "movie" }),
        ];
        let merged =
            merge_tmdb_charts(&[(movies.clone(), Kind::Movie), (shows, Kind::Show)]);
        let order: Vec<_> = merged
            .iter()
            .map(|i| {
                (
                    i.title
                        .as_str(),
                    i.kind,
                    i.rank,
                )
            })
            .collect();
        assert_eq!(
            order,
            vec![
                ("D", Kind::Movie, Some(1)),
                ("A", Kind::Movie, Some(2)),
                ("C", Kind::Show, Some(3)),
                ("B", Kind::Movie, Some(4)),
            ]
        );
        // A single read keeps the order TMDB gave it.
        let single = merge_tmdb_charts(&[(movies, Kind::Movie)]);
        assert_eq!(single[0].title, "A");
        assert_eq!(single[1].rank, Some(2));
    }

    #[tokio::test]
    async fn tmdb_row_without_a_key_says_so() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let (m, t) = (mdb.base_url(), tmdb.base_url());
        let h = Harness::new_with(move |c| {
            c.mdblist_base_url = m;
            c.tmdb_base_url = t;
        })
        .await;
        let body = h
            .get(
                &h.token,
                &row_uri("tmdb_chart", "movie/popular", json!({ "a": "b" })),
            )
            .await
            .json::<Value>();
        assert_eq!(body["success"], false);
        assert_eq!(body["error"], TMDB_ROW_NO_KEY);
    }

    #[tokio::test]
    async fn malformed_row_requests_are_400_and_unsupported_sources_too() {
        let (mdb, tmdb) = (MockServer::start(), MockServer::start());
        let h = harness(&mdb, &tmdb).await;
        h.get(&h.token, "/Moonfin/CustomRows/Items?source=mdblist")
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        h.get(
            &h.token,
            "/Moonfin/CustomRows/Items?source=mdblist&type=list&params=%5B1%5D",
        )
        .await
        .assert_status(StatusCode::BAD_REQUEST);
        h.get(
            &h.token,
            "/Moonfin/CustomRows/Items?source=mdblist&type=list&params=%7B%22a%22%3A1%7D",
        )
        .await
        .assert_status(StatusCode::BAD_REQUEST);
        h.get(&h.token, &row_uri("plex", "x", json!({ "a": "b" })))
            .await
            .assert_status(StatusCode::BAD_REQUEST);
        // Sources Moonbase has but Remux does not are a soft failure.
        let body = h
            .get(
                &h.token,
                &row_uri("letterboxd", "x", json!({ "user": "u" })),
            )
            .await
            .json::<Value>();
        assert_eq!(body["success"], false);
    }

    #[test]
    fn language_tags_are_normalised_like_moonbase() {
        let n = |s| normalize_language(Some(s));
        assert_eq!(n("fr").as_deref(), Some("fr"));
        assert_eq!(n("pt_BR").as_deref(), Some("pt-BR"));
        assert_eq!(n("pt-br").as_deref(), Some("pt-BR"));
        assert_eq!(n("es-419").as_deref(), Some("es-MX"));
        assert_eq!(n("fr-419").as_deref(), Some("fr"));
        assert_eq!(n("zh-Hant").as_deref(), Some("zh-TW"));
        assert_eq!(n("zh-Hans").as_deref(), Some("zh-CN"));
        assert_eq!(n("zh-Hant-HK").as_deref(), Some("zh-HK"));
        assert_eq!(n("not a tag"), None);
        assert_eq!(normalize_language(None), None);
    }

    #[test]
    fn mdblist_pages_parse_both_shapes_and_filter_by_type() {
        let (count, all) = parse_mdblist_page(&official_page(), None);
        assert_eq!(count, 4);
        assert_eq!(all.len(), 4);
        let (count, shows) = parse_mdblist_page(&official_page(), Some(Kind::Show));
        assert_eq!(count, 4);
        assert_eq!(shows.len(), 1);
        assert_eq!(
            shows[0]
                .imdb
                .as_deref(),
            Some("tt9100004")
        );
        let bare = json!([{ "id": "55", "title": "Old Shape", "mediatype": "series" }]);
        let (count, items) = parse_mdblist_page(&bare, None);
        assert_eq!(
            (count, items[0].tmdb, items[0].kind),
            (1, Some(55), Kind::Show)
        );
    }

    #[test]
    fn poster_urls_become_relative_paths_and_charts_know_their_kind() {
        let p = |s: &str| normalize_tmdb_image_path(Some(s.into()));
        assert_eq!(
            p("https://image.tmdb.org/t/p/w200/a.jpg").as_deref(),
            Some("/a.jpg")
        );
        assert_eq!(p("/a.jpg").as_deref(), Some("/a.jpg"));
        assert_eq!(
            p("https://example.com/a.jpg").as_deref(),
            Some("https://example.com/a.jpg")
        );
        assert_eq!(chart_kind("tv/popular"), Kind::Show);
        assert_eq!(chart_kind("trending/tv/day"), Kind::Show);
        assert_eq!(chart_kind("discover/movie?with_genres=28"), Kind::Movie);
        assert_eq!(chart_kind("discover/movie?with_keywords=tv"), Kind::Movie);
    }

    #[test]
    fn chart_paths_refuse_dot_segments() {
        assert!(split_chart_path("../account").is_none());
        assert!(split_chart_path("movie/./popular").is_none());
        assert!(split_chart_path("").is_none());
        let (segs, query) =
            split_chart_path("discover/tv?with_genres=18&sort_by=x.desc").unwrap();
        assert_eq!(segs, vec!["discover", "tv"]);
        assert_eq!(query.len(), 2);
    }
}
