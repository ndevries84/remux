-- Moonfin After Hours mini-game leaderboards (GET/POST
-- /Moonfin/MiniGames/{gameId}/Scores). Shared by everyone on the server.
--
-- One row per user per game holding that user's best run, so one person can't
-- hold several spots. Only the top 3 are ever served; a tie goes to the run
-- that got there first (smaller achieved_at).
CREATE TABLE moonfin_minigame_scores (
    game_id     TEXT    NOT NULL,
    user_id     BLOB    NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    user_name   TEXT    NOT NULL,
    score       INTEGER NOT NULL,
    -- epoch milliseconds
    achieved_at INTEGER NOT NULL,
    PRIMARY KEY (game_id, user_id)
);
CREATE INDEX idx_moonfin_minigame_scores_board
    ON moonfin_minigame_scores(game_id, score DESC, achieved_at ASC);
