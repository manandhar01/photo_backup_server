DROP INDEX IF EXISTS media_trash_idx;
ALTER TABLE media DROP COLUMN IF EXISTS trashed_at;
