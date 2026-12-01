-- What kind of photo or video it is (screenshot, panorama, slow-mo...),
-- reported by the phone or guessed from the file. Values are checked in
-- the app, so new kinds don't need a migration.
alter table media_metadata
    add column subtypes text[] not null default '{}',
    -- When the phone first sent its details; its favourite is applied once.
    add column phone_details_at timestamptz;

-- Same rule as DeviceDetailsService::guess_subtypes, for files already stored.
update media_metadata
set subtypes = case
    when original_filename ~* '^(screen[ _-]?recording|screenrecorder|rpreplay)' then array['screen_recording']
    when original_filename ~* '^(screen[ _-]?shot)'
      or (mime_type = 'image/png' and camera_make is null) then array['screenshot']
    else '{}'
end;

create index media_metadata_screenshots_idx on media_metadata (media_id)
    where subtypes && array['screenshot', 'screen_recording'];
