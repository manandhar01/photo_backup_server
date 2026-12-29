-- The names that tables like these have in all apps built on mainstay. The rows stay as they are.
ALTER TABLE users RENAME TO sys_users;
ALTER TABLE sys_users RENAME COLUMN password TO password_hash;

-- It never held the tokens that work, only those that no longer do.
ALTER TABLE refresh_tokens RENAME TO ended_tokens;
