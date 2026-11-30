-- Copies of the database and uploaded files to BACKUP_DIR.
CREATE TABLE backup_runs (
    id serial PRIMARY KEY,
    -- running | completed | failed
    status varchar NOT NULL DEFAULT 'running',
    started_at timestamptz NOT NULL DEFAULT NOW(),
    finished_at timestamptz,
    -- Files copied (new or changed), their total size, and files moved out
    -- of the backup because they left the upload folder.
    files_copied integer NOT NULL DEFAULT 0,
    bytes_copied bigint NOT NULL DEFAULT 0,
    files_removed integer NOT NULL DEFAULT 0,
    error text
);

-- At most one backup runs at a time.
CREATE UNIQUE INDEX backup_runs_one_running ON backup_runs ((true))
    WHERE status = 'running';
