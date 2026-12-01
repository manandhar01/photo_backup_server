drop index if exists media_metadata_screenshots_idx;

alter table media_metadata
    drop column phone_details_at,
    drop column subtypes;
