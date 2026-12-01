-- Capture dates: one real moment for sorting, plus the clock time where it
-- was taken for showing, grouping and "On this day", and where it came from.
--
-- taken_at used to hold the camera's clock time for photos and UTC for videos,
-- and was sorted as UTC. Converting it as UTC keeps today's order until the
-- backfill (dates_checked_at is null) reads every file again.
alter table media_metadata
    alter column taken_at type timestamptz using taken_at at time zone 'UTC',
    add column taken_at_local timestamp,
    add column taken_at_source text
        constraint media_metadata_taken_at_source_check
        check (taken_at_source in ('exif', 'exif_local', 'video', 'phone', 'filename', 'browser')),
    -- Raw dates reported by the phone's library and the browser, kept so the
    -- date can be worked out again.
    add column phone_taken_at timestamptz,
    add column file_modified_at timestamptz,
    add column dates_checked_at timestamptz,
    add column iso integer,
    add column exposure_time text,
    add column lens_model text;

update media_metadata set taken_at_local = taken_at at time zone 'UTC';

create index media_metadata_dates_unchecked_idx on media_metadata (media_id)
    where dates_checked_at is null;
