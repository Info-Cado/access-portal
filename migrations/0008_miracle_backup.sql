-- Miracle's backup folder. `apps.backup_dir` is only set when the portal could
-- not tell the folder from the program and an administrator picked it.
ALTER TABLE apps ADD COLUMN backup_dir TEXT;
-- The folders the portal closed, with the permissions each had before (SDDL),
-- so they can be put back.
CREATE TABLE backup_folders (
    folder   TEXT NOT NULL PRIMARY KEY COLLATE NOCASE,
    original TEXT NOT NULL
);
-- What was inside such a folder with permissions of its own that the portal
-- replaced, so those can be put back too.
CREATE TABLE backup_children (
    folder   TEXT NOT NULL COLLATE NOCASE,
    path     TEXT NOT NULL PRIMARY KEY COLLATE NOCASE,
    original TEXT NOT NULL,
    -- Which file it was: the disk's serial number and the file's number on it.
    volume   INTEGER NOT NULL,
    file     INTEGER NOT NULL
);
-- Which account was let into which backup folder (by SID, so the entry can be
-- removed even after the account is deleted).
CREATE TABLE backup_grants (
    account TEXT NOT NULL,
    sid     TEXT NOT NULL,
    folder  TEXT NOT NULL COLLATE NOCASE,
    PRIMARY KEY (sid, folder)
);
