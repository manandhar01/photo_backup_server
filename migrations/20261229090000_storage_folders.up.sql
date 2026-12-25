-- The folders the server has set up (`uploads`, `backups`). Each holds a small file with the same
-- marker: when that is missing, the folder's disk isn't there, and the server leaves it alone.
CREATE TABLE storage_folders (
    name varchar PRIMARY KEY,
    marker varchar NOT NULL,
    set_up_at timestamptz NOT NULL DEFAULT NOW()
);
