DROP TABLE IF EXISTS album_media;
DROP TABLE IF EXISTS albums;
DROP INDEX IF EXISTS media_favorites_idx;
ALTER TABLE media DROP COLUMN IF EXISTS favorited_at;
