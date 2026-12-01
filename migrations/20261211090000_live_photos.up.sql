-- Live Photos: an iPhone still and its short clip are uploaded as two files
-- that share Apple's content identifier. Once both are in, they're linked
-- both ways: the photo knows its clip (to play it), and the clip knows its
-- photo (so it's hidden from the library and follows the photo to the trash).
alter table media_metadata add column content_identifier text;
create index media_metadata_content_identifier on media_metadata (content_identifier)
    where content_identifier is not null;

alter table media
    add column live_video_id integer references media(id) on delete set null,
    add column live_photo_id integer references media(id) on delete set null;
create index media_live_photo_id on media (live_photo_id) where live_photo_id is not null;
