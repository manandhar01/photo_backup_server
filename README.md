# photo_backup_server

A photo and video backup server written in Rust. It handles accounts, chunked uploads and
downloads, media metadata, thumbnails, and video streaming over a JSON API.

## Features

- **Auth**: registration and login with bcrypt-hashed passwords, JWT access tokens, refresh
  tokens, and login activity tracking
- **Uploads and downloads**: chunked transfers, so large files don't need a single request
- **Metadata**: EXIF data for photos and ffprobe data for videos
- **iPhone formats**: HEIC photos get thumbnails and a JPEG preview for browsers that can't
  show HEIC (needs ffmpeg 7.1+). HEVC `.mov` videos get metadata and thumbnails. EXIF
  orientation is applied, so portrait shots aren't sideways.
- **Duplicate detection**: re-uploading a file you already have stores nothing new
- **Trash**: deleted media goes to a trash and can be restored for 30 days (configurable)
  before it is deleted for good
- **Favourites and albums**: mark favourites, and group media into albums. Deleting an album
  never deletes its photos
- **Integrity checks**: a weekly scan (configurable) re-hashes every stored original and
  reports files that are missing, damaged, or not part of any library. Uploading a damaged
  file again repairs it in place
- **Low-disk protection**: uploads are refused with `507` before the disk fills up
- **Thumbnails**: WebP thumbnails for photos and videos, generated at upload and regenerated on
  request if missing. Videos get an animated preview when ffmpeg is built with `libwebp`,
  otherwise a still frame
- **Streaming**: stream videos instead of downloading them in full
- **Paginated listing** of each user's media

## Stack

Rust · [Axum](https://github.com/tokio-rs/axum) · Tokio · [SQLx](https://github.com/launchbadge/sqlx) ·
PostgreSQL · jsonwebtoken · ffmpeg

## API

| Method | Route | Description |
| --- | --- | --- |
| `POST` | `/auth/register` | Create an account |
| `POST` | `/auth/login` | Log in and receive tokens |
| `POST` | `/auth/refresh-tokens` | Exchange a refresh token for new tokens |
| `POST` | `/auth/logout` | Revoke the refresh token sent as the bearer token (`204`) |
| `GET` | `/auth/verify` | Check an access token |
| `GET` | `/user/self` | Current user |
| `POST` | `/media` | Upload a chunk (multipart: `fileName`, `chunkNumber`, `totalChunks`, `chunk`, optional `uploadId`) |
| `POST` | `/media/list` | List media with pagination |
| `POST` | `/media/check-hashes` | Which files are already backed up: `{"hashes": [sha256…]}` (≤ 500, lowercase hex) returns `{"existing": [{"hash", "media_id"}]}` |
| `GET` | `/media/{id}` | Media details and metadata |
| `DELETE` | `/media/{id}` | Move media to the trash (`204`). Files are kept until it is deleted for good |
| `POST` | `/media/{id}/favorite` | Mark as a favourite (`204`, idempotent) |
| `DELETE` | `/media/{id}/favorite` | Unmark as a favourite (`204`, idempotent) |
| `POST` | `/media/{id}/restore` | Take media out of the trash (`204`) |
| `DELETE` | `/media/{id}/permanent` | Delete trashed media and its files for good (`204`; `409` if it isn't in the trash) |
| `POST` | `/media/trash/list` | List the trash, most recently trashed first (`limit`, `offset`); includes `retention_days` |
| `DELETE` | `/media/trash` | Empty the trash: returns `{"deleted": n}` |
| `POST` | `/media/{id}/download` | Download a chunk (`chunk_size` up to 8 MiB, `offset`) |
| `GET` | `/media/{id}/thumbnail` | Get or generate a thumbnail |
| `GET` | `/media/{id}/preview` | Photo in a browser-viewable format: the original for JPEG/PNG/GIF/WebP/AVIF/BMP, a JPEG conversion (max 2560 px) for others such as HEIC |
| `GET` | `/media/{id}/stream` | Stream a video (supports `Range: bytes=a-b`, `a-`, `-n`) |
| `GET` | `/albums` | The caller's albums, most recently changed first: `{"data": [{"id", "name", "item_count", "cover_media_id", "cover_chosen", …}]}` |
| `POST` | `/albums` | Create an album: `{"name"}` (1–100 characters) returns `201` with the album |
| `GET` | `/albums/{id}` | One album |
| `PATCH` | `/albums/{id}` | Rename and/or set the cover: `{"name"?, "cover_media_id"?}`; `null` cover goes back to automatic |
| `DELETE` | `/albums/{id}` | Delete the album (`204`); its media stays in the library |
| `POST` | `/albums/{id}/media/list` | The album's items; same body and response as `/media/list` |
| `POST` | `/albums/{id}/media` | Add media: `{"media_ids": [...]}` (≤ 500) returns `{"added": n}` |
| `POST` | `/albums/{id}/media/remove` | Take media out of the album (not the library): returns `{"removed": n}` |
| `GET` | `/storage/status` | Disk space, the caller's library size, scan progress, and the caller's problem files from the latest completed scan |
| `POST` | `/storage/scan` | Start an integrity scan now (`202` with `scan_id`; `409` if one is running) |

All `/media`, `/albums`, `/storage` and `/user` routes need an access token. Media routes only return the caller's own
media; anything else is `404`. `/media/list` takes `limit` (1–100, default 20), `offset` and `sort`:
`"taken"` (default, newest capture date first, using upload time when a file has no date) or
`"uploaded"` (newest uploads first), and `"favorites": true` to list only favourites. Media details
include `favorited_at` and the `albums` the item is in. Albums only show and count media in the
library: trashed items reappear when restored, and an album's cover is the chosen item or else
the most recently added one. Trashed media is left out of `/media/list` and
`/media/check-hashes`, but details, thumbnails, previews, streams and downloads still work for it
so the trash can show it. Items in the trash longer than `TRASH_RETENTION_DAYS` are deleted for good
by an hourly background job.

Clients should send the same random `uploadId` (letters, digits, `-`, `_`; up to 128 characters)
with every chunk of one upload. This keeps two uploads that share a file name and chunk count
apart. Without it, those uploads share server-side state and can corrupt each other.

When the last chunk of an upload arrives, the response includes `media_id`. If the user already
has a file with the same SHA-256, the new copy is discarded and the response has
`"duplicate": true` with the existing `media_id`. If that file is in the trash, it is restored
and the response also has `"restored": true`. If the stored copy is missing or no longer
matches its recorded size and SHA-256, the new upload replaces it and the response has
`"repaired": true`.

### Integrity scans

A scan checks every user's stored originals (live and trashed), one file at a time:

- **missing**: the file is gone or can't be read
- **corrupted**: its size or SHA-256 differs from what was recorded at upload
- **orphan**: a file in a user's folder that no media points to (files modified in the last hour
  are skipped, since they may be uploads in progress; sub-folders and hidden files are ignored)

Only the latest completed scan's problems are kept, and each user sees only their own. Files
reported missing or corrupted are left out of `/media/check-hashes`, so a client's next bulk
upload sends them again and repairs them. Nothing is ever deleted by a scan: orphans are only
reported. A scan stopped by a server restart is recorded as failed and runs again on schedule.

## Running locally

Requirements: Rust, PostgreSQL, `ffmpeg` (7.1 or newer for iPhone HEIC photos), and `sqlx-cli`.

```bash
cp env.example .env           # fill in the database, JWT, and port settings
cargo install sqlx-cli
cargo migration:r             # runs the migrations (alias for `sqlx migrate run`)
cargo run
```

For development with auto-reload, install `cargo-watch` and run `cargo start:dev`.
Uploaded files are stored under `UPLOAD_DIR` (default `./uploads`).

### Configuration

| Variable | Default | Purpose |
| --- | --- | --- |
| `PORT` | `3000` | Listen port |
| `DATABASE_URL` | — | Postgres connection string (also needed at compile time for SQLx macros) |
| `JWT_SECRET` | — | Signing secret for tokens |
| `JWT_VALIDITY` | `3600` | Access token lifetime, seconds |
| `JWT_REFRESH_VALIDITY` | `172800` | Refresh token lifetime, seconds |
| `UPLOAD_DIR` | `./uploads` | Storage root for uploads and thumbnails |
| `MAX_CHUNK_BYTES` | `16777216` | Max size of one upload chunk |
| `UPLOAD_TEMP_TTL_HOURS` | `24` | Unfinished uploads with no new chunks for this long are deleted (checked hourly) |
| `TRASH_RETENTION_DAYS` | `30` | Days media stays in the trash before it is deleted for good (checked hourly) |
| `INTEGRITY_SCAN_INTERVAL_HOURS` | `168` | Hours between integrity scans (checked hourly; the first runs at startup). `0` turns scheduled scans off |
| `MIN_FREE_SPACE_MB` | `1024` | Uploads that would leave less free disk space than this are refused with `507`. `0` turns the check off |
| `FRONTEND_ORIGIN` | any origin | Comma-separated CORS allow-list |

## Tests

```bash
cargo test
```

CI (`.github/workflows/ci.yml`) runs `cargo fmt --check`, `cargo clippy -- -D warnings` and
`cargo test` against Postgres 16 on every pull request and push to `master`.

The API tests use `#[sqlx::test]`, which creates a fresh database per test, so `DATABASE_URL`
must point at a Postgres server where the user can create databases. The video test runs only
when `ffmpeg` is on `PATH` and is skipped otherwise.
