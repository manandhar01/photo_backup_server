-- Media in the trash: hidden from the library but still restorable.
-- deleted_at keeps meaning "permanently deleted" (row kept, files removed).
ALTER TABLE media ADD COLUMN trashed_at timestamptz;

CREATE INDEX media_trash_idx ON media (user_id, trashed_at)
    WHERE trashed_at IS NOT NULL AND deleted_at IS NULL;
