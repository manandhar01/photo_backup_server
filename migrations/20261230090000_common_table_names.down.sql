ALTER TABLE ended_tokens RENAME TO refresh_tokens;

ALTER TABLE sys_users RENAME COLUMN password_hash TO password;
ALTER TABLE sys_users RENAME TO users;
