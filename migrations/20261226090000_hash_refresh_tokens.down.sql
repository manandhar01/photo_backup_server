-- The tokens themselves can't be brought back from their hashes: without them, used tokens would
-- work again until they expire.
COMMENT ON COLUMN refresh_tokens.token_hash IS NULL;

DROP INDEX refresh_tokens_expires_at_idx;

ALTER TABLE refresh_tokens RENAME COLUMN token_hash TO refresh_token;
