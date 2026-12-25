-- The tokens that no longer work, by SHA-256: a copy of the database must not hold anything
-- that could be used to sign in.
ALTER TABLE refresh_tokens RENAME COLUMN refresh_token TO token_hash;

UPDATE refresh_tokens
SET token_hash = encode(sha256(convert_to(token_hash, 'UTF8')), 'hex');

CREATE INDEX refresh_tokens_expires_at_idx ON refresh_tokens (expires_at);

COMMENT ON COLUMN refresh_tokens.token_hash IS
    'SHA-256 of a refresh token that was replaced, or of "sign-in:" and the id of a sign-in that was logged out';
