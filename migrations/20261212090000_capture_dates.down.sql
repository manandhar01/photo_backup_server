drop index if exists media_metadata_dates_unchecked_idx;

-- Back to the camera's clock time, the closest match to the old meaning.
alter table media_metadata
    alter column taken_at type timestamp
        using coalesce(taken_at_local, taken_at at time zone 'UTC');

alter table media_metadata
    drop column lens_model,
    drop column exposure_time,
    drop column iso,
    drop column dates_checked_at,
    drop column file_modified_at,
    drop column phone_taken_at,
    drop column taken_at_source,
    drop column taken_at_local;
