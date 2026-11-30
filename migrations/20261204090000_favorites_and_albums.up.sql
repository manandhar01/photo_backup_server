-- Favourites: set while the media is a favourite.
ALTER TABLE media ADD COLUMN favorited_at timestamptz;

CREATE INDEX media_favorites_idx ON media (user_id)
    WHERE favorited_at IS NOT NULL AND deleted_at IS NULL;

-- Albums group a user's media. Deleting an album never deletes media.
CREATE TABLE albums (
    id serial PRIMARY KEY,
    uuid uuid NOT NULL DEFAULT uuid_generate_v4(),
    user_id integer NOT NULL REFERENCES users(id),
    name varchar NOT NULL,
    -- Chosen cover; when null (or no longer in the album) the newest item is used.
    cover_media_id integer REFERENCES media(id) ON DELETE SET NULL,
    created_at timestamptz NOT NULL DEFAULT NOW(),
    updated_at timestamptz NOT NULL DEFAULT NOW(),
    created_by integer REFERENCES users(id),
    updated_by integer REFERENCES users(id)
);

CREATE INDEX albums_user_idx ON albums (user_id);

CREATE TABLE album_media (
    album_id integer NOT NULL REFERENCES albums(id) ON DELETE CASCADE,
    media_id integer NOT NULL REFERENCES media(id) ON DELETE CASCADE,
    added_at timestamptz NOT NULL DEFAULT NOW(),
    PRIMARY KEY (album_id, media_id)
);

CREATE INDEX album_media_media_idx ON album_media (media_id);
