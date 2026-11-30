-- A used refresh token is recorded once; the unique index makes reuse detection atomic.
DELETE FROM refresh_tokens a
USING refresh_tokens b
WHERE a.refresh_token = b.refresh_token
  AND a.id > b.id;

CREATE UNIQUE INDEX IF NOT EXISTS refresh_tokens_refresh_token_key ON refresh_tokens (refresh_token);
