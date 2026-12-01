-- The thumbnail's size, which is the item's shape as shown: upright and
-- with the user's rotation. Lets the web lay tiles out at their real shape
-- before any image loads. Null until the thumbnail exists.
alter table media_metadata
    add column thumb_width integer,
    add column thumb_height integer;
