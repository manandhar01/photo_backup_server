-- A clockwise turn the user applied on top of the file's own orientation.
-- The original is never rewritten; thumbnails and previews follow this.
alter table media
    add column rotation smallint not null default 0
    constraint media_rotation_check check (rotation in (0, 90, 180, 270));
