-- A 64-bit difference hash of each photo (of its upright thumbnail), for
-- finding near-identical photos. dhash_checked_at marks rows done, so the
-- background pass for photos stored earlier never repeats.
alter table media_metadata
    add column dhash bigint,
    add column dhash_checked_at timestamptz;

-- Pairs the user said are not the same photo, so they aren't suggested again.
create table similar_dismissals (
    user_id integer not null references users(id) on delete cascade,
    media_a integer not null references media(id) on delete cascade,
    media_b integer not null references media(id) on delete cascade,
    created_at timestamptz not null default now(),
    primary key (user_id, media_a, media_b),
    check (media_a < media_b)
);
