DROP TABLE sys_email_outbox;
DROP TABLE sys_email_codes;
DROP TABLE sys_password_resets;

ALTER TABLE sys_users
    DROP COLUMN session_version,
    DROP COLUMN email_verified_at,
    DROP COLUMN google_sub,
    DROP COLUMN google_email;
