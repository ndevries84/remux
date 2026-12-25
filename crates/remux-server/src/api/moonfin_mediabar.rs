//! Moonfin home-screen spotlight (`GET /Moonfin/MediaBar`).
//!
//! Wire behaviour follows Moonbase 3.1.0's `GetMediaBarItems`: the server
//! resolves the signed-in user's media bar options and answers
//! `{ "Items": [...], "TotalRecordCount": n }` so every client draws the same
//! bar from one call.
//!
//! * `profile` (default `global`, case-insensitive) picks the settings
//!   profile; an unknown name reads `global`.
//! * A user with no stored Moonfin settings gets Moonbase's fallback: five
//!   random titles, drawn from the whole library, with the admin defaults'
//!   excluded genres.
//! * `mediaBarSourceType`: `recentlyAdded` (newest added first),
//!   `recentlyReleased` (newest premiere first, nothing unreleased),
//!   `newReleases` (series with an episode aired in the last
//!   `mediaBarNewReleaseDays` days, 7 to 90, newest episode first; random
//!   titles when none of them has a backdrop) and anything else, which is
//!   `random`.
//! * `mediaBarLibraryIds` and `mediaBarCollectionIds` draw as one pool
//!   whatever the source type. Sources the user may not see are dropped
//!   silently. With none picked every library is read.
//! * `mediaBarExcludedGenres` are genre ids; `hideWatchedInRecentRows` drops
//!   played titles from the two "recent" sources.
//! * Only movies and series with a backdrop are listed.
//! * Everything is read through the same query path as `/Items`, so the
//!   user's parental rating, tag and filter-rule policy and the
//!   `CollectionId` hide rule apply exactly as they do when browsing.
//!
//! Deviations from Moonbase, all in the direction of a fuller bar: the
//! backdrop and genre checks run before the count is applied (Moonbase
//! counted first for libraries, so the bar could come up short), excluded
//! genres are removed after an over-fetch rather than inside the query, and
//! `mediaBarItemCount` is held to 1 to 100.

use axum::{
    Json,
    extract::{RawQuery, State},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Duration, Utc};
use rand::seq::SliceRandom;
use remux_macros::get;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use strum::{Display, EnumString};
use uuid::Uuid;

use crate::{
    AppState, api,
    api::{
        items::{ItemsQueryResultBuilder, apply_user_policy, get_items},
        moonfin_settings::{
            Profile, internal_error, load_profiles, parse_profile, resolved_profile,
        },
    },
    db::{self, auth::AuthSession},
};

const DEFAULT_LIMIT: usize = 10;
const FALLBACK_LIMIT: usize = 5;
const MAX_LIMIT: usize = 100;
const DEFAULT_NEW_RELEASE_DAYS: i64 = 30;
/// A random draw reads this many times what it needs, so titles dropped for
/// lacking a backdrop (or for an excluded genre) don't leave the bar short.
const OVERFETCH: usize = 3;
const EPISODE_PAGE: u32 = 300;
const EPISODE_PAGES: u32 = 3;

/// `mediaBarSourceType`. An unrecognised value draws randomly, as the
/// library and collection sources from before 3.1.0 do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, EnumString, Display)]
#[strum(serialize_all = "camelCase")]
enum SourceType {
    #[default]
    Random,
    RecentlyAdded,
    RecentlyReleased,
    NewReleases,
}

/// How a pool of titles is ordered before the first `limit` are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    Random,
    DateCreated,
    PremiereDate,
}

/// The media bar options in force for one request, parsed once from the
/// user's resolved settings.
#[derive(Debug, PartialEq)]
struct MediaBarPlan {
    source: SourceType,
    limit: usize,
    excluded_genres: HashSet<Uuid>,
    libraries: Vec<Uuid>,
    collections: Vec<Uuid>,
    new_release_days: i64,
    hide_watched: bool,
}

impl MediaBarPlan {
    /// Moonbase's answer for a user with no settings of their own: five
    /// random titles, honouring only the admin defaults' genre exclusions.
    fn fallback(defaults: &Profile) -> Self {
        Self {
            source: SourceType::Random,
            limit: FALLBACK_LIMIT,
            excluded_genres: id_set(defaults, "mediaBarExcludedGenres"),
            libraries: Vec::new(),
            collections: Vec::new(),
            new_release_days: DEFAULT_NEW_RELEASE_DAYS,
            hide_watched: false,
        }
    }

    fn from_settings(settings: &Profile) -> Self {
        Self {
            source: settings
                .get("mediaBarSourceType")
                .and_then(Value::as_str)
                .and_then(|s| {
                    s.parse()
                        .ok()
                })
                .unwrap_or_default(),
            limit: int_setting(settings, "mediaBarItemCount")
                .map(|n| n.clamp(1, MAX_LIMIT as i64) as usize)
                .unwrap_or(DEFAULT_LIMIT),
            excluded_genres: id_set(settings, "mediaBarExcludedGenres"),
            libraries: id_list(settings, "mediaBarLibraryIds"),
            collections: id_list(settings, "mediaBarCollectionIds"),
            new_release_days: int_setting(settings, "mediaBarNewReleaseDays")
                .unwrap_or(DEFAULT_NEW_RELEASE_DAYS)
                .clamp(7, 90),
            hide_watched: settings
                .get("hideWatchedInRecentRows")
                .and_then(Value::as_bool)
                == Some(true),
        }
    }

    fn has_sources(&self) -> bool {
        !self
            .libraries
            .is_empty()
            || !self
                .collections
                .is_empty()
    }
}

/// An integer setting, sent as a number or (by older clients) a string.
fn int_setting(settings: &Profile, key: &str) -> Option<i64> {
    match settings.get(key)? {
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

/// A list of ids, as a JSON array of strings or one comma separated string.
/// Entries that are not ids are skipped.
fn id_list(settings: &Profile, key: &str) -> Vec<Uuid> {
    let raw: Vec<&str> = match settings.get(key) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .collect(),
        _ => Vec::new(),
    };
    let mut seen = HashSet::new();
    raw.into_iter()
        .filter_map(|s| Uuid::parse_str(s.trim()).ok())
        .filter(|id| seen.insert(*id))
        .collect()
}

fn id_set(settings: &Profile, key: &str) -> HashSet<Uuid> {
    id_list(settings, key)
        .into_iter()
        .collect()
}

fn requested_profile(raw: Option<&str>) -> String {
    let pairs: Vec<(String, String)> = raw
        .and_then(|q| serde_urlencoded::from_str(q).ok())
        .unwrap_or_default();
    pairs
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("profile"))
        .and_then(|(_, v)| parse_profile(&v))
        .unwrap_or_else(|| "global".to_string())
}

#[get("/moonfin/mediabar")]
pub async fn moonfin_mediabar(
    State(state): State<AppState>,
    session: AuthSession,
    RawQuery(raw): RawQuery,
) -> Response {
    let profile = requested_profile(raw.as_deref());
    let user = session
        .user
        .id;
    let db = &state
        .ctx
        .db;
    let (stored, resolved) = match (
        load_profiles(db, user).await,
        resolved_profile(&state, user, &profile).await,
    ) {
        (Ok(stored), Ok(resolved)) => (stored, resolved),
        (Err(e), _) | (_, Err(e)) => return internal_error(e),
    };
    let plan = if stored.is_empty() {
        MediaBarPlan::fallback(&resolved)
    } else {
        MediaBarPlan::from_settings(&resolved)
    };

    match resolve_items(&state, &session, &plan).await {
        Ok(items) => {
            let count = items.len();
            let out = ItemsQueryResultBuilder::with_dtos(
                &session.user,
                &session.device,
                items,
                count as i64,
            )
            .with_fields(Some(CARD_FIELDS.to_vec()))
            .with_permissions()
            .with_client_patches()
            .build(
                &state
                    .ctx
                    .db,
            )
            .await;
            Json(json!({
                "Items": out.serialized_items(),
                "TotalRecordCount": count,
            }))
            .into_response()
        }
        Err(e) => internal_error(e),
    }
}

/// The extras a spotlight card reads on top of a list item.
const CARD_FIELDS: [api::ItemFields; 2] =
    [api::ItemFields::Genres, api::ItemFields::Overview];

async fn resolve_items(
    state: &AppState,
    session: &AuthSession,
    plan: &MediaBarPlan,
) -> Result<Vec<api::BaseItemDto>, String> {
    let sources = visible_sources(state, session, plan).await?;
    if plan.has_sources() && sources.is_empty() {
        return Ok(Vec::new());
    }
    let finder = Finder {
        state,
        session,
        plan,
        sources,
    };
    let items = match plan.source {
        SourceType::RecentlyAdded => {
            finder
                .library_items(Order::DateCreated, plan.hide_watched)
                .await?
        }
        SourceType::RecentlyReleased => {
            finder
                .library_items(Order::PremiereDate, plan.hide_watched)
                .await?
        }
        SourceType::NewReleases => {
            let fresh = finder
                .new_release_series()
                .await?;
            // When nothing that aired in the window has a backdrop, the bar
            // shows random titles instead, the way the app does.
            if fresh.is_empty() {
                finder
                    .library_items(Order::Random, false)
                    .await?
            } else {
                fresh
            }
        }
        SourceType::Random => {
            finder
                .library_items(Order::Random, false)
                .await?
        }
    };
    Ok(items)
}

/// The picked libraries then collections the user may see, in picked order,
/// each once. A source hidden by the user's policy (parental rating or the
/// `CollectionId` rule) is dropped, so settings carried over from before or
/// forged by a client cannot expose it.
async fn visible_sources(
    state: &AppState,
    session: &AuthSession,
    plan: &MediaBarPlan,
) -> Result<Vec<Uuid>, String> {
    let mut wanted: Vec<Uuid> = Vec::new();
    for id in plan
        .libraries
        .iter()
        .chain(&plan.collections)
    {
        if !wanted.contains(id) {
            wanted.push(*id);
        }
    }
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let mut filter = db::MediaFilter {
        id: Some(wanted.clone()),
        kind: Some(vec![db::MediaKind::Collection]),
        limit: Some(wanted.len() as u32),
        ..Default::default()
    };
    apply_user_policy(&mut filter, &session.user);
    let found = db::Media::get_by_filter(
        &state
            .ctx
            .db,
        &filter,
    )
    .await
    .map_err(|e| format!("{e:?}"))?;
    // Container rows are exempt from the SQL rating filter (see AGENTS.md), so
    // a source that carries its own certification is checked here.
    let max_rating = filter.max_parental_rating;
    let allowed: HashSet<Uuid> = found
        .records
        .iter()
        .filter(|c| {
            max_rating
                .zip(c.certification_age)
                .is_none_or(|(max, age)| age <= max)
        })
        .map(|c| c.id)
        .collect();
    Ok(wanted
        .into_iter()
        .filter(|id| allowed.contains(id))
        .collect())
}

struct Finder<'a> {
    state: &'a AppState,
    session: &'a AuthSession,
    plan: &'a MediaBarPlan,
    sources: Vec<Uuid>,
}

fn has_backdrop(item: &api::BaseItemDto) -> bool {
    !item
        .backdrop_image_tags
        .is_empty()
}

fn is_spotlight_kind(item: &api::BaseItemDto) -> bool {
    matches!(item.type_, api::MediaType::Movie | api::MediaType::Series)
}

impl Finder<'_> {
    fn excluded_by_genre(&self, item: &api::BaseItemDto) -> bool {
        !self
            .plan
            .excluded_genres
            .is_empty()
            && item
                .genre_items
                .iter()
                .any(|g| {
                    self.plan
                        .excluded_genres
                        .contains(&g.id)
                })
    }

    fn query(&self) -> api::GetItemsQuery {
        api::GetItemsQuery {
            recursive: true,
            strict_item_filters: true,
            fields: Some(CARD_FIELDS.to_vec()),
            ..Default::default()
        }
    }

    async fn run(
        &self,
        q: api::GetItemsQuery,
    ) -> Result<Vec<api::BaseItemDto>, String> {
        // Boxed: the query future is large and would otherwise sit on the
        // handler's stack.
        let built = Box::pin(get_items(
            self.state
                .clone(),
            &self
                .session
                .user,
            &self
                .session
                .device,
            q,
            false,
        ))
        .await
        .map_err(|e| format!("{e:?}"))?;
        Ok(built
            .build(
                &self
                    .state
                    .ctx
                    .db,
            )
            .await
            .items)
    }

    /// Movies and series from the picked sources as one pool (every library
    /// when none are picked), ordered by `order`, first `limit` kept.
    async fn library_items(
        &self,
        order: Order,
        exclude_played: bool,
    ) -> Result<Vec<api::BaseItemDto>, String> {
        let limit = self
            .plan
            .limit;
        let share = self
            .sources
            .len()
            .max(1);
        // Newest first has to compare every source's newest, so each gives
        // the full count; a random draw gives each its share.
        let per_source = match order {
            Order::Random => (limit / share + 1).max(1) * OVERFETCH,
            _ => (limit * 4).max(50),
        } as u32;
        let (sort_by, sort_order) = match order {
            Order::Random => (api::ItemSortBy::Random, api::SortOrder::Ascending),
            Order::DateCreated => {
                (api::ItemSortBy::DateCreated, api::SortOrder::Descending)
            }
            Order::PremiereDate => {
                (api::ItemSortBy::PremiereDate, api::SortOrder::Descending)
            }
        };
        // Jellyfin only checks a series' unplayed episodes when series are
        // asked for on their own, so a played filter asks for movies and
        // series separately.
        let type_groups: Vec<Vec<api::MediaType>> = if exclude_played {
            vec![vec![api::MediaType::Movie], vec![api::MediaType::Series]]
        } else {
            vec![vec![api::MediaType::Movie, api::MediaType::Series]]
        };
        let parents: Vec<Option<Uuid>> = if self
            .sources
            .is_empty()
        {
            vec![None]
        } else {
            self.sources
                .iter()
                .copied()
                .map(Some)
                .collect()
        };

        let now = Utc::now();
        let mut pool: Vec<api::BaseItemDto> = Vec::new();
        let mut seen = HashSet::new();
        for parent in parents {
            for types in &type_groups {
                let mut q = self.query();
                q.parent_id = parent;
                q.include_item_types = Some(types.clone());
                q.limit = Some(per_source);
                q.sort_by = Some(vec![sort_by.clone()]);
                q.sort_order = Some(vec![sort_order.clone()]);
                if exclude_played {
                    q.filters = Some(vec![api::ItemFilter::IsUnplayed]);
                }
                for item in self
                    .run(q)
                    .await?
                {
                    if !is_spotlight_kind(&item)
                        || !has_backdrop(&item)
                        || self.excluded_by_genre(&item)
                    {
                        continue;
                    }
                    // A release date still to come isn't recently released.
                    if order == Order::PremiereDate
                        && !item
                            .premiere_date
                            .is_some_and(|d| d <= now)
                    {
                        continue;
                    }
                    if seen.insert(item.id) {
                        pool.push(item);
                    }
                }
            }
        }

        match order {
            Order::Random => pool.shuffle(&mut rand::thread_rng()),
            Order::DateCreated => pool.sort_by(|a, b| {
                b.date_created
                    .cmp(&a.date_created)
            }),
            Order::PremiereDate => pool.sort_by(|a, b| {
                b.premiere_date
                    .cmp(&a.premiere_date)
            }),
        }
        pool.truncate(limit);
        Ok(pool)
    }

    /// Series with an episode that aired within the plan's window, newest
    /// episode first. A series' own premiere date is its first season's, so
    /// the episodes are read and brought back to their series.
    async fn new_release_series(&self) -> Result<Vec<api::BaseItemDto>, String> {
        let limit = self
            .plan
            .limit;
        let now = Utc::now();
        let window_start: DateTime<Utc> = now
            - Duration::days(
                self.plan
                    .new_release_days,
            );
        let mut ordered: Vec<Uuid> = Vec::new();
        let mut seen = HashSet::new();
        for page in 0..EPISODE_PAGES {
            let mut q = self.query();
            q.include_item_types = Some(vec![api::MediaType::Episode]);
            q.fields = None;
            q.limit = Some(EPISODE_PAGE);
            q.start_index = Some(page * EPISODE_PAGE);
            q.sort_by = Some(vec![api::ItemSortBy::PremiereDate]);
            q.sort_order = Some(vec![api::SortOrder::Descending]);
            let episodes = self
                .run(q)
                .await?;
            let full_page = episodes.len() as u32 >= EPISODE_PAGE;
            let mut reached_window_end = false;
            for episode in &episodes {
                let Some(aired) = episode.premiere_date else {
                    continue;
                };
                if aired < window_start {
                    reached_window_end = true;
                    continue;
                }
                if aired > now {
                    continue;
                }
                if let Some(series) = episode.series_id
                    && seen.insert(series)
                {
                    ordered.push(series);
                }
            }
            if !full_page || reached_window_end || ordered.len() >= limit * OVERFETCH {
                break;
            }
        }
        if ordered.is_empty() {
            return Ok(Vec::new());
        }

        // Which of those series sit in the picked sources (or anywhere, with
        // none picked), visible to this user, and have a backdrop.
        let parents: Vec<Option<Uuid>> = if self
            .sources
            .is_empty()
        {
            vec![None]
        } else {
            self.sources
                .iter()
                .copied()
                .map(Some)
                .collect()
        };
        let mut by_id: HashMap<Uuid, api::BaseItemDto> = HashMap::new();
        for parent in parents {
            let mut q = self.query();
            q.parent_id = parent;
            q.include_item_types = Some(vec![api::MediaType::Series]);
            q.ids = Some(ordered.clone());
            q.limit = Some(ordered.len() as u32);
            for item in self
                .run(q)
                .await?
            {
                if is_spotlight_kind(&item)
                    && has_backdrop(&item)
                    && !self.excluded_by_genre(&item)
                {
                    by_id.insert(item.id, item);
                }
            }
        }
        Ok(ordered
            .into_iter()
            .filter_map(|id| by_id.remove(&id))
            .take(limit)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::moonfin_test_support::Harness;
    use crate::db::ImageKind;
    use http::StatusCode;
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicI64, Ordering};

    fn profile(v: Value) -> Profile {
        v.as_object()
            .unwrap()
            .clone()
    }

    #[test]
    fn settings_parse_into_a_plan() {
        let id = "11111111-1111-1111-1111-111111111111";
        let plan = MediaBarPlan::from_settings(&profile(json!({
            "mediaBarSourceType": "recentlyReleased",
            "mediaBarItemCount": "7",
            "mediaBarLibraryIds": [id, "not-an-id", id],
            "mediaBarCollectionIds": "22222222222222222222222222222222",
            "mediaBarExcludedGenres": [id],
            "mediaBarNewReleaseDays": 500,
            "hideWatchedInRecentRows": true,
        })));
        assert_eq!(plan.source, SourceType::RecentlyReleased);
        assert_eq!(plan.limit, 7);
        assert_eq!(plan.libraries, vec![Uuid::parse_str(id).unwrap()]);
        assert_eq!(
            plan.collections
                .len(),
            1
        );
        assert_eq!(
            plan.excluded_genres
                .len(),
            1
        );
        assert_eq!(plan.new_release_days, 90);
        assert!(plan.hide_watched);
    }

    #[test]
    fn empty_or_odd_settings_use_moonbases_defaults() {
        let plan = MediaBarPlan::from_settings(&profile(json!({
            "mediaBarSourceType": "somethingElse",
            "mediaBarItemCount": 0,
            "mediaBarNewReleaseDays": 1,
        })));
        assert_eq!(plan.source, SourceType::Random);
        assert_eq!(plan.limit, 1);
        assert_eq!(plan.new_release_days, 7);
        let plan = MediaBarPlan::from_settings(&Profile::new());
        assert_eq!(plan.limit, DEFAULT_LIMIT);
        assert_eq!(plan.new_release_days, 30);
        assert!(!plan.has_sources() && !plan.hide_watched);
        let fallback = MediaBarPlan::fallback(&Profile::new());
        assert_eq!((fallback.source, fallback.limit), (SourceType::Random, 5));
    }

    #[test]
    fn profile_param_is_case_insensitive_and_defaults_to_global() {
        assert_eq!(requested_profile(None), "global");
        assert_eq!(requested_profile(Some("Profile=TV")), "tv");
        assert_eq!(requested_profile(Some("profile=bogus")), "global");
    }

    // ---- endpoint tests -------------------------------------------------

    static NEXT: AtomicI64 = AtomicI64::new(70_000);

    fn tmdb() -> i64 {
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    struct Seed<'a> {
        h: &'a Harness,
    }

    impl Seed<'_> {
        async fn title(
            &self,
            kind: db::MediaKind,
            name: &str,
            backdrop: bool,
            age: Option<i32>,
            genres: &[&str],
        ) -> db::Media {
            let external_ids = db::ExternalIds {
                tmdb: Some(tmdb()),
                ..Default::default()
            };
            let mut media = db::Media {
                id: Uuid::from(&db::MediaIdRaw {
                    kind: kind.clone(),
                    external_ids: external_ids.clone(),
                    season: None,
                    episode: None,
                }),
                title: name.into(),
                kind,
                external_ids,
                certification_age: age,
                certification: age.map(|a| format!("age-{a}")),
                released_at: Some((Utc::now() - Duration::days(400)).naive_utc()),
                ..Default::default()
            };
            media
                .save(
                    &self
                        .h
                        .ctx
                        .db,
                )
                .await
                .unwrap();
            if !genres.is_empty() {
                let names: Vec<String> = genres
                    .iter()
                    .map(|g| format!("{g}-mediabar-test"))
                    .collect();
                let pairs = db::build_genre_relations_from_names(
                    media.id,
                    &names,
                    db::MediaKind::Genre,
                );
                let rows: Vec<_> = pairs
                    .iter()
                    .map(|(_, m)| m.clone())
                    .collect();
                let rels: Vec<_> = pairs
                    .into_iter()
                    .map(|(r, _)| r)
                    .collect();
                db::Media::upsert(
                    &self
                        .h
                        .ctx
                        .db,
                    &rows,
                )
                .await
                .unwrap();
                db::MediaRelation::upsert(
                    &self
                        .h
                        .ctx
                        .db,
                    &rels,
                )
                .await
                .unwrap();
            }
            if backdrop {
                db::MediaImage::save(
                    &self
                        .h
                        .ctx
                        .db,
                    media.id,
                    ImageKind::Backdrop,
                    "http://example.invalid/b.jpg",
                    None,
                    None,
                )
                .await
                .unwrap();
            }
            media
        }

        async fn movie(&self, name: &str) -> db::Media {
            self.title(db::MediaKind::Movie, name, true, None, &[])
                .await
        }

        /// A library: a smart collection holding every movie.
        async fn library(
            &self,
            name: &str,
            kind: db::CollectionMediaKind,
        ) -> db::Media {
            let mut c = db::Media {
                title: name.into(),
                kind: db::MediaKind::Collection,
                collection_kind: Some(db::CollectionKind::Smart),
                collection_media_kind: Some(kind),
                ..Default::default()
            };
            c.save(
                &self
                    .h
                    .ctx
                    .db,
            )
            .await
            .unwrap();
            c
        }

        /// A hand-made collection holding `members`.
        async fn collection(&self, name: &str, members: &[&db::Media]) -> db::Media {
            let mut c = db::Media {
                title: name.into(),
                kind: db::MediaKind::Collection,
                collection_kind: Some(db::CollectionKind::Manual),
                collection_media_kind: Some(db::CollectionMediaKind::Movie),
                ..Default::default()
            };
            c.save(
                &self
                    .h
                    .ctx
                    .db,
            )
            .await
            .unwrap();
            let rels: Vec<_> = members
                .iter()
                .map(|m| db::MediaRelation {
                    left_media_id: c.id,
                    right_media_id: m.id,
                    role: Some(db::RelationRole::Collection),
                    ..Default::default()
                })
                .collect();
            db::MediaRelation::upsert(
                &self
                    .h
                    .ctx
                    .db,
                &rels,
            )
            .await
            .unwrap();
            c
        }
    }

    async fn settings(h: &Harness, token: &str, profile: Value) {
        h.post(
            token,
            "/Moonfin/Settings/Profile/global",
            &json!({ "profile": profile, "clientId": "test" }),
        )
        .await
        .assert_status_ok();
    }

    async fn bar(h: &Harness, token: &str) -> Vec<String> {
        bar_at(h, token, "/Moonfin/MediaBar").await
    }

    async fn bar_at(h: &Harness, token: &str, path: &str) -> Vec<String> {
        let resp = h
            .get(token, path)
            .await;
        resp.assert_status_ok();
        let body = resp.json::<Value>();
        let items = body["Items"]
            .as_array()
            .unwrap();
        assert_eq!(body["TotalRecordCount"], items.len());
        items
            .iter()
            .map(|i| {
                i["Name"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    fn simple(id: &db::Media) -> String {
        id.id
            .simple()
            .to_string()
    }

    #[tokio::test]
    async fn requires_authentication() {
        let h = Harness::new().await;
        h.server
            .get("/Moonfin/MediaBar")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn user_without_settings_gets_five_random_titles_with_backdrops() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        let mut backed = Vec::new();
        for i in 0..8 {
            backed.push(
                s.movie(&format!("Fallback{i}"))
                    .await
                    .title,
            );
        }
        s.title(db::MediaKind::Movie, "FallbackBare", false, None, &[])
            .await;
        let names: Vec<String> = bar(&h, &h.token)
            .await
            .into_iter()
            .filter(|n| n.starts_with("Fallback"))
            .collect();
        assert_eq!(names.len(), 5);
        assert!(!names.contains(&"FallbackBare".to_string()));
    }

    #[tokio::test]
    async fn recently_added_lists_newest_first_up_to_the_count() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        let lib = s
            .library("Recent lib", db::CollectionMediaKind::Movie)
            .await;
        let base = Utc::now().naive_utc();
        for (i, name) in ["RaOld", "RaMid", "RaNew"]
            .iter()
            .enumerate()
        {
            let mut m = s
                .movie(name)
                .await;
            m.created_at = base + Duration::seconds(i as i64 * 10);
            m.save(
                &h.ctx
                    .db,
            )
            .await
            .unwrap();
        }
        settings(
            &h,
            &h.token,
            json!({
                "mediaBarSourceType": "recentlyAdded",
                "mediaBarItemCount": 2,
                "mediaBarLibraryIds": [simple(&lib)],
            }),
        )
        .await;
        assert_eq!(bar(&h, &h.token).await, vec!["RaNew", "RaMid"]);
    }

    #[tokio::test]
    async fn a_collection_source_lists_only_its_members() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        let inside = s
            .movie("ColInside")
            .await;
        s.movie("ColOutside")
            .await;
        let col = s
            .collection("Picked", &[&inside])
            .await;
        settings(
            &h,
            &h.token,
            json!({
                "mediaBarSourceType": "recentlyAdded",
                "mediaBarCollectionIds": [simple(&col)],
            }),
        )
        .await;
        assert_eq!(bar(&h, &h.token).await, vec!["ColInside"]);
    }

    #[tokio::test]
    async fn libraries_and_collections_draw_as_one_pool() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        let lib = s
            .library("Pool lib", db::CollectionMediaKind::Movie)
            .await;
        let member = s
            .movie("PoolMember")
            .await;
        let col = s
            .collection("Pool col", &[&member])
            .await;
        settings(
            &h,
            &h.token,
            json!({
                "mediaBarSourceType": "random",
                "mediaBarItemCount": 50,
                "mediaBarLibraryIds": [simple(&lib)],
                "mediaBarCollectionIds": [simple(&col)],
            }),
        )
        .await;
        let got = bar(&h, &h.token).await;
        // In both sources, listed once.
        assert_eq!(
            got.iter()
                .filter(|n| *n == "PoolMember")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn recently_released_skips_unreleased_and_orders_by_premiere() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        let lib = s
            .library("Release lib", db::CollectionMediaKind::Movie)
            .await;
        for (name, days) in [("RrOld", -900), ("RrNew", -450), ("RrFuture", 30)] {
            let mut m = s
                .movie(name)
                .await;
            m.released_at = Some((Utc::now() + Duration::days(days)).naive_utc());
            m.save(
                &h.ctx
                    .db,
            )
            .await
            .unwrap();
        }
        settings(
            &h,
            &h.token,
            json!({
                "mediaBarSourceType": "recentlyReleased",
                "mediaBarLibraryIds": [simple(&lib)],
            }),
        )
        .await;
        let got = bar(&h, &h.token).await;
        assert!(!got.contains(&"RrFuture".to_string()), "{got:?}");
        let pos = |n: &str| {
            got.iter()
                .position(|g| g == n)
        };
        assert!(
            pos("RrNew").is_some() && pos("RrNew") < pos("RrOld"),
            "{got:?}"
        );
    }

    #[tokio::test]
    async fn hide_watched_drops_played_titles_from_recent_sources() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        let lib = s
            .library("Hide lib", db::CollectionMediaKind::Movie)
            .await;
        let seen = s
            .movie("HwSeen")
            .await;
        s.movie("HwUnseen")
            .await;
        h.post_empty(&h.token, &format!("/UserPlayedItems/{}", simple(&seen)))
            .await
            .assert_status_ok();
        settings(
            &h,
            &h.token,
            json!({
                "mediaBarSourceType": "recentlyAdded",
                "mediaBarLibraryIds": [simple(&lib)],
                "hideWatchedInRecentRows": true,
            }),
        )
        .await;
        assert_eq!(bar(&h, &h.token).await, vec!["HwUnseen"]);
    }

    #[tokio::test]
    async fn excluded_genres_are_left_off() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        let lib = s
            .library("Genre lib", db::CollectionMediaKind::Movie)
            .await;
        let horror = s
            .title(db::MediaKind::Movie, "GxHorror", true, None, &["Horror"])
            .await;
        s.title(db::MediaKind::Movie, "GxComedy", true, None, &["Comedy"])
            .await;
        let genre = h
            .get(&h.token, &format!("/Items/{}", simple(&horror)))
            .await
            .json::<Value>();
        let _ = genre;
        let genres = h
            .get(&h.token, "/Genres?Recursive=true")
            .await
            .json::<Value>();
        let horror_id = genres["Items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["Name"] == "Horror-mediabar-test")
            .map(|g| {
                g["Id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .expect("genre id");
        settings(
            &h,
            &h.token,
            json!({
                "mediaBarSourceType": "recentlyAdded",
                "mediaBarLibraryIds": [simple(&lib)],
                "mediaBarExcludedGenres": [horror_id],
            }),
        )
        .await;
        let got = bar(&h, &h.token).await;
        assert!(got.contains(&"GxComedy".to_string()), "{got:?}");
        assert!(!got.contains(&"GxHorror".to_string()), "{got:?}");
    }

    #[tokio::test]
    async fn new_releases_lists_series_with_a_recent_episode() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        let fresh = s
            .title(db::MediaKind::Series, "NrFresh", true, None, &[])
            .await;
        let stale = s
            .title(db::MediaKind::Series, "NrStale", true, None, &[])
            .await;
        for (series, days) in [(&fresh, -3), (&stale, -200)] {
            let mut ep = db::Media {
                title: format!("{} ep", series.title),
                kind: db::MediaKind::Episode,
                parent_id: Some(series.id),
                grandparent_id: Some(series.id),
                idx: Some(1),
                released_at: Some((Utc::now() + Duration::days(days)).naive_utc()),
                ..Default::default()
            };
            ep.save(
                &h.ctx
                    .db,
            )
            .await
            .unwrap();
        }
        settings(&h, &h.token, json!({ "mediaBarSourceType": "newReleases" })).await;
        let got = bar(&h, &h.token).await;
        assert!(got.contains(&"NrFresh".to_string()), "{got:?}");
        assert!(!got.contains(&"NrStale".to_string()), "{got:?}");
    }

    #[tokio::test]
    async fn new_releases_with_nothing_recent_falls_back_to_random_titles() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        s.movie("NrFallbackMovie")
            .await;
        settings(
            &h,
            &h.token,
            json!({ "mediaBarSourceType": "newReleases", "mediaBarItemCount": 100 }),
        )
        .await;
        assert!(
            bar(&h, &h.token)
                .await
                .contains(&"NrFallbackMovie".to_string())
        );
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

    #[tokio::test]
    async fn titles_over_the_users_rating_limit_never_appear() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        let kid = restricted_user(&h, 13).await;
        let lib = s
            .library("Rated lib", db::CollectionMediaKind::Movie)
            .await;
        s.title(db::MediaKind::Movie, "PgMovie", true, Some(10), &[])
            .await;
        s.title(db::MediaKind::Movie, "AdultMovie", true, Some(17), &[])
            .await;
        let cfg = json!({
            "mediaBarSourceType": "recentlyAdded",
            "mediaBarLibraryIds": [simple(&lib)],
        });
        settings(&h, &h.token, cfg.clone()).await;
        settings(&h, &kid, cfg).await;
        let admin = bar(&h, &h.token).await;
        assert!(admin.contains(&"AdultMovie".to_string()));
        assert_eq!(bar(&h, &kid).await, vec!["PgMovie"]);
        // Random with no sources is policy-bound too.
        settings(&h, &kid, json!({ "mediaBarItemCount": 100 })).await;
        let random = bar(&h, &kid).await;
        assert!(!random.contains(&"AdultMovie".to_string()));
    }

    #[tokio::test]
    async fn a_collection_hidden_by_the_users_policy_contributes_nothing() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        let kid = restricted_user(&h, 13).await;
        let adult = s
            .title(db::MediaKind::Movie, "HiddenColMember", true, Some(17), &[])
            .await;
        let mut col = s
            .collection("Adult col", &[&adult])
            .await;
        col.certification_age = Some(17);
        col.certification = Some("age-17".into());
        col.save(
            &h.ctx
                .db,
        )
        .await
        .unwrap();
        settings(
            &h,
            &kid,
            json!({
                "mediaBarSourceType": "recentlyAdded",
                "mediaBarCollectionIds": [simple(&col)],
            }),
        )
        .await;
        // The only picked source is hidden: nothing, not "every library".
        assert!(
            bar(&h, &kid)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn profile_param_selects_a_device_profile() {
        let h = Harness::new().await;
        let s = Seed { h: &h };
        s.movie("ProfMovie")
            .await;
        settings(&h, &h.token, json!({ "mediaBarItemCount": 100 })).await;
        h.post(
            &h.token,
            "/Moonfin/Settings/Profile/tv",
            &json!({ "profile": { "mediaBarItemCount": 1 }, "clientId": "t" }),
        )
        .await
        .assert_status_ok();
        assert_eq!(
            bar_at(&h, &h.token, "/Moonfin/MediaBar?profile=tv")
                .await
                .len(),
            1
        );
        assert!(
            bar_at(&h, &h.token, "/Moonfin/MediaBar")
                .await
                .contains(&"ProfMovie".to_string())
        );
    }
}
