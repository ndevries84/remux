//! Moonfin After Hours mini-game leaderboards.

use anyhow::Result;
use sqlx::SqlitePool;
use strum_macros::{Display, EnumString};
use uuid::Uuid;

/// How many rows a board shows.
pub const BOARD_SIZE: i64 = 3;

/// Highest score a run may post.
pub const MAX_SCORE: u32 = 9_999_999;

/// The games that have a board; the wire id is the kebab-case name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Display, EnumString)]
#[strum(serialize_all = "kebab-case")]
pub enum MiniGame {
    BufferRun,
    FastForward,
    CableCrawl,
    CaseStack,
    PixelPurge,
}

/// A score known to be a whole number within `0..=MAX_SCORE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Score(u32);

impl Score {
    pub fn new(value: i64) -> Option<Self> {
        u32::try_from(value)
            .ok()
            .filter(|v| *v <= MAX_SCORE)
            .map(Self)
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

/// A row of a game's board.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BoardEntry {
    pub user_name: String,
    pub score: i64,
    /// Epoch milliseconds.
    pub achieved_at: i64,
}

impl MiniGame {
    /// The game's top rows, best first, earlier run first on a tie.
    pub async fn top(self, db: &SqlitePool) -> Result<Vec<BoardEntry>> {
        Ok(sqlx::query_as::<_, BoardEntry>(
            "SELECT user_name, score, achieved_at FROM moonfin_minigame_scores \
             WHERE game_id = ? ORDER BY score DESC, achieved_at ASC, user_id LIMIT ?",
        )
        .bind(self.to_string())
        .bind(BOARD_SIZE)
        .fetch_all(db)
        .await?)
    }

    /// Records a finished run and returns its 1-based place, or `None` when it
    /// isn't the user's new best or doesn't make the board.
    pub async fn submit(
        self,
        db: &SqlitePool,
        user_id: Uuid,
        user_name: &str,
        score: Score,
        now_ms: i64,
    ) -> Result<Option<u32>> {
        let game = self.to_string();
        let score = i64::from(score.get());
        let mut tx = db
            .begin()
            .await?;
        let best: Option<i64> = sqlx::query_scalar(
            "SELECT score FROM moonfin_minigame_scores WHERE game_id = ? AND user_id = ?",
        )
        .bind(&game)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
        if best.is_some_and(|b| b >= score) {
            return Ok(None);
        }
        sqlx::query(
            "INSERT INTO moonfin_minigame_scores (game_id, user_id, user_name, score, achieved_at) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT(game_id, user_id) DO UPDATE SET \
             user_name = excluded.user_name, score = excluded.score, achieved_at = excluded.achieved_at",
        )
        .bind(&game)
        .bind(user_id)
        .bind(user_name)
        .bind(score)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;
        let ahead: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM moonfin_minigame_scores WHERE game_id = ? AND user_id != ? \
             AND (score > ? OR (score = ? AND achieved_at <= ?))",
        )
        .bind(&game)
        .bind(user_id)
        .bind(score)
        .bind(score)
        .bind(now_ms)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit()
            .await?;
        let rank = ahead + 1;
        Ok((rank <= BOARD_SIZE).then_some(rank as u32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_ids_round_trip_in_kebab_case() {
        for id in [
            "buffer-run",
            "fast-forward",
            "cable-crawl",
            "case-stack",
            "pixel-purge",
        ] {
            assert_eq!(
                id.parse::<MiniGame>()
                    .unwrap()
                    .to_string(),
                id
            );
        }
        assert!(
            "Buffer-Run"
                .parse::<MiniGame>()
                .is_err()
        );
        assert!(
            "tetris"
                .parse::<MiniGame>()
                .is_err()
        );
    }

    #[test]
    fn score_bounds() {
        assert!(Score::new(0).is_some());
        assert!(Score::new(9_999_999).is_some());
        assert!(Score::new(10_000_000).is_none());
        assert!(Score::new(-1).is_none());
    }
}
