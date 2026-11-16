//! Moonfin `GET /Moonfin/Tmdb/StudioLogos`: the studios and networks of the
//! signed-in user's library, with TMDB logo URLs, for the Studios home row.
//!
//! Moonbase (`StudioLogoCacheService`, build 9e05034f4e5c) answers from a disk
//! cache that a scheduled task fills from TMDB, and lists every company it has
//! ever cached. Remux has no such task and must not list companies of titles
//! the user cannot see, so the list is built lazily from the user's own view
//! of the library:
//!
//! * Studio names come from the studio relations of every movie and series the
//!   user's policy lets them see (parental rating, tags, filter rules). Each
//!   distinct name is resolved once through TMDB `search/company`.
//! * TV networks only exist on TMDB's `tv/{id}` details, so each visible
//!   series with a TMDB id is looked up once for its networks (negated ids,
//!   as in `ProductionCompanies`).
//! * Every logo is downloaded once (size, time and concurrency bounded),
//!   judged by [`is_dark_png`] and, when it is a dark colourless logo, served
//!   through TMDB's `duotone` filter so it turns white on dark UI.
//!
//! All of that is cached in memory; the lookups per request are capped, so a
//! big library fills in over a few requests rather than stalling one. Without
//! a TMDB key the answer is `200 {success:false, error:...}` like the other
//! studio routes, never a 404.

use std::{
    collections::HashSet,
    io::Cursor,
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};
use futures::future::join_all;
use remux_macros::get;
use tokio::sync::Semaphore;

use super::moonfin_tmdb_proxy::{
    CACHE, Failure, LOGO_SIZE, LOGOS, STUDIO_NO_KEY_MESSAGE, STUDIO_TTL,
    StudioCompaniesResponse, StudioCompany, array_of, get_json, key_for, logo_path_key,
    parse_companies, str_of,
};
use crate::{
    AppState, Config,
    db::{self, auth::AuthSession},
};

/// Largest logo accepted from TMDB; real w500 logos are tens of kilobytes.
const MAX_LOGO_BYTES: usize = 2 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Concurrent TMDB logo downloads / lookups, across all requests.
const CONCURRENCY: usize = 4;
/// Most unresolved studio names, series and logos handled per request.
const SEARCH_BUDGET: usize = 30;
const SERIES_BUDGET: usize = 15;
const ANALYZE_BUDGET: usize = 30;
/// A name TMDB does not know is asked again after this long.
const NEGATIVE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How long a user's library snapshot is reused. Short, so a policy change
/// shows up quickly.
const LIBRARY_TTL: Duration = Duration::from_secs(120);
const LIBRARY_PAGE: u32 = 2000;
/// Decoder limits for logo PNGs (TMDB serves at most 500px wide).
const MAX_LOGO_DIMENSION: u32 = 4096;
const MAX_LOGO_ALLOC: u64 = 64 * 1024 * 1024;

static LOOKUPS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(CONCURRENCY));
static DOWNLOADS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(CONCURRENCY));

// ---------------------------------------------------------------------------
// Tone analysis
// ---------------------------------------------------------------------------

/// Whether a logo is "dark": covers under 90% of its image, averages under 0.4
/// luminance and under 0.25 saturation, weighted by alpha. Those logos vanish
/// on dark cards, so they are shown white. Port of Moonbase's
/// `StudioLogoTone.IsDark`.
///
/// `rgba` is 8-bit RGBA, four bytes per pixel. Empty, fully transparent or
/// ragged input is not dark.
pub(crate) fn is_dark_rgba(rgba: &[u8]) -> bool {
    if rgba.is_empty() || rgba.len() % 4 != 0 {
        return false;
    }
    let (mut alpha_sum, mut gray_sum, mut saturation_sum) = (0.0_f64, 0.0_f64, 0.0_f64);
    for px in rgba.chunks_exact(4) {
        let alpha = f64::from(px[3]) / 255.0;
        if alpha == 0.0 {
            continue;
        }
        let (r, g, b) = (
            f64::from(px[0]) / 255.0,
            f64::from(px[1]) / 255.0,
            f64::from(px[2]) / 255.0,
        );
        let max = r
            .max(g)
            .max(b);
        let min = r
            .min(g)
            .min(b);
        let lightness = (max + min) / 2.0;
        let saturation = if max == min {
            0.0
        } else {
            ((max - min) / (1.0 - (2.0 * lightness - 1.0).abs())).min(1.0)
        };
        alpha_sum += alpha;
        gray_sum += (0.2126 * r + 0.7152 * g + 0.0722 * b) * alpha;
        saturation_sum += saturation * alpha;
    }
    if alpha_sum == 0.0 {
        return false;
    }
    let coverage = alpha_sum / (rgba.len() / 4) as f64;
    coverage < 0.9 && gray_sum / alpha_sum < 0.4 && saturation_sum / alpha_sum < 0.25
}

/// [`is_dark_rgba`] of a PNG. A PNG that cannot be decoded within the limits
/// is not dark (it is shown as it is).
pub(crate) fn is_dark_png(png: &[u8]) -> bool {
    let mut reader =
        image::ImageReader::with_format(Cursor::new(png), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_LOGO_DIMENSION);
    limits.max_image_height = Some(MAX_LOGO_DIMENSION);
    limits.max_alloc = Some(MAX_LOGO_ALLOC);
    reader.limits(limits);
    match reader.decode() {
        Ok(img) => is_dark_rgba(
            img.into_rgba8()
                .as_raw(),
        ),
        Err(_) => false,
    }
}

/// TMDB image URL of a logo; dark logos go through the duotone filter that
/// turns them white.
fn logo_url(image_base: &str, path: &str, dark: bool) -> String {
    let size = if dark {
        format!("{LOGO_SIZE}_filter(duotone,ffffff,bababa)")
    } else {
        LOGO_SIZE.to_string()
    };
    format!("{}/{size}{path}", image_base.trim_end_matches('/'))
}

// ---------------------------------------------------------------------------
// Library snapshot
// ---------------------------------------------------------------------------

/// What a user can see: distinct studio names and TMDB ids of their series.
#[derive(Clone)]
struct Library {
    studios: Vec<String>,
    series: Vec<i64>,
}

async fn library_of(state: &AppState, user: &db::User) -> anyhow::Result<Arc<Library>> {
    let cache_key = format!("tmdb:studiologos:library:{}", user.id);
    if let Some(hit) = CACHE.get::<Library>(cache_key.clone()) {
        return Ok(hit);
    }
    let mut studios: Vec<String> = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut series: Vec<i64> = Vec::new();
    let mut seen_series: HashSet<i64> = HashSet::new();
    let mut offset = 0_u32;
    loop {
        let mut filter = db::MediaFilter {
            kind: Some(vec![db::MediaKind::Movie, db::MediaKind::Series]),
            limit: Some(LIBRARY_PAGE),
            offset: Some(offset),
            include_relations: true,
            include_people: Some(false),
            include_tags: Some(false),
            ..Default::default()
        };
        super::items::apply_user_policy(&mut filter, user);
        let page = db::Media::get_by_filter(
            &state
                .ctx
                .db,
            &filter,
        )
        .await?;
        let count = page
            .records
            .len();
        for media in page.records {
            for (_, related) in media
                .relations
                .iter()
                .flatten()
            {
                if related.kind == db::MediaKind::Studio {
                    let name = related
                        .title
                        .trim();
                    if !name.is_empty() && seen_names.insert(name.to_lowercase()) {
                        studios.push(name.to_string());
                    }
                }
            }
            if media.kind == db::MediaKind::Series
                && let Some(tmdb) = media
                    .external_ids
                    .tmdb
                && seen_series.insert(tmdb)
            {
                series.push(tmdb);
            }
        }
        if count < LIBRARY_PAGE as usize {
            break;
        }
        offset += u32::try_from(count).unwrap_or(LIBRARY_PAGE);
    }
    studios.sort();
    series.sort_unstable();
    let library = Library { studios, series };
    CACHE.save(cache_key, library.clone(), LIBRARY_TTL);
    Ok(Arc::new(library))
}

// ---------------------------------------------------------------------------
// TMDB lookups (cached)
// ---------------------------------------------------------------------------

/// `(id, name, logo_path)` of a TMDB company or network.
type Company = (i64, String, Option<String>);

fn search_key(name: &str) -> String {
    format!("tmdb:studiologos:search:{}", name.to_lowercase())
}

fn series_key(tmdb: i64) -> String {
    format!("tmdb:studiologos:tv:{tmdb}")
}

fn dark_key(company_id: i64) -> String {
    format!("tmdb:studiologos:dark:{company_id}")
}

fn remember_logo_path(company: &Company) {
    if let (id, _, Some(path)) = company {
        CACHE.save(logo_path_key(*id), path.clone(), STUDIO_TTL);
    }
}

/// The company whose name is exactly `name` (case-insensitive) among TMDB's
/// search hits.
fn pick_company(results: &serde_json::Value, name: &str) -> Option<Company> {
    let wanted = name
        .trim()
        .to_lowercase();
    array_of(results, "results")
        .iter()
        .find(|c| {
            str_of(c, "name").is_some_and(|n| {
                n.trim()
                    .to_lowercase()
                    == wanted
            })
        })
        .and_then(|c| {
            let id = c
                .get("id")
                .and_then(serde_json::Value::as_i64)?;
            let logo = str_of(c, "logo_path")
                .filter(|p| {
                    !p.trim()
                        .is_empty()
                })
                .map(str::to_string);
            Some((
                id,
                str_of(c, "name")?
                    .trim()
                    .to_string(),
                logo,
            ))
        })
}

async fn resolve_name(config: &Config, key: &str, name: &str) {
    let Ok(_permit) = LOOKUPS
        .acquire()
        .await
    else {
        return;
    };
    match get_json(config, key, &["search", "company"], &[("query", name)]).await {
        Ok(results) => {
            let found = pick_company(&results, name);
            match &found {
                Some(company) => {
                    remember_logo_path(company);
                    CACHE.save(search_key(name), found.clone(), STUDIO_TTL);
                }
                None => CACHE.save(search_key(name), found.clone(), NEGATIVE_TTL),
            }
        }
        Err(e) => {
            tracing::debug!(studio = name, err = %e.message(), "studio search failed")
        }
    }
}

async fn resolve_series(config: &Config, key: &str, tmdb: i64) {
    let Ok(_permit) = LOOKUPS
        .acquire()
        .await
    else {
        return;
    };
    let id = tmdb.to_string();
    match get_json(config, key, &["tv", &id], &[]).await {
        Ok(details) => {
            let companies = parse_companies(&details);
            companies
                .iter()
                .for_each(remember_logo_path);
            CACHE.save(series_key(tmdb), companies, STUDIO_TTL);
        }
        // TMDB does not know the series: nothing to list, do not ask again soon.
        Err(Failure::Status(404)) => {
            CACHE.save(series_key(tmdb), Vec::<Company>::new(), NEGATIVE_TTL)
        }
        Err(e) => tracing::debug!(tmdb, err = %e.message(), "series lookup failed"),
    }
}

/// A logo's bytes: from the shared image cache, else downloaded within the
/// size, time and concurrency limits (and kept in that cache, which also
/// serves `StudioImage`). `None` when it cannot be had.
async fn logo_bytes(
    config: &Config,
    company_id: i64,
    path: &str,
) -> Option<Arc<Vec<u8>>> {
    let cache_key = format!("{company_id}");
    if let Some(hit) = LOGOS.get::<Vec<u8>>(cache_key.clone()) {
        return Some(hit);
    }
    let _permit = DOWNLOADS
        .acquire()
        .await
        .ok()?;
    let url = format!(
        "{}/{LOGO_SIZE}{path}",
        config
            .tmdb_image_base_url
            .trim_end_matches('/')
    );
    let bytes = tokio::time::timeout(DOWNLOAD_TIMEOUT, async {
        let mut response = super::moonfin_tmdb_proxy::HTTP
            .get(url)
            .send()
            .await
            .ok()?;
        if !response
            .status()
            .is_success()
            || response
                .content_length()
                .is_some_and(|l| l > MAX_LOGO_BYTES as u64)
        {
            return None;
        }
        let mut buf = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .ok()?
        {
            if buf.len() + chunk.len() > MAX_LOGO_BYTES {
                return None;
            }
            buf.extend_from_slice(&chunk);
        }
        (!buf.is_empty()).then_some(buf)
    })
    .await
    .ok()??;
    let weight = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    let shared = Arc::new(bytes);
    LOGOS.save_arc_with_weight(cache_key, shared.clone(), weight, STUDIO_TTL);
    Some(shared)
}

async fn analyze(config: &Config, company: &Company) {
    let (id, _, Some(path)) = company else {
        return;
    };
    let Some(bytes) = logo_bytes(config, *id, path).await else {
        return;
    };
    let dark = tokio::task::spawn_blocking(move || is_dark_png(&bytes))
        .await
        .unwrap_or(false);
    CACHE.save(dark_key(*id), dark, STUDIO_TTL);
}

// ---------------------------------------------------------------------------
// Route
// ---------------------------------------------------------------------------

fn cached_company(name: &str) -> Option<Company> {
    CACHE
        .get::<Option<Company>>(search_key(name))
        .and_then(|found| (*found).clone())
}

/// The library's companies and networks that TMDB has a logo for, each once.
fn collect(library: &Library) -> Vec<Company> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let studios = library
        .studios
        .iter()
        .filter_map(|name| cached_company(name));
    let networks = library
        .series
        .iter()
        .filter_map(|id| CACHE.get::<Vec<Company>>(series_key(*id)))
        .flat_map(|list| (*list).clone());
    for company in studios.chain(networks) {
        if company
            .2
            .is_some()
            && seen.insert(company.0)
        {
            out.push(company);
        }
    }
    out.sort_by(|a, b| {
        a.1.to_lowercase()
            .cmp(&b.1.to_lowercase())
            .then(a.0.cmp(&b.0))
    });
    out
}

#[get("/moonfin/tmdb/studiologos")]
pub async fn moonfin_tmdb_studio_logos(
    State(state): State<AppState>,
    session: AuthSession,
) -> Response {
    let Some(key) = key_for(
        &state,
        session
            .user
            .id,
    )
    .await
    else {
        return Json(StudioCompaniesResponse::failed(STUDIO_NO_KEY_MESSAGE))
            .into_response();
    };
    let library = match library_of(&state, &session.user).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(err = %e, "studio logos could not read the library");
            return Json(StudioCompaniesResponse::failed(
                "Failed to read the library.",
            ))
            .into_response();
        }
    };
    let config = &state
        .ctx
        .config;

    let names: Vec<&String> = library
        .studios
        .iter()
        .filter(|n| {
            CACHE
                .get::<Option<Company>>(search_key(n))
                .is_none()
        })
        .take(SEARCH_BUDGET)
        .collect();
    let series: Vec<i64> = library
        .series
        .iter()
        .copied()
        .filter(|id| {
            CACHE
                .get::<Vec<Company>>(series_key(*id))
                .is_none()
        })
        .take(SERIES_BUDGET)
        .collect();
    join_all(
        names
            .iter()
            .map(|n| resolve_name(config, &key, n)),
    )
    .await;
    join_all(
        series
            .iter()
            .map(|id| resolve_series(config, &key, *id)),
    )
    .await;

    let companies = collect(&library);
    let pending: Vec<&Company> = companies
        .iter()
        .filter(|c| {
            CACHE
                .get::<bool>(dark_key(c.0))
                .is_none()
        })
        .take(ANALYZE_BUDGET)
        .collect();
    join_all(
        pending
            .iter()
            .map(|c| analyze(config, c)),
    )
    .await;

    let companies = companies
        .into_iter()
        .filter_map(|(id, name, logo)| {
            let path = logo?;
            let dark = CACHE
                .get::<bool>(dark_key(id))
                .is_some_and(|d| *d);
            Some(StudioCompany {
                id,
                name,
                has_logo: true,
                logo_url: Some(logo_url(&config.tmdb_image_base_url, &path, dark)),
            })
        })
        .collect();
    Json(StudioCompaniesResponse {
        success: true,
        error: None,
        companies,
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Secret, api::moonfin_test_support::Harness};
    use httpmock::{Method::GET, MockServer};
    use image::{ImageFormat, LumaA, Rgba, RgbaImage};
    use serde_json::{Value, json};
    use uuid::Uuid;

    fn png(img: impl Into<image::DynamicImage>) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        img.into()
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    /// 10x10 transparent image with the top `rows` rows painted `px`.
    fn logo(rows: u32, px: [u8; 4]) -> Vec<u8> {
        let mut img = RgbaImage::from_pixel(10, 10, Rgba([0, 0, 0, 0]));
        for y in 0..rows {
            for x in 0..10 {
                img.put_pixel(x, y, Rgba(px));
            }
        }
        png(img)
    }

    // ---- tone analysis ---------------------------------------------------

    #[test]
    fn dark_colourless_logo_on_transparency_is_dark() {
        assert!(is_dark_png(&logo(3, [0, 0, 0, 255])));
        assert!(is_dark_png(&logo(3, [40, 40, 40, 255])));
    }

    #[test]
    fn light_logo_is_not_dark() {
        assert!(!is_dark_png(&logo(3, [255, 255, 255, 255])));
        assert!(!is_dark_png(&logo(3, [200, 200, 200, 255])));
    }

    #[test]
    fn coloured_logo_keeps_its_art_even_when_dark() {
        // Dark but saturated red: luminance 0.1, saturation 1.
        assert!(!is_dark_png(&logo(3, [90, 0, 0, 255])));
        assert!(!is_dark_png(&logo(3, [0, 0, 255, 255])));
    }

    #[test]
    fn logo_with_its_own_solid_box_is_left_alone() {
        // Fills 100% of the image: coverage is not under 90%.
        assert!(!is_dark_png(&logo(10, [0, 0, 0, 255])));
        // 90% exactly is still "boxed".
        assert!(!is_dark_png(&logo(9, [0, 0, 0, 255])));
        // 80% is a logo, not a box.
        assert!(is_dark_png(&logo(8, [0, 0, 0, 255])));
    }

    #[test]
    fn coverage_counts_alpha_so_faint_pixels_do_not_make_a_box() {
        // Everything painted black but only 50% opaque: coverage 0.5.
        let img = RgbaImage::from_pixel(10, 10, Rgba([0, 0, 0, 128]));
        assert!(is_dark_png(&png(img)));
    }

    #[test]
    fn grayscale_alpha_png_is_read() {
        let mut img = image::GrayAlphaImage::from_pixel(10, 10, LumaA([0, 0]));
        for x in 0..10 {
            img.put_pixel(x, 0, LumaA([10, 255]));
        }
        assert!(is_dark_png(&png(img)));
    }

    #[test]
    fn unreadable_or_empty_images_are_not_dark() {
        assert!(!is_dark_png(b""));
        assert!(!is_dark_png(b"not a png"));
        assert!(!is_dark_png(&logo(0, [0, 0, 0, 255]))); // fully transparent
        assert!(!is_dark_rgba(&[]));
        assert!(!is_dark_rgba(&[0, 0, 0])); // ragged
    }

    #[test]
    fn logo_url_uses_the_duotone_filter_only_for_dark_logos() {
        assert_eq!(
            logo_url("https://i.test/t/p/", "/a.png", false),
            "https://i.test/t/p/w500/a.png"
        );
        assert_eq!(
            logo_url("https://i.test/t/p", "/a.png", true),
            "https://i.test/t/p/w500_filter(duotone,ffffff,bababa)/a.png"
        );
    }

    #[test]
    fn company_search_needs_an_exact_name() {
        let hits = json!({ "results": [
            { "id": 1, "name": "Acme Films", "logo_path": "/x.png" },
            { "id": 2, "name": "ACME", "logo_path": "" },
        ]});
        assert_eq!(pick_company(&hits, "acme"), Some((2, "ACME".into(), None)));
        assert_eq!(
            pick_company(&hits, " Acme Films "),
            Some((1, "Acme Films".into(), Some("/x.png".into())))
        );
        assert_eq!(pick_company(&hits, "Acm"), None);
    }

    // ---- route -----------------------------------------------------------

    async fn configured(base: &MockServer) -> Harness {
        let api = format!("{}/3/", base.base_url());
        let images = format!("{}/img/", base.base_url());
        Harness::new_with(move |c| {
            c.tmdb_api_key = Some(Secret::new("fake-v3-key"));
            c.tmdb_base_url = api;
            c.tmdb_image_base_url = images;
        })
        .await
    }

    /// A movie or series with studio relations, optional TMDB id and rating.
    async fn title(
        h: &Harness,
        kind: db::MediaKind,
        name: &str,
        tmdb: i64,
        age: Option<i32>,
        studios: &[&str],
    ) {
        let external_ids = db::ExternalIds {
            tmdb: Some(tmdb),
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
            ..Default::default()
        };
        media
            .save(
                &h.ctx
                    .db,
            )
            .await
            .unwrap();
        let (mut rows, mut relations) = (Vec::new(), Vec::new());
        for studio in studios {
            let id = crate::common::stable_media_uuid(
                &db::MediaKind::Studio,
                &studio.to_lowercase(),
            );
            rows.push(db::Media {
                id,
                title: (*studio).into(),
                kind: db::MediaKind::Studio,
                ..Default::default()
            });
            relations.push(db::MediaRelation {
                left_media_id: media.id,
                right_media_id: id,
                ..Default::default()
            });
        }
        db::Media::upsert(
            &h.ctx
                .db,
            &rows,
        )
        .await
        .unwrap();
        db::MediaRelation::upsert(
            &h.ctx
                .db,
            &relations,
        )
        .await
        .unwrap();
    }

    fn names(body: &Value) -> Vec<(i64, String, String)> {
        body["companies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["id"]
                        .as_i64()
                        .unwrap(),
                    c["name"]
                        .as_str()
                        .unwrap()
                        .to_string(),
                    c["logoUrl"]
                        .as_str()
                        .unwrap()
                        .to_string(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn without_a_key_it_answers_not_configured_never_404() {
        let h = Harness::new().await;
        let resp = h
            .get(&h.token, "/Moonfin/Tmdb/StudioLogos")
            .await;
        resp.assert_status_ok();
        assert_eq!(
            resp.json::<Value>(),
            json!({
                "success": false,
                "error": "No TMDB API key configured.",
                "companies": []
            })
        );
    }

    #[tokio::test]
    async fn lists_library_studios_and_networks_with_white_logos_for_dark_ones() {
        let mock = MockServer::start();
        mock.mock(|when, then| {
            when.method(GET)
                .path("/3/search/company")
                .query_param("query", "Dark Studio");
            then.status(200)
                .json_body(json!({ "results": [
                    { "id": 501, "name": "Dark Studio", "logo_path": "/dark.png" }
                ]}));
        });
        mock.mock(|when, then| {
            when.method(GET)
                .path("/3/search/company")
                .query_param("query", "Bright Studio");
            then.status(200)
                .json_body(json!({ "results": [
                    { "id": 502, "name": "Bright Studio", "logo_path": "/bright.png" }
                ]}));
        });
        mock.mock(|when, then| {
            when.method(GET)
                .path("/3/search/company")
                .query_param("query", "Nobody");
            then.status(200)
                .json_body(json!({ "results": [] }));
        });
        mock.mock(|when, then| {
            when.method(GET)
                .path("/3/tv/6001");
            then.status(200)
                .json_body(json!({
                    "production_companies": [],
                    "networks": [ { "id": 501, "name": "Net", "logo_path": "/net.png" } ]
                }));
        });
        let dark = mock.mock(|when, then| {
            when.method(GET)
                .path("/img/w500/dark.png");
            then.status(200)
                .body(logo(3, [0, 0, 0, 255]));
        });
        mock.mock(|when, then| {
            when.method(GET)
                .path("/img/w500/bright.png");
            then.status(200)
                .body(logo(3, [255, 200, 0, 255]));
        });
        mock.mock(|when, then| {
            when.method(GET)
                .path("/img/w500/net.png");
            then.status(200)
                .body(logo(10, [0, 0, 0, 255]));
        });
        let h = configured(&mock).await;
        title(
            &h,
            db::MediaKind::Movie,
            "M1",
            6101,
            None,
            &["Dark Studio", "Bright Studio"],
        )
        .await;
        title(&h, db::MediaKind::Movie, "M2", 6102, None, &["Nobody"]).await;
        title(&h, db::MediaKind::Series, "S1", 6001, None, &[]).await;

        let images = format!("{}/img", mock.base_url());
        let body = h
            .get(&h.token, "/Moonfin/Tmdb/StudioLogos")
            .await
            .json::<Value>();
        assert_eq!(body["success"], true);
        assert_eq!(
            names(&body),
            vec![
                (
                    502,
                    "Bright Studio".to_string(),
                    format!("{images}/w500/bright.png")
                ),
                (
                    501,
                    "Dark Studio".to_string(),
                    format!("{images}/w500_filter(duotone,ffffff,bababa)/dark.png")
                ),
                // Network ids are negated; a solid-box logo is left alone.
                (-501, "Net".to_string(), format!("{images}/w500/net.png")),
            ]
        );
        assert_eq!(body["companies"][0]["hasLogo"], true);

        // A second call is all cache: nothing is looked up or downloaded again.
        let again = h
            .get(&h.token, "/Moonfin/Tmdb/StudioLogos")
            .await
            .json::<Value>();
        assert_eq!(again, body);
        dark.assert_hits(1);

        // The downloaded logo is shared with StudioImage.
        h.get(&h.token, "/Moonfin/Tmdb/StudioImage/501")
            .await
            .assert_status_ok();
        dark.assert_hits(1);
    }

    #[tokio::test]
    async fn only_lists_what_the_users_policy_lets_them_see() {
        let mock = MockServer::start();
        for (query, id, logo) in
            [("Kids Co", 701, "/k.png"), ("Adult Co", 702, "/a.png")]
        {
            mock.mock(|when, then| {
                when.method(GET)
                    .path("/3/search/company")
                    .query_param("query", query);
                then.status(200)
                    .json_body(json!({ "results": [
                        { "id": id, "name": query, "logo_path": logo }
                    ]}));
            });
        }
        for logo in ["/img/w500/k.png", "/img/w500/a.png"] {
            mock.mock(|when, then| {
                when.method(GET)
                    .path(logo);
                then.status(200)
                    .body(logo_png());
            });
        }
        let h = configured(&mock).await;
        let kid = h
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
        policy["MaxParentalRating"] = json!(13);
        h.post(&h.token, &format!("/Users/{id}/Policy"), &policy)
            .await
            .assert_status(http::StatusCode::NO_CONTENT);
        title(
            &h,
            db::MediaKind::Movie,
            "Mild",
            7101,
            Some(10),
            &["Kids Co"],
        )
        .await;
        title(
            &h,
            db::MediaKind::Movie,
            "Adult",
            7102,
            Some(17),
            &["Adult Co"],
        )
        .await;

        let kid_body = h
            .get(&kid, "/Moonfin/Tmdb/StudioLogos")
            .await
            .json::<Value>();
        assert_eq!(
            names(&kid_body)
                .into_iter()
                .map(|c| c.1)
                .collect::<Vec<_>>(),
            vec!["Kids Co"]
        );
        let admin_body = h
            .get(&h.token, "/Moonfin/Tmdb/StudioLogos")
            .await
            .json::<Value>();
        assert_eq!(
            names(&admin_body)
                .into_iter()
                .map(|c| c.1)
                .collect::<Vec<_>>(),
            vec!["Adult Co", "Kids Co"]
        );
    }

    fn logo_png() -> Vec<u8> {
        logo(3, [255, 255, 255, 255])
    }

    #[tokio::test]
    async fn oversized_logos_are_refused_and_retried_later() {
        let mock = MockServer::start();
        mock.mock(|when, then| {
            when.method(GET)
                .path("/3/search/company");
            then.status(200)
                .json_body(json!({ "results": [
                    { "id": 801, "name": "Big Co", "logo_path": "/big.png" }
                ]}));
        });
        mock.mock(|when, then| {
            when.method(GET)
                .path("/img/w500/big.png");
            then.status(200)
                .body(vec![0u8; MAX_LOGO_BYTES + 1]);
        });
        let h = configured(&mock).await;
        title(&h, db::MediaKind::Movie, "Big", 8101, None, &["Big Co"]).await;
        let body = h
            .get(&h.token, "/Moonfin/Tmdb/StudioLogos")
            .await
            .json::<Value>();
        // Still listed, as an ordinary (not white) logo.
        assert_eq!(names(&body).len(), 1);
        assert!(
            !names(&body)[0]
                .2
                .contains("duotone")
        );
        assert!(
            LOGOS
                .get::<Vec<u8>>("801")
                .is_none()
        );
    }
}
