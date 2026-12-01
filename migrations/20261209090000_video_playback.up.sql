-- How a video plays in browsers. NULL: not looked at yet (the background
-- converter picks these up). 'original': the stored file plays as it is.
-- 'converted': a browser-friendly H.264/AAC MP4 copy is stored next to the
-- previews. 'failed': it could not be converted; the original is served.
alter table media_metadata
    add column playback text
    constraint media_metadata_playback_check
        check (playback in ('original', 'converted', 'failed'));
