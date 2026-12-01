drop index if exists media_metadata_located_idx;

alter table media_metadata
    drop column location_checked_at,
    drop column longitude,
    drop column latitude;
