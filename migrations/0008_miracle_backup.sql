-- Miracle's backup folder. `apps.backup_dir` is only set when the portal could
-- not tell the folder from the program and an administrator picked it.
ALTER TABLE apps ADD COLUMN backup_dir TEXT;
-- Which account was let into which backup folder (by SID, so the entry can be
-- removed even after the account is deleted).
CREATE TABLE backup_grants (
    account TEXT NOT NULL,
    sid     TEXT NOT NULL,
    folder  TEXT NOT NULL COLLATE NOCASE,
    PRIMARY KEY (sid, folder)
);
