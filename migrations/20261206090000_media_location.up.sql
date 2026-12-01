-- Where a photo or video was taken, from EXIF GPS or a video's location tag.
alter table media_metadata
    add column latitude double precision,
    add column longitude double precision,
    -- When the file was last read for a location (found or not). Uploads
    -- set it; rows from before this migration are read by a background pass.
    add column location_checked_at timestamptz;

create index media_metadata_located_idx on media_metadata (media_id)
    where latitude is not null and deleted_at is null;
