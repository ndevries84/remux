//! The named discover charts of Moonfin custom rows (Moonbase 3.1.1,
//! `shared/Tmdb/TmdbDiscoverCharts.cs`): the `tmdb_discover` row types, which
//! TMDB queries they stand for, and the region the `justwatch` row reads.
//!
//! Every app asks for a chart by name (`provider_netflix`, `anime`, ...) so
//! the filters, dates and region live here and nowhere else.

use chrono::{Duration, NaiveDate};

/// The streaming services behind a `provider_<name>` chart, as TMDB watch
/// provider ids. A service can sit under more than one id across regions,
/// and TMDB reads a pipe as "or".
fn provider_ids(name: &str) -> Option<&'static str> {
    match name {
        "netflix" => Some("8"),
        "prime_video" => Some("9|119"),
        "disney_plus" => Some("337"),
        "hbo_max" => Some("1899|384"),
        "apple_tv" => Some("350"),
        "paramount_plus" => Some("531|2303"),
        _ => None,
    }
}

/// The two-letter region an app sent, upper-cased, or `US` when it sent none
/// or something else.
pub(crate) fn region(raw: Option<&str>) -> String {
    match raw
        .map(str::trim)
        .filter(|r| {
            r.len() == 2
                && r.bytes()
                    .all(|b| b.is_ascii_alphabetic())
        }) {
        Some(r) => r.to_ascii_uppercase(),
        None => "US".into(),
    }
}

/// The country MDBList's JustWatch charts cover for a region, or `US` for the
/// rest. `UK` is the one alias of a covered country.
pub(crate) fn justwatch_country(raw: Option<&str>) -> &'static str {
    match region(raw).as_str() {
        "US" => "US",
        "GB" | "UK" => "GB",
        "CA" => "CA",
        "AU" => "AU",
        "DE" => "DE",
        _ => "US",
    }
}

/// The TMDB paths (each with its query) behind a chart, or `None` for a name
/// this server does not know. A streaming service's chart reads its movies
/// and its shows, which the caller merges by popularity.
pub(crate) fn paths(
    name: &str,
    region_param: Option<&str>,
    today: NaiveDate,
) -> Option<Vec<String>> {
    let region = region(region_param);
    if let Some(ids) = name
        .strip_prefix("provider_")
        .and_then(provider_ids)
    {
        let query = format!(
            "with_watch_providers={ids}&watch_region={region}&with_watch_monetization_types=flatrate&sort_by=popularity.desc"
        );
        return Some(vec![
            format!("discover/movie?{query}"),
            format!("discover/tv?{query}"),
        ]);
    }
    let day = |d: NaiveDate| d.format("%Y-%m-%d");
    let path = match name {
        "korean_dramas" => {
            "discover/tv?with_original_language=ko&with_genres=18&sort_by=popularity.desc".to_string()
        }
        "anime" => {
            "discover/tv?with_original_language=ja&with_genres=16&sort_by=popularity.desc".to_string()
        }
        "new_digital_movies" => format!(
            "discover/movie?with_release_type=4&region={region}&release_date.gte={}&release_date.lte={}&sort_by=popularity.desc",
            day(today - Duration::days(60)),
            day(today)
        ),
        "hidden_gems" => "discover/movie?vote_average.gte=7.5&vote_count.gte=300&vote_count.lte=2000&without_genres=99,10770&sort_by=vote_average.desc".to_string(),
        _ => return None,
    };
    Some(vec![path])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 6, 15).unwrap()
    }

    #[test]
    fn a_service_chart_reads_movies_and_shows_for_the_region() {
        let p = paths("provider_hbo_max", Some("gb"), today()).unwrap();
        assert_eq!(p.len(), 2);
        assert!(p[0].starts_with("discover/movie?"));
        assert!(p[1].starts_with("discover/tv?"));
        for path in &p {
            assert!(path.contains("with_watch_providers=1899|384"));
            assert!(path.contains("watch_region=GB"));
            assert!(path.contains("with_watch_monetization_types=flatrate"));
            assert!(path.contains("sort_by=popularity.desc"));
        }
    }

    #[test]
    fn every_service_has_its_provider_ids() {
        for (name, ids) in [
            ("netflix", "8"),
            ("prime_video", "9|119"),
            ("disney_plus", "337"),
            ("apple_tv", "350"),
            ("paramount_plus", "531|2303"),
        ] {
            let p = paths(&format!("provider_{name}"), None, today()).unwrap();
            assert!(p[0].contains(&format!("with_watch_providers={ids}&")));
            assert!(p[0].contains("watch_region=US"));
        }
        assert!(paths("provider_hulu", None, today()).is_none());
    }

    #[test]
    fn new_digital_releases_span_the_last_sixty_days() {
        let p = paths("new_digital_movies", None, today()).unwrap();
        assert_eq!(
            p,
            vec![
                "discover/movie?with_release_type=4&region=US&release_date.gte=2026-04-16&release_date.lte=2026-06-15&sort_by=popularity.desc"
            ]
        );
    }

    #[test]
    fn fixed_charts_do_not_depend_on_the_region() {
        for name in ["korean_dramas", "anime", "hidden_gems"] {
            assert_eq!(paths(name, Some("DE"), today()), paths(name, None, today()));
        }
        assert_eq!(
            paths("anime", None, today()).unwrap(),
            vec![
                "discover/tv?with_original_language=ja&with_genres=16&sort_by=popularity.desc"
            ]
        );
        assert_eq!(
            paths("korean_dramas", None, today()).unwrap(),
            vec![
                "discover/tv?with_original_language=ko&with_genres=18&sort_by=popularity.desc"
            ]
        );
        assert_eq!(
            paths("hidden_gems", None, today()).unwrap(),
            vec![
                "discover/movie?vote_average.gte=7.5&vote_count.gte=300&vote_count.lte=2000&without_genres=99,10770&sort_by=vote_average.desc"
            ]
        );
    }

    #[test]
    fn unknown_charts_have_no_path() {
        for name in ["", "popular", "provider_", "Anime"] {
            assert!(paths(name, Some("US"), today()).is_none(), "{name}");
        }
    }

    #[test]
    fn a_region_must_be_two_letters() {
        assert_eq!(region(Some("USA&x=1")), "US");
        assert_eq!(region(Some(" de ")), "DE");
        assert_eq!(region(Some("1a")), "US");
        assert_eq!(region(Some("")), "US");
        assert_eq!(region(None), "US");
    }

    #[test]
    fn justwatch_covers_five_countries_and_falls_back_to_the_us() {
        for (raw, country) in [
            (Some("gb"), "GB"),
            (Some("UK"), "GB"),
            (Some("CA"), "CA"),
            (Some("au"), "AU"),
            (Some("DE"), "DE"),
            (Some("FR"), "US"),
            (Some("nonsense"), "US"),
            (None, "US"),
        ] {
            assert_eq!(justwatch_country(raw), country, "{raw:?}");
        }
    }
}
