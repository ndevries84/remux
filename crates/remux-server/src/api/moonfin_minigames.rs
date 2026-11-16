//! Moonfin After Hours mini-game leaderboards
//! (`GET|POST /Moonfin/MiniGames/{gameId}/Scores`).
//!
//! Follows Moonbase's `MiniGamesController`: the top 3 of each game, shared by
//! everyone on the server, one best row per user. `GET` lists the board;
//! `POST {"score": n}` records a run and answers `{"rank": 1..3}` or
//! `{"rank": null}` when it is not the caller's new best or misses the board.
//! Unknown games are `404`, a score that is not a whole number from 0 to
//! 9,999,999 is `400`.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, SecondsFormat};
use remux_macros::{get, post};
use serde::Serialize;
use serde_json::Value;

use super::{
    moonfin_admin::json_error,
    moonfin_settings::{internal_error, now_ms},
};
use crate::{
    AppState,
    db::{
        auth::AuthSession,
        minigame::{BoardEntry, MAX_SCORE, MiniGame, Score},
    },
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoardRow {
    user_name: String,
    score: i64,
    at: String,
}

impl From<BoardEntry> for BoardRow {
    fn from(e: BoardEntry) -> Self {
        Self {
            user_name: e.user_name,
            score: e.score,
            at: DateTime::from_timestamp_millis(e.achieved_at)
                .unwrap_or_default()
                .to_rfc3339_opts(SecondsFormat::Secs, true),
        }
    }
}

#[derive(Serialize)]
struct Rank {
    rank: Option<u32>,
}

fn no_such_game() -> Response {
    json_error(StatusCode::NOT_FOUND, "There is no such game")
}

/// The `score` of a body like `{"score": 18420}` (key matched
/// case-insensitively, as ASP.NET does), if it is a whole number in range.
fn read_score(body: &[u8]) -> Option<Score> {
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) else {
        return None;
    };
    let (_, value) = map
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("score"))?;
    let Value::Number(n) = value else {
        return None;
    };
    let whole = match n.as_i64() {
        Some(i) => i,
        None => {
            let f = n.as_f64()?;
            if f.fract() != 0.0 || !(0.0..=f64::from(MAX_SCORE)).contains(&f) {
                return None;
            }
            f as i64
        }
    };
    Score::new(whole)
}

#[get("/moonfin/minigames/{game_id}/scores")]
pub async fn moonfin_minigames_scores(
    State(state): State<AppState>,
    _session: AuthSession,
    Path(game_id): Path<String>,
) -> Response {
    let Ok(game) = game_id.parse::<MiniGame>() else {
        return no_such_game();
    };
    match game
        .top(
            &state
                .ctx
                .db,
        )
        .await
    {
        Ok(rows) => Json(
            rows.into_iter()
                .map(BoardRow::from)
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => internal_error(e),
    }
}

#[post("/moonfin/minigames/{game_id}/scores")]
pub async fn moonfin_minigames_post_score(
    State(state): State<AppState>,
    session: AuthSession,
    Path(game_id): Path<String>,
    body: Bytes,
) -> Response {
    let Ok(game) = game_id.parse::<MiniGame>() else {
        return no_such_game();
    };
    let Some(score) = read_score(&body) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "The score must be a whole number from 0 to 9,999,999",
        );
    };
    match game
        .submit(
            &state
                .ctx
                .db,
            session
                .user
                .id,
            &session
                .user
                .username,
            score,
            now_ms(),
        )
        .await
    {
        Ok(rank) => Json(Rank { rank }).into_response(),
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::moonfin_test_support::Harness;
    use serde_json::json;

    const BR: &str = "/Moonfin/MiniGames/buffer-run/Scores";

    #[test]
    fn score_parsing() {
        assert_eq!(read_score(br#"{"score": 5}"#).map(Score::get), Some(5));
        assert_eq!(read_score(br#"{"Score": 5.0}"#).map(Score::get), Some(5));
        assert_eq!(
            read_score(br#"{"SCORE": 9999999}"#).map(Score::get),
            Some(9_999_999)
        );
        for bad in [
            &br#"{"score": 10000000}"#[..],
            br#"{"score": -1}"#,
            br#"{"score": 1.5}"#,
            br#"{"score": "5"}"#,
            br#"{"score": null}"#,
            br#"{}"#,
            br#"[1]"#,
            b"nope",
            b"",
        ] {
            assert!(
                read_score(bad).is_none(),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[tokio::test]
    async fn empty_board_then_ranked_runs() {
        let h = Harness::new().await;
        let other = h
            .second_user()
            .await;

        let r = h
            .get(&h.token, BR)
            .await;
        r.assert_status_ok();
        assert_eq!(r.json::<Value>(), json!([]));

        let r = h
            .post(&h.token, BR, &json!({ "score": 100 }))
            .await;
        r.assert_status_ok();
        assert_eq!(r.json::<Value>(), json!({ "rank": 1 }));

        // A lower or equal run is not a new best.
        for s in [50, 100] {
            let r = h
                .post(&h.token, BR, &json!({ "score": s }))
                .await;
            assert_eq!(r.json::<Value>(), json!({ "rank": null }));
        }

        // A tie with another user goes to whoever got there first.
        let r = h
            .post(&other, BR, &json!({ "Score": 100 }))
            .await;
        r.assert_status_ok();
        assert_eq!(r.json::<Value>(), json!({ "rank": 2 }));

        let r = h
            .post(&other, BR, &json!({ "score": 250 }))
            .await;
        assert_eq!(r.json::<Value>(), json!({ "rank": 1 }));

        let board = h
            .get(&other, BR)
            .await
            .json::<Value>();
        let rows = board
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["userName"], "second");
        assert_eq!(rows[0]["score"], 250);
        assert_eq!(rows[1]["score"], 100);
        let at = rows[0]["at"]
            .as_str()
            .unwrap();
        assert!(at.ends_with('Z') && at.len() == 20, "{at}");
    }

    #[tokio::test]
    async fn board_is_capped_at_three() {
        let h = Harness::new().await;
        let mut tokens = vec![
            h.token
                .clone(),
        ];
        for name in ["u1", "u2", "u3"] {
            h.post(
                &h.token,
                "/Users/New",
                &json!({ "Name": name, "Password": "pw" }),
            )
            .await;
            tokens.push(
                h.login(name, "pw")
                    .await,
            );
        }
        let mut ranks = vec![];
        for (t, s) in tokens
            .iter()
            .zip([40, 30, 20, 10])
        {
            let r = h
                .post(t, BR, &json!({ "score": s }))
                .await;
            ranks.push(r.json::<Value>()["rank"].clone());
        }
        // The fourth run misses the board.
        assert_eq!(ranks, [json!(1), json!(2), json!(3), Value::Null]);
        let board = h
            .get(&h.token, BR)
            .await
            .json::<Value>();
        let scores: Vec<_> = board
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                r["score"]
                    .as_i64()
                    .unwrap()
            })
            .collect();
        assert_eq!(scores, [40, 30, 20]);
    }

    #[tokio::test]
    async fn boards_are_per_game_and_unknown_games_404() {
        let h = Harness::new().await;
        h.post(&h.token, BR, &json!({ "score": 7 }))
            .await;
        let other_game = h
            .get(&h.token, "/Moonfin/MiniGames/pixel-purge/Scores")
            .await;
        assert_eq!(other_game.json::<Value>(), json!([]));

        let r = h
            .get(&h.token, "/Moonfin/MiniGames/tetris/Scores")
            .await;
        assert_eq!(r.status_code(), 404);
        assert_eq!(
            r.json::<Value>(),
            json!({ "error": "There is no such game" })
        );
        let r = h
            .post(
                &h.token,
                "/Moonfin/MiniGames/Buffer-Run/Scores",
                &json!({ "score": 1 }),
            )
            .await;
        assert_eq!(r.status_code(), 404);
    }

    #[tokio::test]
    async fn invalid_scores_are_rejected() {
        let h = Harness::new().await;
        for body in [
            json!({ "score": 10_000_000 }),
            json!({ "score": -1 }),
            json!({ "score": 1.5 }),
            json!({ "score": "9" }),
            json!({}),
        ] {
            let r = h
                .post(&h.token, BR, &body)
                .await;
            assert_eq!(r.status_code(), 400, "{body}");
            assert_eq!(
                r.json::<Value>(),
                json!({ "error": "The score must be a whole number from 0 to 9,999,999" })
            );
        }
        let r = h
            .post(&h.token, BR, &json!({ "score": 9_999_999 }))
            .await;
        assert_eq!(r.json::<Value>(), json!({ "rank": 1 }));
    }

    #[tokio::test]
    async fn requires_a_signed_in_user() {
        let h = Harness::new().await;
        assert_eq!(
            h.server
                .get(BR)
                .await
                .status_code(),
            401
        );
        assert_eq!(
            h.server
                .post(BR)
                .json(&json!({ "score": 1 }))
                .await
                .status_code(),
            401
        );
    }
}
