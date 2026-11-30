-- Storage integrity scans: each stored original is re-hashed and compared
-- with the hash recorded at upload time.
CREATE TABLE integrity_scans (
    id serial PRIMARY KEY,
    -- running | completed | failed
    status varchar NOT NULL DEFAULT 'running',
    started_at timestamptz NOT NULL DEFAULT NOW(),
    finished_at timestamptz,
    -- Media files to check, and how many have been checked so far.
    total integer NOT NULL DEFAULT 0,
    checked integer NOT NULL DEFAULT 0,
    error text
);

-- At most one scan runs at a time.
CREATE UNIQUE INDEX integrity_scans_one_running ON integrity_scans ((true))
    WHERE status = 'running';

-- Problems found by a scan. Only the latest completed scan's are kept.
CREATE TABLE integrity_issues (
    id serial PRIMARY KEY,
    scan_id integer NOT NULL REFERENCES integrity_scans(id) ON DELETE CASCADE,
    user_id integer NOT NULL REFERENCES users(id),
    -- Null for orphans: files on disk that no media points to.
    media_id integer REFERENCES media(id) ON DELETE CASCADE,
    -- missing | corrupted | orphan
    kind varchar NOT NULL,
    path text NOT NULL,
    detail text,
    created_at timestamptz NOT NULL DEFAULT NOW()
);

CREATE INDEX integrity_issues_scan_user_idx ON integrity_issues (scan_id, user_id);
CREATE INDEX integrity_issues_media_idx ON integrity_issues (media_id)
    WHERE media_id IS NOT NULL;
