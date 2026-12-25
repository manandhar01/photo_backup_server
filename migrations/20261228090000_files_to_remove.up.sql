-- Media deleted for good whose files are still on disk. Written together with the deletion, and
-- removed once the files are gone, so a server that stops in between carries on later.
CREATE TABLE files_to_remove (
    media_id integer PRIMARY KEY REFERENCES media(id) ON DELETE CASCADE
);

-- Files that earlier versions left behind. Those already gone are simply crossed off.
INSERT INTO files_to_remove (media_id)
SELECT id FROM media WHERE deleted_at IS NOT NULL;

-- Before removing a file: is it in use?
CREATE INDEX media_filename_idx ON media (user_id, filename) WHERE deleted_at IS NULL;
