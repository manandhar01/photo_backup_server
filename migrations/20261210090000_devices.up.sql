-- Phones that back up with the app, and how their backups are going, so
-- the admin can see when one has stopped.
create table devices (
    id serial primary key,
    user_id integer not null references users(id) on delete cascade,
    -- Random id the app makes on first run.
    device_key varchar(64) not null,
    name varchar(100) not null,
    -- ios | android
    platform varchar(20) not null,
    app_version varchar(40),
    -- Last report of any kind.
    last_seen_at timestamptz not null default now(),
    -- Last backup attempt, whatever its outcome.
    last_attempt_at timestamptz,
    -- Last time everything on the phone was backed up.
    last_complete_at timestamptz,
    -- Why the last attempt didn't finish (signed out, no Wi-Fi, …); null if it did.
    last_error text,
    -- Photos and videos backed up, out of those in the backup scope.
    backed_up integer,
    total integer,
    created_at timestamptz not null default now(),
    unique (user_id, device_key)
);
