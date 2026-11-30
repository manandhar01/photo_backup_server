-- Speeds up duplicate detection at upload time.
CREATE INDEX IF NOT EXISTS media_metadata_hash_idx ON media_metadata (hash);
