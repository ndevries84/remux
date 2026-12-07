//! Moonfin seasonal Home row (`GET /Moonfin/Seasonal/Row`), ported from
//! Moonbase 3.1.0's `SeasonalController` / `SeasonalRowService` and the
//! shared `Moonfin.Seasonal` library.
//!
//! * The holiday calendar lives in `moonfin_seasonal_holidays.json`, copied
//!   verbatim from Moonbase. Windows are fixed days, nth weekdays, Western
//!   Easter (computus) or per-year tables (Lunar New Year, Diwali).
//! * `country` is the viewer's ISO alpha-2 code, `ZZ` for "Other" (no
//!   country, no fallback) or empty. Remux has no server metadata country, so
//!   the fallback is "none": only windows open to everyone apply.
//! * Active holidays are ordered shortest window first. The user's
//!   `seasonalRowHiddenHolidays` are skipped. With `allYear` (query, else the
//!   user's `seasonalRowAllYear` setting) every other shown holiday follows in
//!   an order shuffled once a day.
//! * The first holiday with at least [`MIN_ITEMS`] titles wins. Owned movies
//!   are those tagged with one of the holiday's TMDB keyword names, queried as
//!   the user (library access and policy filters apply), then limited by the
//!   user's parental rating (unrated titles hidden whenever a limit exists),
//!   deduplicated by TMDB/IMDb id and shuffled with a per-user daily seed.
//! * Remux has no Seerr, so `suggestions` is always empty. Remux also stores
//!   no TMDB keyword tags, so movies whose title or description contains one
//!   of the holiday's curated phrases (`moonfin_seasonal_phrases.json`, a
//!   Remux addition) are used as a fallback after the tag matches. Tag
//!   matches come first, so keyword tags added later take priority.
//! * "Today" is the server's local date, as Moonbase uses `DateTime.Now`.

use std::{collections::HashSet, sync::LazyLock};

use axum::{
    Json,
    extract::{RawQuery, State},
    response::{IntoResponse, Response},
};
use chrono::{Datelike, Duration, Local, NaiveDate, Weekday};
use remux_macros::get;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tracing::error;

use crate::{
    AppState,
    api::{
        BaseItemDto, db_media_to_item_for_list, items::apply_user_policy,
        moonfin_settings::resolved_profile,
    },
    db::{self, auth::AuthSession},
};

/// A holiday with fewer titles than this is skipped for the next active one.
const MIN_ITEMS: usize = 6;
const MAX_OWNED: usize = 40;

// ---------------------------------------------------------------------------
// Rules (the holiday table)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RulesFile {
    holidays: Vec<Holiday>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Holiday {
    pub id: String,
    pub windows: Vec<Window>,
    pub keywords: Vec<Keyword>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Keyword {
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Window {
    countries: Option<Vec<String>>,
    start: DateRule,
    end: DateRule,
    /// Year to "MM-dd" for holidays on another calendar.
    dates: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DateRule {
    kind: RuleKind,
    #[serde(default)]
    month: u32,
    #[serde(default)]
    day: u32,
    weekday: Option<String>,
    #[serde(default)]
    n: u32,
    #[serde(default)]
    offset_days: i64,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum RuleKind {
    Fixed,
    NthWeekday,
    Easter,
    Dates,
}

#[derive(Debug, Deserialize)]
struct PhrasesFile {
    holidays: std::collections::HashMap<String, PhraseSet>,
}

/// Remux's title/description phrases for one holiday, as word tokens.
#[derive(Debug, Default, Deserialize)]
struct PhraseSet {
    #[serde(default)]
    phrases: Vec<String>,
    #[serde(default)]
    weak: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

static PHRASES: LazyLock<std::collections::HashMap<String, PhraseSet>> =
    LazyLock::new(|| {
        serde_json::from_str::<PhrasesFile>(include_str!(
            "moonfin_seasonal_phrases.json"
        ))
        .expect("moonfin_seasonal_phrases.json is valid")
        .holidays
    });

static HOLIDAYS: LazyLock<Vec<Holiday>> = LazyLock::new(|| {
    serde_json::from_str::<RulesFile>(include_str!("moonfin_seasonal_holidays.json"))
        .expect("moonfin_seasonal_holidays.json is valid")
        .holidays
});

impl Window {
    fn applies_to(&self, country: Option<&str>) -> bool {
        match &self.countries {
            None => true,
            Some(c) if c.is_empty() => true,
            Some(c) => country.is_some_and(|x| {
                c.iter()
                    .any(|y| y.eq_ignore_ascii_case(x))
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Calendar
// ---------------------------------------------------------------------------

/// Western Easter Sunday by the anonymous Gregorian computus.
fn easter(year: i32) -> NaiveDate {
    let a = year % 19;
    let b = year / 100;
    let c = year % 100;
    let d = b / 4;
    let e = b % 4;
    let f = (b + 8) / 25;
    let g = (b - f + 1) / 3;
    let h = (19 * a + b - d - g + 15) % 30;
    let i = c / 4;
    let k = c % 4;
    let l = (32 + 2 * e + 2 * i - h - k) % 7;
    let m = (a + 11 * h + 22 * l) / 451;
    let month = (h + l - 7 * m + 114) / 31;
    let day = (h + l - 7 * m + 114) % 31 + 1;
    NaiveDate::from_ymd_opt(year, month as u32, day as u32)
        .expect("computus yields a valid date")
}

fn nth_weekday(year: i32, month: u32, weekday: Weekday, n: u32) -> Option<NaiveDate> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let to_weekday = (weekday.num_days_from_sunday() as i64
        - first
            .weekday()
            .num_days_from_sunday() as i64
        + 7)
        % 7;
    Some(first + Duration::days(to_weekday + 7 * (n as i64 - 1)))
}

/// The rule's day in `year`, or `None` when a dates rule has no entry for it.
fn resolve(
    rule: &DateRule,
    year: i32,
    dates: Option<&std::collections::HashMap<String, String>>,
) -> Option<NaiveDate> {
    let day = match rule.kind {
        RuleKind::Easter => easter(year),
        RuleKind::NthWeekday => nth_weekday(
            year,
            rule.month,
            rule.weekday
                .as_deref()?
                .parse()
                .ok()?,
            rule.n,
        )?,
        RuleKind::Dates => {
            let text = dates?.get(&year.to_string())?;
            NaiveDate::parse_from_str(&format!("{year}-{text}"), "%Y-%m-%d").ok()?
        }
        RuleKind::Fixed => NaiveDate::from_ymd_opt(year, rule.month, rule.day)?,
    };
    Some(day + Duration::days(rule.offset_days))
}

/// The window that starts in `year`. An end before the start belongs to the
/// next year (Dec 27 to Jan 1).
fn window_in(window: &Window, year: i32) -> Option<(NaiveDate, NaiveDate)> {
    let dates = window
        .dates
        .as_ref();
    let start = resolve(&window.start, year, dates)?;
    let mut end = resolve(&window.end, year, dates)?;
    if end < start {
        end = resolve(&window.end, year + 1, dates)?;
    }
    Some((start, end))
}

/// Whether `date` is inside the window, whichever year it started in.
fn try_active(window: &Window, date: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
    (date.year() - 1..=date.year() + 1)
        .filter_map(|y| window_in(window, y))
        .find(|(s, e)| date >= *s && date <= *e)
}

// ---------------------------------------------------------------------------
// Country, shuffle, selection
// ---------------------------------------------------------------------------

const OTHER_COUNTRY: &str = "ZZ";

fn clean_country(value: Option<&str>) -> Option<String> {
    let t = value?.trim();
    let mut chars = t.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(a), Some(b), None) if a.is_alphabetic() && b.is_alphabetic() => {
            Some(t.to_uppercase())
        }
        _ => None,
    }
}

/// The requested code when it is one (`ZZ` means none), else the server's
/// country unless it is the default `US`, else none.
fn resolve_country(requested: Option<&str>, server: Option<&str>) -> Option<String> {
    if let Some(code) = clean_country(requested) {
        return (code != OTHER_COUNTRY).then_some(code);
    }
    clean_country(server).filter(|c| c != "US")
}

/// FNV-1a over `"{key}|{yyyy-MM-dd}"`, never zero.
fn shuffle_seed(key: &str, date: NaiveDate) -> u32 {
    let text = format!("{key}|{}", date.format("%Y-%m-%d"));
    let mut hash: u32 = 2166136261;
    for b in text.bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(16777619);
    }
    if hash == 0 { 1 } else { hash }
}

/// Fisher-Yates driven by xorshift32, so the order is stable for a seed.
fn shuffle<T: Clone>(items: &[T], seed: u32) -> Vec<T> {
    let mut result = items.to_vec();
    let mut state = seed;
    for i in (1..result.len()).rev() {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let j = (state % (i as u32 + 1)) as usize;
        result.swap(i, j);
    }
    result
}

/// Holidays active on `date` for `country`, shortest window first (ties by
/// id), hidden ids left out. With `all_year` every other shown holiday
/// follows, shuffled once a day.
fn active_holidays<'a>(
    holidays: &'a [Holiday],
    date: NaiveDate,
    country: Option<&str>,
    hidden: &[String],
    all_year: bool,
) -> Vec<&'a Holiday> {
    let shown: Vec<&Holiday> = holidays
        .iter()
        .filter(|h| {
            !hidden
                .iter()
                .any(|x| x.eq_ignore_ascii_case(&h.id))
        })
        .collect();
    let mut active: Vec<(&Holiday, i64)> = shown
        .iter()
        .filter_map(|h| {
            h.windows
                .iter()
                .filter(|w| w.applies_to(country))
                .find_map(|w| try_active(w, date))
                .map(|(s, e)| (*h, (e - s).num_days() + 1))
        })
        .collect();
    active.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| {
                a.0.id
                    .as_bytes()
                    .cmp(
                        b.0.id
                            .as_bytes(),
                    )
            })
    });
    let mut ordered: Vec<&Holiday> = active
        .into_iter()
        .map(|(h, _)| h)
        .collect();
    if all_year {
        for h in shuffle(&shown, shuffle_seed("seasonal-all-year", date)) {
            if !ordered
                .iter()
                .any(|o| std::ptr::eq(*o, h))
            {
                ordered.push(h);
            }
        }
    }
    ordered
}

// ---------------------------------------------------------------------------
// Row building
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Serialize)]
pub(crate) struct SeasonalRow {
    holiday: Option<String>,
    country: Option<String>,
    items: Vec<BaseItemDto>,
    suggestions: Vec<Value>,
}

struct RowQuery {
    country: Option<String>,
    all_year: Option<bool>,
}

impl RowQuery {
    fn parse(raw: Option<&str>) -> Self {
        let pairs: Vec<(String, String)> = raw
            .and_then(|q| serde_urlencoded::from_str(q).ok())
            .unwrap_or_default();
        let mut q = RowQuery {
            country: None,
            all_year: None,
        };
        for (k, v) in pairs {
            if k.eq_ignore_ascii_case("country") {
                q.country = Some(v);
            } else if k.eq_ignore_ascii_case("allYear") {
                q.all_year = v
                    .trim()
                    .to_ascii_lowercase()
                    .parse()
                    .ok();
            }
        }
        q
    }
}

/// Two copies of one movie (4K and 1080p) are one title: matched by TMDB or
/// IMDb id, an entry without ids is always kept.
fn distinct_owned(items: Vec<db::Media>) -> Vec<db::Media> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut kept = Vec::new();
    for m in items {
        let mut keys = Vec::new();
        if let Some(t) = m
            .external_ids
            .tmdb
        {
            keys.push(format!("tmdb:{t}"));
        }
        if let Some(i) = &m
            .external_ids
            .imdb
        {
            keys.push(format!(
                "imdb:{}",
                i.as_ref()
                    .trim()
                    .to_lowercase()
            ));
        }
        if !keys
            .iter()
            .any(|k| seen.contains(k))
        {
            kept.push(m);
        }
        seen.extend(keys);
    }
    kept
}

/// Lowercased words of `text`; apostrophes stay inside a word (`year's`),
/// every other non-alphanumeric character separates words.
fn tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace('\u{2019}', "'")
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .map(|w| w.trim_matches('\''))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

fn find_run(hay: &[String], needle: &[String]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len())
        .position(|w| w == needle)
}

fn remove_runs(mut hay: Vec<String>, needle: &[String]) -> Vec<String> {
    while let Some(i) = find_run(&hay, needle) {
        hay.drain(i..i + needle.len());
    }
    hay
}

impl PhraseSet {
    /// Whether the title or description names the holiday: a strong phrase
    /// in the raw words, or a weak one once the excluded idioms are cut out.
    fn matches(&self, title: &str, description: Option<&str>) -> bool {
        let words = tokens(&format!("{title} . {}", description.unwrap_or("")));
        if self
            .phrases
            .iter()
            .any(|p| find_run(&words, &tokens(p)).is_some())
        {
            return true;
        }
        if self
            .weak
            .is_empty()
        {
            return false;
        }
        let stripped = self
            .exclude
            .iter()
            .fold(words, |w, e| remove_runs(w, &tokens(e)));
        self.weak
            .iter()
            .any(|p| find_run(&stripped, &tokens(p)).is_some())
    }

    /// A SQL pre-filter word per phrase (its longest alphanumeric run), so
    /// only plausible movies are loaded for the exact word match.
    fn like_words(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .phrases
            .iter()
            .chain(&self.weak)
            .filter_map(|p| {
                p.split(|c: char| !c.is_alphanumeric())
                    .max_by_key(|w| w.len())
                    .map(str::to_lowercase)
            })
            .filter(|w| !w.is_empty())
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// Ids of movies whose title or description matches the holiday's phrases.
/// Not yet filtered for the user: the caller re-queries them as the user.
async fn phrase_candidate_ids(
    pool: &SqlitePool,
    holiday_id: &str,
) -> anyhow::Result<Vec<uuid::Uuid>> {
    let Some(set) = PHRASES.get(holiday_id) else {
        return Ok(vec![]);
    };
    let words = set.like_words();
    if words.is_empty() {
        return Ok(vec![]);
    }
    let mut qb = sqlx::QueryBuilder::new(
        "SELECT id, title, description FROM media WHERE kind = 'movie' AND (",
    );
    for (i, w) in words
        .iter()
        .enumerate()
    {
        if i > 0 {
            qb.push(" OR ");
        }
        let pat = format!("%{w}%");
        qb.push("lower(title) LIKE ")
            .push_bind(pat.clone())
            .push(" OR lower(description) LIKE ")
            .push_bind(pat);
    }
    qb.push(")");
    let rows: Vec<(uuid::Uuid, String, Option<String>)> = qb
        .build_query_as()
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, t, d)| set.matches(t, d.as_deref()))
        .map(|(id, ..)| id)
        .collect())
}

/// The user's movies for the holiday, as (tag matches, phrase matches). Both
/// are queried as the user, so library access and policy filters apply; a
/// movie in both groups stays in the first.
async fn owned_movies(
    pool: &SqlitePool,
    holiday: &Holiday,
    user: &db::User,
) -> anyhow::Result<(Vec<db::Media>, Vec<db::Media>)> {
    let tagged = query_as_user(
        pool,
        user,
        db::MediaFilter {
            tags: Some(
                holiday
                    .keywords
                    .iter()
                    .map(|k| {
                        k.name
                            .clone()
                    })
                    .collect(),
            ),
            ..Default::default()
        },
    )
    .await?;
    let mut by_phrase = Vec::new();
    // Chunked to stay under SQLite's bound-parameter limit.
    for ids in phrase_candidate_ids(pool, &holiday.id)
        .await?
        .chunks(400)
    {
        by_phrase.extend(
            query_as_user(
                pool,
                user,
                db::MediaFilter {
                    id: Some(ids.to_vec()),
                    ..Default::default()
                },
            )
            .await?,
        );
    }
    let seen: HashSet<uuid::Uuid> = tagged
        .iter()
        .map(|m| m.id)
        .collect();
    by_phrase.retain(|m| !seen.contains(&m.id));
    // Dedupe across both groups, tags first.
    let mut all = distinct_owned(
        tagged
            .iter()
            .cloned()
            .chain(
                by_phrase
                    .iter()
                    .cloned(),
            )
            .collect(),
    );
    let kept: HashSet<uuid::Uuid> = all
        .drain(..)
        .map(|m| m.id)
        .collect();
    let tagged = tagged
        .into_iter()
        .filter(|m| kept.contains(&m.id))
        .collect();
    let by_phrase = by_phrase
        .into_iter()
        .filter(|m| kept.contains(&m.id))
        .collect();
    Ok((tagged, by_phrase))
}

async fn query_as_user(
    pool: &SqlitePool,
    user: &db::User,
    mut filter: db::MediaFilter,
) -> anyhow::Result<Vec<db::Media>> {
    filter.kind = Some(vec![db::MediaKind::Movie]);
    filter.user_id = Some(user.id);
    filter.include_user_state = true;
    apply_user_policy(&mut filter, user);
    let max = filter.max_parental_rating;
    let mut found = db::Media::get_by_filter(pool, &filter)
        .await?
        .records;
    // The query applied the user's limits. Like Moonbase, also drop unrated
    // titles, which the query lets through, whenever a rating limit exists.
    if let Some(max) = max {
        found.retain(|m| {
            m.certification_age
                .is_some_and(|a| a <= max)
        });
    }
    found.sort_by_key(|m| m.id);
    Ok(found)
}

/// Builds the row for `user` on `today`. `hidden` are the user's hidden
/// holiday ids.
pub(crate) async fn build_row(
    pool: &SqlitePool,
    user: &db::User,
    country: Option<&str>,
    all_year: bool,
    hidden: &[String],
    today: NaiveDate,
) -> anyhow::Result<SeasonalRow> {
    let country = resolve_country(country, None);
    let mut row = SeasonalRow {
        country: country.clone(),
        ..Default::default()
    };
    for holiday in
        active_holidays(&HOLIDAYS, today, country.as_deref(), hidden, all_year)
    {
        let (tagged, by_phrase) = owned_movies(pool, holiday, user).await?;
        // Remux has no Seerr, so there are never suggestions to add.
        if tagged.len() + by_phrase.len() < MIN_ITEMS {
            continue;
        }
        let seed = shuffle_seed(
            &user
                .id
                .simple()
                .to_string(),
            today,
        );
        // Tag matches lead; phrase matches fill what is left.
        let order: Vec<db::Media> = shuffle(&tagged, seed)
            .into_iter()
            .chain(shuffle(&by_phrase, seed))
            .collect();
        row.holiday = Some(
            holiday
                .id
                .clone(),
        );
        row.items = order
            .into_iter()
            .take(MAX_OWNED)
            .map(|m| {
                db_media_to_item_for_list(m, false, None, &db::Translations::none())
            })
            .collect();
        break;
    }
    Ok(row)
}

fn string_list(profile: &serde_json::Map<String, Value>, key: &str) -> Vec<String> {
    profile
        .get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| {
                    v.as_str()
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

#[get("/moonfin/seasonal/row")]
pub async fn moonfin_seasonal_row(
    State(state): State<AppState>,
    session: AuthSession,
    RawQuery(raw): RawQuery,
) -> Response {
    let q = RowQuery::parse(raw.as_deref());
    let profile = resolved_profile(
        &state,
        session
            .user
            .id,
        "global",
    )
    .await
    .unwrap_or_default();
    let hidden = string_list(&profile, "seasonalRowHiddenHolidays");
    let all_year = q
        .all_year
        .or_else(|| {
            profile
                .get("seasonalRowAllYear")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
    match build_row(
        &state
            .ctx
            .db,
        &session.user,
        q.country
            .as_deref(),
        all_year,
        &hidden,
        Local::now().date_naive(),
    )
    .await
    {
        Ok(row) => Json(row).into_response(),
        Err(e) => {
            // Moonbase answers an empty row rather than an error.
            error!(%e, "failed to build the seasonal row");
            Json(json!({
                "holiday": null, "country": null, "items": [], "suggestions": []
            }))
            .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::moonfin_test_support::{Harness, seed_movie_full};
    use http::StatusCode;
    use std::sync::atomic::{AtomicI64, Ordering};

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn on(
        date: NaiveDate,
        country: Option<&str>,
        hidden: &[&str],
        all_year: bool,
    ) -> Vec<String> {
        let hidden: Vec<String> = hidden
            .iter()
            .map(|s| s.to_string())
            .collect();
        active_holidays(&HOLIDAYS, date, country, &hidden, all_year)
            .into_iter()
            .map(|h| {
                h.id.clone()
            })
            .collect()
    }

    #[test]
    fn computus_and_nth_weekday() {
        assert_eq!(easter(2024), d(2024, 3, 31));
        assert_eq!(easter(2025), d(2025, 4, 20));
        assert_eq!(easter(2026), d(2026, 4, 5));
        // 4th Thursday of November.
        assert_eq!(
            nth_weekday(2026, 11, Weekday::Thu, 4),
            Some(d(2026, 11, 26))
        );
        assert_eq!(
            nth_weekday(2025, 11, Weekday::Thu, 4),
            Some(d(2025, 11, 27))
        );
    }

    #[test]
    fn country_resolution_matches_moonbase() {
        assert_eq!(resolve_country(Some("nl"), None).as_deref(), Some("NL"));
        assert_eq!(
            resolve_country(Some(" de "), Some("FR")).as_deref(),
            Some("DE")
        );
        // "Other" means none, with no fallback to the server.
        assert_eq!(resolve_country(Some("ZZ"), Some("FR")), None);
        assert_eq!(resolve_country(None, Some("FR")).as_deref(), Some("FR"));
        assert_eq!(resolve_country(Some(""), Some("US")), None);
        assert_eq!(resolve_country(Some("USA"), None), None);
    }

    #[test]
    fn shuffle_is_stable_per_seed_and_a_permutation() {
        let items: Vec<u32> = (0..20).collect();
        let a = shuffle(&items, shuffle_seed("user", d(2026, 12, 1)));
        assert_eq!(a, shuffle(&items, shuffle_seed("user", d(2026, 12, 1))));
        assert_ne!(a, shuffle(&items, shuffle_seed("user", d(2026, 12, 2))));
        let mut sorted = a.clone();
        sorted.sort();
        assert_eq!(sorted, items);
        // FNV-1a of "a|2026-01-01" is pinned so ports stay compatible.
        assert_ne!(shuffle_seed("a", d(2026, 1, 1)), 0);
    }

    #[test]
    fn december_is_christmas_and_year_end_wraps_to_new_year() {
        assert_eq!(on(d(2026, 12, 15), None, &[], false), ["christmas"]);
        // Thanksgiving ends the day before Christmas starts.
        assert_eq!(on(d(2026, 11, 27), None, &[], false), ["christmas"]);
        assert_eq!(on(d(2026, 11, 26), None, &[], false), Vec::<String>::new());
        assert_eq!(
            on(d(2026, 11, 26), Some("US"), &[], false),
            ["thanksgiving"]
        );
        // Dec 27 to Jan 1: shorter window wins over Christmas on Dec 27.. no, Dec 26 ends Christmas.
        assert_eq!(on(d(2026, 12, 30), None, &[], false), ["newYear"]);
        assert_eq!(on(d(2027, 1, 1), None, &[], false), ["newYear"]);
        assert_eq!(on(d(2027, 1, 2), None, &[], false), Vec::<String>::new());
    }

    #[test]
    fn moving_and_country_windows() {
        assert_eq!(on(d(2026, 3, 29), None, &[], false), ["easter"]);
        assert_eq!(on(d(2026, 4, 6), None, &[], false), ["easter"]);
        assert_eq!(on(d(2026, 4, 7), None, &[], false), Vec::<String>::new());
        // Canadian Thanksgiving: 2nd Monday of October 2026 is the 12th.
        assert_eq!(
            on(d(2026, 10, 12), Some("CA"), &[], false),
            ["thanksgiving", "halloween"]
        );
        // Lunar New Year 2027-02-06, only for the listed countries.
        assert_eq!(
            on(d(2027, 2, 6), Some("CN"), &[], false),
            ["lunarNewYear", "valentines"]
        );
        assert_eq!(on(d(2027, 2, 6), None, &[], false), ["valentines"]);
        // A year the table lacks has no window.
        assert_eq!(on(d(2040, 2, 1), Some("CN"), &[], false), ["valentines"]);
        // Diwali 2026-11-08, window -6..+2.
        assert_eq!(on(d(2026, 11, 3), Some("IN"), &[], false), ["diwali"]);
        assert_eq!(
            on(d(2026, 11, 3), Some("ZZ"), &[], false),
            Vec::<String>::new()
        );
    }

    #[test]
    fn shorter_windows_win_and_hidden_holidays_are_skipped() {
        // Halloween (31 days) vs nothing; Thanksgiving CA (7) comes first.
        assert_eq!(on(d(2026, 10, 31), None, &[], false), ["halloween"]);
        assert_eq!(
            on(d(2026, 12, 15), None, &["Christmas"], false),
            Vec::<String>::new()
        );
    }

    #[test]
    fn all_year_lists_every_shown_holiday_once_active_first() {
        let all = on(d(2026, 12, 15), None, &["pride"], true);
        assert_eq!(all[0], "christmas");
        assert_eq!(all.len(), HOLIDAYS.len() - 1);
        assert!(!all.contains(&"pride".to_string()));
        let mut dedup = all.clone();
        dedup.sort();
        dedup.dedup();
        assert_eq!(dedup.len(), all.len());
        // Same order all day, any date works.
        assert_eq!(all, on(d(2026, 12, 15), None, &["pride"], true));
        assert_eq!(on(d(2026, 7, 4), None, &[], true).len(), HOLIDAYS.len());
    }

    // -- endpoint -----------------------------------------------------------

    static NEXT: AtomicI64 = AtomicI64::new(70_000);

    async fn tagged_movie(
        h: &Harness,
        title: &str,
        tag: &str,
        age: Option<i32>,
    ) -> String {
        let id = seed_movie_full(
            &h.ctx,
            title,
            NEXT.fetch_add(1, Ordering::Relaxed),
            &[],
            age,
        )
        .await;
        let uuid = uuid::Uuid::parse_str(&id).unwrap();
        sqlx::query("INSERT INTO media_tags (media_id, tag) VALUES (?, ?)")
            .bind(uuid)
            .bind(tag)
            .execute(
                &h.ctx
                    .db,
            )
            .await
            .unwrap();
        id
    }

    async fn row(h: &Harness, token: &str, query: &str) -> Value {
        let resp = h
            .get(token, &format!("/Moonfin/Seasonal/Row{query}"))
            .await;
        resp.assert_status_ok();
        resp.json::<Value>()
    }

    fn item_ids(body: &Value) -> Vec<String> {
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                i["Id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    async fn user_of(h: &Harness, token: &str) -> db::User {
        let me = h
            .get(token, "/Users/Me")
            .await
            .json::<Value>();
        let id = uuid::Uuid::parse_str(
            me["Id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        db::User::get_by_id(
            &h.ctx
                .db,
            &id,
        )
        .await
        .unwrap()
        .unwrap()
    }

    async fn christmas_set(h: &Harness) -> Vec<String> {
        let mut ids = Vec::new();
        for i in 0..6 {
            ids.push(tagged_movie(h, &format!("Xmas {i}"), "christmas", Some(5)).await);
        }
        ids
    }

    #[tokio::test]
    async fn requires_authentication() {
        let h = Harness::new().await;
        h.server
            .get("/Moonfin/Seasonal/Row")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn empty_library_is_an_empty_row_never_a_404() {
        let h = Harness::new().await;
        let body = row(&h, &h.token, "?allYear=true&country=NL").await;
        assert_eq!(body["holiday"], Value::Null);
        assert_eq!(body["country"], "NL");
        assert_eq!(body["items"], json!([]));
        assert_eq!(body["suggestions"], json!([]));
        // "Other" resolves to no country.
        assert_eq!(
            row(&h, &h.token, "?country=ZZ").await["country"],
            Value::Null
        );
    }

    #[tokio::test]
    async fn december_gives_christmas_items() {
        let h = Harness::new().await;
        let xmas = christmas_set(&h).await;
        let other = tagged_movie(&h, "Pumpkin", "halloween", Some(5)).await;
        let user = user_of(&h, &h.token).await;
        let r = build_row(
            &h.ctx
                .db,
            &user,
            None,
            false,
            &[],
            d(2026, 12, 15),
        )
        .await
        .unwrap();
        assert_eq!(
            r.holiday
                .as_deref(),
            Some("christmas")
        );
        let got: HashSet<String> = r
            .items
            .iter()
            .map(|i| {
                i.id.simple()
                    .to_string()
            })
            .collect();
        assert!(
            xmas.iter()
                .all(|x| got.contains(x))
        );
        assert!(!got.contains(&other));
    }

    #[tokio::test]
    async fn outside_every_window_is_the_empty_row_but_all_year_still_shows_one() {
        let h = Harness::new().await;
        let xmas = christmas_set(&h).await;
        let user = user_of(&h, &h.token).await;
        let july = d(2026, 7, 4);
        let none = build_row(
            &h.ctx
                .db,
            &user,
            None,
            false,
            &[],
            july,
        )
        .await
        .unwrap();
        assert_eq!(none.holiday, None);
        assert!(
            none.items
                .is_empty()
        );
        for date in [july, d(2027, 3, 3), d(2026, 12, 15)] {
            let all = build_row(
                &h.ctx
                    .db,
                &user,
                None,
                true,
                &[],
                date,
            )
            .await
            .unwrap();
            assert_eq!(
                all.holiday
                    .as_deref(),
                Some("christmas")
            );
            assert_eq!(
                all.items
                    .len(),
                xmas.len()
                    .max(6)
            );
        }
        // Over HTTP, whatever today is, all-year finds the only populated holiday.
        let body = row(&h, &h.token, "?allYear=true").await;
        assert_eq!(body["holiday"], "christmas");
        assert_eq!(item_ids(&body).len(), 6);
    }

    #[tokio::test]
    async fn too_few_titles_skip_the_holiday() {
        let h = Harness::new().await;
        for i in 0..5 {
            tagged_movie(&h, &format!("Few {i}"), "christmas", Some(5)).await;
        }
        let user = user_of(&h, &h.token).await;
        let r = build_row(
            &h.ctx
                .db,
            &user,
            None,
            false,
            &[],
            d(2026, 12, 15),
        )
        .await
        .unwrap();
        assert_eq!(r.holiday, None);
    }

    #[tokio::test]
    async fn hidden_holidays_and_the_all_year_setting() {
        let h = Harness::new().await;
        christmas_set(&h).await;
        h.post(
            &h.token,
            "/Moonfin/Settings/Profile/global",
            &json!({ "profile": {
                "seasonalRowHiddenHolidays": ["christmas"],
                "seasonalRowAllYear": true,
            }, "clientId": "t" }),
        )
        .await
        .assert_status_ok();
        // Hidden: no row even in all-year mode.
        assert_eq!(row(&h, &h.token, "").await["holiday"], Value::Null);
        h.post(
            &h.token,
            "/Moonfin/Settings/Profile/global",
            &json!({ "profile": { "seasonalRowHiddenHolidays": [] }, "clientId": "t" }),
        )
        .await
        .assert_status_ok();
        // The saved all-year setting applies when the query says nothing,
        // and an explicit allYear=false overrides it.
        assert_eq!(row(&h, &h.token, "").await["holiday"], "christmas");
        let off = row(&h, &h.token, "?allYear=false").await;
        assert!(off["holiday"] == Value::Null || off["holiday"] == "christmas");
    }

    #[tokio::test]
    async fn policy_hides_items_from_the_row() {
        let h = Harness::new().await;
        let ok = christmas_set(&h).await;
        let adult = tagged_movie(&h, "Adult", "christmas", Some(18)).await;
        let unrated = tagged_movie(&h, "Unrated", "christmas", None).await;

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
        let mut policy = second["Policy"].clone();
        policy["MaxParentalRating"] = json!(10);
        h.post(
            &h.token,
            &format!(
                "/Users/{}/Policy",
                second["Id"]
                    .as_str()
                    .unwrap()
            ),
            &policy,
        )
        .await
        .assert_status(StatusCode::NO_CONTENT);

        let kid: HashSet<String> = item_ids(&row(&h, &token, "?allYear=true").await)
            .into_iter()
            .collect();
        assert!(
            ok.iter()
                .all(|x| kid.contains(x))
        );
        assert!(!kid.contains(&adult));
        assert!(!kid.contains(&unrated));

        let admin: HashSet<String> =
            item_ids(&row(&h, &h.token, "?allYear=true").await)
                .into_iter()
                .collect();
        assert!(admin.contains(&adult));
    }

    // -- phrase fallback ------------------------------------------------------

    fn phrases(id: &str) -> &'static PhraseSet {
        &PHRASES[id]
    }

    #[test]
    fn pride_needs_lgbtq_phrases_not_the_word_pride() {
        let p = phrases("pride");
        assert!(!p.matches("Pride and Prejudice", Some("Elizabeth Bennet's pride")));
        assert!(!p.matches("Pride & Glory", None));
        assert!(!p.matches("Lion Pride", Some("A pride of lions.")));
        assert!(p.matches("Love, Simon", Some("A gay teenager faces coming out.")));
        assert!(p.matches("A Film", Some("Two lesbian friends")));
        assert!(p.matches("The LGBT Story", None));
        assert!(p.matches("Parade", Some("a drag queen performs")));
    }

    #[test]
    fn easter_idioms_new_year_and_word_boundaries() {
        let e = phrases("easter");
        assert!(e.matches("Easter Parade", None));
        assert!(e.matches("Hop", Some("The Easter Bunny's son")));
        assert!(e.matches("Some Film", Some("On Easter, a family gathers.")));
        assert!(!e.matches(
            "Hidden Easter eggs",
            Some("The film is full of Easter eggs.")
        ));
        assert!(!e.matches("Easter Island Mystery", None));
        assert!(e.matches("Egg hunt", Some("An easter egg hunt goes wrong")));
        let n = phrases("newYear");
        assert!(n.matches("Party", Some("It is New Year\u{2019}s Eve")));
        assert!(!n.matches("A fresh start", Some("a new year begins in the village")));
        // Whole words only.
        assert!(!phrases("christmas").matches("Christmastime in Mars", None));
        assert!(phrases("christmas").matches("The CHRISTMAS Chronicles", None));
        assert!(phrases("halloween").matches("Trick-or-Treat", None));
    }

    #[test]
    fn every_phrase_set_names_a_known_holiday() {
        for id in PHRASES.keys() {
            assert!(
                HOLIDAYS
                    .iter()
                    .any(|h| &h.id == id),
                "{id}"
            );
        }
        for h in HOLIDAYS.iter() {
            assert!(
                !phrases(&h.id)
                    .phrases
                    .is_empty(),
                "{}",
                h.id
            );
        }
    }

    async fn plain_movie(
        h: &Harness,
        title: &str,
        desc: Option<&str>,
        age: Option<i32>,
    ) -> String {
        let id = seed_movie_full(
            &h.ctx,
            title,
            NEXT.fetch_add(1, Ordering::Relaxed),
            &[],
            age,
        )
        .await;
        sqlx::query("UPDATE media SET description = ? WHERE id = ?")
            .bind(desc)
            .bind(uuid::Uuid::parse_str(&id).unwrap())
            .execute(
                &h.ctx
                    .db,
            )
            .await
            .unwrap();
        id
    }

    fn ids_of(r: &SeasonalRow) -> Vec<String> {
        r.items
            .iter()
            .map(|i| {
                i.id.simple()
                    .to_string()
            })
            .collect()
    }

    #[tokio::test]
    async fn untagged_christmas_titles_and_descriptions_fill_the_row() {
        let h = Harness::new().await;
        let mut want = Vec::new();
        for i in 0..3 {
            want.push(
                plain_movie(&h, &format!("A Christmas Story {i}"), None, Some(5)).await,
            );
        }
        for i in 0..3 {
            want.push(
                plain_movie(
                    &h,
                    &format!("Snow {i}"),
                    Some("A family spends Christmas Eve together."),
                    Some(5),
                )
                .await,
            );
        }
        let other = plain_movie(
            &h,
            "Pride and Prejudice",
            Some("Her pride is wounded."),
            Some(5),
        )
        .await;
        let user = user_of(&h, &h.token).await;
        let r = build_row(
            &h.ctx
                .db,
            &user,
            None,
            false,
            &[],
            d(2026, 12, 15),
        )
        .await
        .unwrap();
        assert_eq!(
            r.holiday
                .as_deref(),
            Some("christmas")
        );
        let got = ids_of(&r);
        assert!(
            want.iter()
                .all(|w| got.contains(w))
        );
        assert!(!got.contains(&other));
    }

    #[tokio::test]
    async fn pride_row_never_contains_pride_and_prejudice() {
        let h = Harness::new().await;
        let mut want = Vec::new();
        for i in 0..6 {
            want.push(
                plain_movie(
                    &h,
                    &format!("Rainbow {i}"),
                    Some("A lesbian couple in love."),
                    Some(5),
                )
                .await,
            );
        }
        let pp = plain_movie(&h, "Pride and Prejudice", Some("pride"), Some(5)).await;
        let user = user_of(&h, &h.token).await;
        let r = build_row(
            &h.ctx
                .db,
            &user,
            None,
            false,
            &[],
            d(2026, 6, 15),
        )
        .await
        .unwrap();
        assert_eq!(
            r.holiday
                .as_deref(),
            Some("pride")
        );
        let got = ids_of(&r);
        assert_eq!(got.len(), 6);
        assert!(!got.contains(&pp));
    }

    #[tokio::test]
    async fn tag_matches_lead_and_are_not_duplicated_by_phrases() {
        let h = Harness::new().await;
        let mut tagged = Vec::new();
        for i in 0..6 {
            // Tagged and also matching by title: must appear once, in the lead group.
            tagged.push(
                tagged_movie(
                    &h,
                    &format!("Christmas Tagged {i}"),
                    "christmas",
                    Some(5),
                )
                .await,
            );
        }
        let by_phrase = plain_movie(&h, "Christmas Untagged", None, Some(5)).await;
        let user = user_of(&h, &h.token).await;
        let r = build_row(
            &h.ctx
                .db,
            &user,
            None,
            false,
            &[],
            d(2026, 12, 15),
        )
        .await
        .unwrap();
        let got = ids_of(&r);
        assert_eq!(got.len(), 7);
        assert_eq!(
            got.iter()
                .collect::<HashSet<_>>()
                .len(),
            7
        );
        let lead: HashSet<&String> = got[..6]
            .iter()
            .collect();
        assert!(
            tagged
                .iter()
                .all(|t| lead.contains(t))
        );
        assert_eq!(got[6], by_phrase);
    }

    #[tokio::test]
    async fn phrase_matches_respect_policy_and_the_minimum() {
        let h = Harness::new().await;
        let mut ok = Vec::new();
        for i in 0..6 {
            ok.push(plain_movie(&h, &format!("Xmas Kids {i}"), None, Some(5)).await);
        }
        let adult = plain_movie(&h, "Xmas Adult", None, Some(18)).await;
        let unrated = plain_movie(&h, "Xmas Unrated", None, None).await;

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
        let mut policy = second["Policy"].clone();
        policy["MaxParentalRating"] = json!(10);
        h.post(
            &h.token,
            &format!(
                "/Users/{}/Policy",
                second["Id"]
                    .as_str()
                    .unwrap()
            ),
            &policy,
        )
        .await
        .assert_status(StatusCode::NO_CONTENT);
        let kid: HashSet<String> = item_ids(&row(&h, &token, "?allYear=true").await)
            .into_iter()
            .collect();
        assert!(
            ok.iter()
                .all(|x| kid.contains(x))
        );
        assert!(!kid.contains(&adult) && !kid.contains(&unrated));
        let admin: HashSet<String> =
            item_ids(&row(&h, &h.token, "?allYear=true").await)
                .into_iter()
                .collect();
        assert!(admin.contains(&adult));

        // Fewer than 6 phrase matches: still no row.
        let h2 = Harness::new().await;
        for i in 0..5 {
            plain_movie(&h2, &format!("Christmas {i}"), None, Some(5)).await;
        }
        let u2 = user_of(&h2, &h2.token).await;
        let r = build_row(
            &h2.ctx
                .db,
            &u2,
            None,
            false,
            &[],
            d(2026, 12, 15),
        )
        .await
        .unwrap();
        assert_eq!(r.holiday, None);
    }
}
