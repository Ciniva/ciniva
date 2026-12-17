-- Progress belongs to a user. What was recorded before (shared by everyone) is copied to every existing user.
CREATE TABLE progress_new (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    position_ms INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    watched INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (user_id, file_id)
);
INSERT INTO progress_new (user_id, file_id, position_ms, duration_ms, watched, updated_at)
    SELECT u.id, p.file_id, p.position_ms, p.duration_ms, p.watched, p.updated_at FROM progress p CROSS JOIN users u;
DROP TABLE progress;
ALTER TABLE progress_new RENAME TO progress;
CREATE INDEX progress_file ON progress (file_id);
