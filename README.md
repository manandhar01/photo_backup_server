# photo_backup_server

A photo and video backup server written in Rust. It handles accounts, chunked uploads and
downloads, media metadata, thumbnails, and video streaming over a JSON API.

## Features

- **Auth**: registration and login with Argon2id-hashed passwords, JWT access tokens, refresh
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
- **Server backups**: a daily copy of the database and every stored file to another folder or
  disk (`BACKUP_DIR`), with a tested restore procedure
- **Low-disk protection**: uploads are refused with `507` before the disk fills up
- **Thumbnails**: small WebP thumbnails (at most 400px, compressed, typically 10-30 KB) for
  photos and videos, generated at upload and regenerated on request if missing. Videos get an
  animated preview when ffmpeg is built with `libwebp`, otherwise a still frame. Thumbnails made
  by older versions (lossless, ~150 KB) are converted in the background at startup
- **Streaming**: stream videos instead of downloading them in full
- **Live Photos**: an iPhone Live Photo's still and its short clip are uploaded as two files,
  in either order, from the phone app or the web page. They're linked by the content identifier
  Apple writes into both. The clip is then hidden from the library (the still gets
  `live_video_id`), follows the still to the trash and back, and goes into zips with it
- **Videos that play everywhere**: iPhone HEVC `.mov` videos play in Safari but often not in
  Chrome or Firefox. Each video is checked once in the background. Any video a browser might
  not play gets an H.264/AAC MP4 copy: re-encoded (at most 1080p) for HEVC and other codecs,
  or just repackaged for H.264 `.mov` files. Streaming serves that copy. The original is never
  changed, and downloads and zips always use it. Needs ffmpeg with `libx264`. Turn it off with
  `VIDEO_CONVERSION=false`
- **Paginated listing** of each user's media

## Stack

Rust · [Axum](https://github.com/tokio-rs/axum) · Tokio · [SQLx](https://github.com/launchbadge/sqlx) ·
PostgreSQL · jsonwebtoken · ffmpeg · [mainstay](https://github.com/manandhar01/mainstay)

## API

| Method | Route | Description |
| --- | --- | --- |
| `GET` | `/health` | No sign-in needed. `200` with `{"status": "ok", "database": true}`, or `503` when the database doesn't answer within 2 seconds |
| `POST` | `/auth/register` | Create an account; `403` when registration is closed |
| `POST` | `/auth/login` | Log in and receive tokens |
| `POST` | `/auth/refresh-tokens` | Exchange a refresh token for new tokens |
| `POST` | `/auth/logout` | End the sign-in of the refresh token sent as the bearer token (`204`) |
| `GET` | `/auth/verify` | Check an access token |
| `GET` | `/user/self` | Current user, with `is_admin` (whether the account is listed in `ADMIN_EMAILS`) |
| `GET` | `/user/id/{id}`, `/user/uuid/{uuid}` | The caller's own account; `404` for any other |
| `DELETE` | `/user/id/{id}` | Delete the caller's own account; `404` for any other. It can't be used any more, but its photos stay on the server |
| `POST` | `/media` | Upload a chunk (multipart: `fileName`, `chunkNumber`, `totalChunks`, `chunk`, optional `uploadId` and `lastModified`, the file's date in milliseconds) |
| `POST` | `/media/list` | List media with pagination. Live Photo clips are left out; their still has `live_video_id` |
| `POST` | `/media/timeline` | The library's months, for jumping to a date: `{"sort"?, "favorites"?, "tz"?}` returns `{"months": [{"year", "month", "count", "offset"}]}` |
| `POST` | `/media/places` | Every located item, newest first, for a map: `{"favorites"?, "media_type"?, "q"?}` returns `{"points": [{"id", "lat", "lng"}]}` |
| `POST` | `/media/similar` | Groups of near-identical photos: `{"max_distance"?}` (0–16 bits, default 6) returns `{"groups": [{"suggested_keep", "items"}], "checked", "pending"}` |
| `POST` | `/media/similar/dismiss` | Mark photos as not the same: `{"media_ids": [...]}` (2–100); their pairs aren't suggested again (`204`) |
| `POST` | `/media/on-this-day` | Photos and videos taken on this day in earlier years: `{"date": "YYYY-MM-DD"}` (the client's today) returns `{"years": [{"year", "years_ago", "total", "items"}]}`, newest year first, at most 12 items per year |
| `POST` | `/media/zip` | Prepare a zip download: `{"media_ids": [...]}` (≤ 10,000; trashed items allowed) or `{"album_id"}`, optional `"name"`; returns `201` with `{"token", "filename", "count"}` |
| `GET` | `/media/zip/{token}` | Download the prepared zip (valid 15 minutes, for the same user) |
| `POST` | `/media/check-hashes` | Which files are already backed up: `{"hashes": [sha256…]}` (≤ 500, lowercase hex) returns `{"existing": [{"hash", "media_id"}]}`. With `"include_removed": true` it also returns `"removed": [sha256…]`: files the user put in the trash or deleted for good and has no live copy of, so phones don't back them up again |
| `POST` | `/media/device-details` | What the phone's library knows about backed-up items: `{"items": [{"media_id", "taken_at"?, "subtypes"?, "favorite"?}]}` (≤ 500; `taken_at` in milliseconds) returns `{"updated": n}` |
| `GET` | `/media/{id}` | Media details and metadata, including `live_video_id` for a Live Photo |
| `DELETE` | `/media/{id}` | Move media to the trash (`204`). Files are kept until it is deleted for good |
| `POST` | `/media/{id}/favorite` | Mark as a favourite (`204`, idempotent) |
| `DELETE` | `/media/{id}/favorite` | Unmark as a favourite (`204`, idempotent) |
| `POST` | `/media/{id}/rotate` | Turn a photo: `{"by": 90}` (clockwise), `-90` or `180`; returns `{"rotation"}` (0, 90, 180 or 270) |
| `POST` | `/media/{id}/restore` | Take media out of the trash (`204`) |
| `DELETE` | `/media/{id}/permanent` | Delete trashed media and its files for good (`204`; `409` if it isn't in the trash) |
| `POST` | `/media/trash/list` | List the trash, most recently trashed first (`limit`, `offset`); includes `retention_days` |
| `DELETE` | `/media/trash` | Empty the trash: returns `{"deleted": n}` |
| `POST` | `/media/{id}/download` | Download a chunk (`chunk_size` up to 8 MiB, `offset`) |
| `GET` | `/media/{id}/thumbnail` | Get or generate a thumbnail |
| `GET` | `/media/{id}/preview` | Photo in a browser-viewable format: the original for JPEG/PNG/GIF/WebP/AVIF/BMP, a JPEG conversion (max 2560 px) for others such as HEIC |
| `GET` | `/media/{id}/stream` | Stream a video (supports `Range: bytes=a-b`, `a-`, `-n`). Serves the browser-friendly MP4 copy when there is one; `?original=true` serves the stored file. A video's `metadata.playback` is `null` (not checked yet), `"original"` (plays as stored), `"converted"` (the copy is streamed) or `"failed"` (the original is streamed) |
| `GET` | `/albums` | The caller's albums, most recently changed first: `{"data": [{"id", "name", "item_count", "cover_media_id", "cover_chosen", …}]}` |
| `POST` | `/albums` | Create an album: `{"name"}` (1–100 characters) returns `201` with the album |
| `GET` | `/albums/{id}` | One album |
| `PATCH` | `/albums/{id}` | Rename and/or set the cover: `{"name"?, "cover_media_id"?}`; `null` cover goes back to automatic |
| `DELETE` | `/albums/{id}` | Delete the album (`204`); its media stays in the library |
| `POST` | `/albums/{id}/media/list` | The album's items; same body and response as `/media/list` |
| `POST` | `/albums/{id}/media/timeline` | The album's months; same body and response as `/media/timeline` |
| `POST` | `/albums/{id}/media` | Add media: `{"media_ids": [...]}` (≤ 500) returns `{"added": n}` |
| `POST` | `/albums/{id}/media/remove` | Take media out of the album (not the library): returns `{"removed": n}` |
| `POST` | `/devices/report` | A phone reports a backup attempt (`204`): `{"device_key", "name", "platform": "ios"\|"android", "app_version"?, "attempted_at"?, "outcome": "complete"\|"partial"\|"skipped"\|"failed", "backed_up"?, "total"?, "message"?}` |
| `GET` | `/admin/backups` | Admin only (`403` otherwise): every account with its library size, last upload and phones (`last_attempt_at`, `last_complete_at`, `last_error`, `backed_up`, `total`), plus `stale_after_days` (3) |
| `GET` | `/storage/status` | Disk space, the caller's library size, scan progress, and the caller's problem files from the latest completed scan |
| `POST` | `/storage/backup` | Admin only (`403` otherwise). Start a backup now (`202` with `backup_id`; `409` if one is running; `400` if `BACKUP_DIR` isn't set). Its progress and result appear under `backup` in `/storage/status` |
| `POST` | `/storage/scan` | Admin only (`403` otherwise). Start an integrity scan now (`202` with `scan_id`; `409` if one is running) |

An email belongs to one account, whatever its letter case. If a database from before this rule has
accounts whose emails differ only in letter case, the server doesn't start. It logs their ids and
changes nothing: give all but one of them another email (`update users set email = '...' where id =
...`), then start it again.

**Errors** are JSON: `{"message": "name is required", "status": 422, "code": "FORM_ERROR"}`. `message`
is for people and may change; programs should use the HTTP status or `code`. Only `416` has no body.

**Time limits.** Ordinary requests are answered within 25 seconds, or with `503`. A change goes on
after that, and also when the client disconnects, so it's never left half done. Routes that send or
receive files have no overall limit: `POST /media`, and `stream`, `download`, `thumbnail`, `preview`
and `zip/{token}` under `/media`. A request whose body stops arriving (for 25 seconds; 60 for those
routes) gets `408`.

**Stopping.** On SIGTERM (`docker stop`) or Ctrl-C the server takes no new connections and gives open
requests 5 seconds, then unfinished changes 3 more. It is always gone within 10. Uploads that are cut
off continue where they were once the client sends the missing chunks.

Background work ends at the signal, and so do the programs it runs (`ffmpeg`, `pg_dump`). A video
conversion that is cut off starts over at the next start. A scan or backup is recorded as
interrupted: a scheduled one runs again at the next start, one started by hand must be started
again. Files a backup had already copied stay and aren't copied again.

If the server is cut off while it deletes media for good, for example while emptying a large trash,
it removes the rest of the files at the next start.

**Registering.** The first account can always be registered; after that registration is closed
(`403`) unless `ALLOW_REGISTRATION=true`. So register your own account right after the first start,
before others can reach the server. Deleting accounts doesn't open it again.

To add someone later, set `ALLOW_REGISTRATION=true`, restart, let them register, then remove it and
restart again.

An address in `ADMIN_EMAILS` can only be registered as that first account, because nothing proves
that an email belongs to whoever types it. To make someone else an admin, let them register first,
then add their address to `ADMIN_EMAILS`.

**Limits.** In 15 minutes, 10 wrong passwords are allowed for one account and 30 from one visitor (an
IP address, or an IPv6 network). After that `/auth/login` answers `429` with `Retry-After`, even for
the right password. Signing in correctly doesn't use attempts up. Registering is limited the same way
and counted separately; there, every attempt counts. Devices that are signed in are never limited.
Counts are kept in memory, so restarting the server clears them.

Behind a reverse proxy, set `TRUSTED_PROXIES` to its address, as the server sees it. Without it the
server ignores `X-Forwarded-For`, which anyone could make up, so everyone behind the proxy shares one
limit: one person guessing passwords could then keep all the others from signing in.

**Passwords** are stored as Argon2id hashes. Those stored by older versions, with bcrypt, keep working
and are replaced at the next sign-in. Older versions of the server can't read the new ones.

**Staying signed in.** Every refresh gives a new refresh token. The old one keeps working until the
new one is itself used to refresh, so a device that didn't get the answer can ask again. If an app
and its background task refresh at the same moment, each gets a token and both keep working; this
means one sign-in can have more than one line of valid tokens. Logging out ends them all: the token
used to log out, those before it, and any other given out for that sign-in. Other devices stay signed
in. The database stores only hashes of tokens that no longer work, and rows of expired ones are
deleted daily.

These routes, and every route that needs an access token, answer `401` only for a bad or ended token
or a deleted account. When the server can't reach its database they answer `503`: clients should keep
their tokens and try again later.

`POST /media` also answers `503` while the server's photo disk isn't connected (see [Disks](#disks)):
keep the photo and send it again later.

All `/media`, `/albums`, `/devices`, `/admin`, `/storage` and `/user` routes need an access token.
Media routes only return the caller's own media; anything else is `404`. `/media/list` takes `limit`
(1–100, default 20), `offset` and `sort`:
`"taken"` (default, newest capture date first, using upload time when a file has no date) or
`"uploaded"` (newest uploads first), and `"favorites": true` to list only favourites,
`"media_type": "photo"` or `"video"` to list only one kind, and `"q"` (up to 100 characters) to
search: every word must appear, ignoring case, in the original file name or the camera make or
model, and `"bounds": {"south", "west", "north", "east"}` (degrees) to list only items taken inside
a map area (`west` greater than `east` crosses the 180th meridian). `/media/timeline` and the
album endpoints take the same filters. Media details
include `favorited_at` and the `albums` the item is in. Albums only show and count media in the
library: trashed items reappear when restored, and an album's cover is the chosen item or else
the most recently added one. Trashed media is left out of `/media/list` and
`/media/check-hashes`, but details, thumbnails, previews, streams and downloads still work for it
so the trash can show it.

`/media/timeline` lists months newest first, with the same `sort` and `favorites` as
`/media/list`. Each month's `offset` is the position of its first item in `/media/list`, so
requesting that offset starts the list at that month. A month is taken from the capture date as
recorded (no time zone conversion), or else from the upload time in `tz`, an IANA zone name such
as `"Asia/Kathmandu"` (default UTC; unknown zones are `400`). Items with no date at all form a
month with `null` year and month.

Similar photos are found by a 64-bit difference hash of each photo's upright thumbnail, made at
upload (photos stored earlier are hashed once by a background pass at startup; `pending` counts
those not done yet). Photos whose hashes differ in at most `max_distance` bits are grouped, linked
transitively: around 4 finds re-saved or resized copies, around 10 also finds burst shots. Each
group lists the suggested photo to keep first (most pixels, then largest file, then a favourite).
Nearly featureless pictures (blank frames, plain skies, very smooth gradients) all fingerprint
alike, so they are left out rather than grouped together.
Comparing every pair takes about a second for 50,000 photos on a laptop.

Rotating a photo stores the turn (`rotation` in lists and details, `cover_rotation` on albums,
on top of the file's own EXIF orientation) and remakes its thumbnail; previews are made per
rotation. The original file is never changed, so downloads and zips are the untouched original.

Zip downloads stream as they are built, so any size works without temporary disk space. Files are
stored uncompressed (photos and videos are already compressed) under their original names
(`IMG_1.jpg`, `IMG_1 (2).jpg`, … for repeats), dated by when they were taken; an album is in
date-taken order. Originals that can't be read are listed in `MISSING FILES.txt` inside the zip.
macOS Archive Utility (double-clicking in Finder) can't open a zip holding a single file over
4 GB, which is a limitation of that tool; `unzip` in Terminal, The Unarchiver and other zip tools
open it fine.

Locations come from a photo's EXIF GPS (JPEG, HEIC, …) or a video's ISO 6709 location tag (the
`com.apple.quicktime.location.ISO6709` key iPhones write, or `location`). They are read at upload
and appear as `latitude`/`longitude` in item metadata. Media stored before locations were read is
read once by a background pass at startup.

`/media/on-this-day` only uses capture dates (an upload date isn't a memory) and leaves out the
trash. On 28 February in a year without a 29th, photos from 29 February are included. Items in the trash longer than `TRASH_RETENTION_DAYS` are deleted for good
by an hourly background job.

Clients should send the same random `uploadId` (letters, digits, `-`, `_`; up to 128 characters)
with every chunk of one upload. This keeps two uploads that share a file name and chunk count
apart. Without it, two such uploads of more than one chunk, sent at the same time, can still mix.

When the last chunk of an upload arrives, the response includes `media_id`. If the user already
has a file with the same SHA-256, the new copy is discarded and the response has
`"duplicate": true` with the existing `media_id`. If that file is in the trash, it is restored
and the response also has `"restored": true`. If the stored copy is missing or no longer
matches its recorded size and SHA-256, the new upload replaces it and the response has
`"repaired": true`.

A `media_id` means the photo is safely stored: its file is synced to disk and its rows are
saved. Only then are the chunks deleted. Finishing goes on if the client disconnects, and if it
fails the chunks are kept: sending the last chunk again tries again, and the server also tries by
itself, at start-up and then after 1 minute, 2, 4 and so on up to 12 hours. Each failure is logged
as an error with the upload's folder name. A client that sent an `uploadId` and lost the answer can
send the last chunk again: for about a day (`UPLOAD_TEMP_TTL_HOURS`) it gets the same answer, as long
as the photo is still in the library with its file intact.

### Integrity scans

A scan checks every user's stored originals (live and trashed), one file at a time:

- **missing**: the file is gone or can't be read
- **corrupted**: its size or SHA-256 differs from what was recorded at upload
- **orphan**: a file in a user's folder that no media points to (files modified in the last hour
  are skipped, since they may be uploads in progress; sub-folders and hidden files are ignored)

Only the latest completed scan's problems are kept, and each user sees only their own. Files
reported missing or corrupted are left out of `/media/check-hashes`, so a client's next bulk
upload sends them again and repairs them. Nothing is ever deleted by a scan: orphans are only
reported. A scan cut off by the server stopping is recorded as failed; scheduled ones run again at
the next start.

### Backups

Set `BACKUP_DIR` to a folder, ideally on a different disk (an external drive or a NAS mount), and
the server backs itself up every `BACKUP_INTERVAL_HOURS`. The first backup runs at startup.
Each backup:

1. Saves a copy of the database with `pg_dump` (so `pg_dump` must be installed, at least as new
   as the PostgreSQL server) to `db/photo_backup-<time>.dump`, keeping the newest
   `BACKUP_KEEP_DUMPS`. `pg_dump` gets the database password through its environment, not its
   arguments, so other users of the machine can't see it.
2. Copies new and changed files from `UPLOAD_DIR` to `files/`. Uploads in progress are skipped.
   Only changes are copied, so backups after the first are quick.
3. Moves files that are no longer in `UPLOAD_DIR` (deleted for good) to `removed/<date>/`, where
   they stay for `BACKUP_KEEP_REMOVED_DAYS` in case the delete was a mistake. Stored files never
   change except when repaired, so when one has changed, its previous copy is moved there too
   rather than overwritten. That way damage on the main disk can't destroy the only good copy.

If `UPLOAD_DIR` is missing, empty, or has lost more than half its files since the last backup,
the backup refuses to run and changes nothing. That's what an unmounted disk looks like, and
the backup should not follow it. The Storage page and `/storage/status` show the last backup,
and flag it as overdue when none has succeeded for twice the interval.

If the disk behind either folder isn't mounted, the backup fails and says so; see [Disks](#disks).

**Restoring** (also written to `RESTORE.txt` in every backup):

```bash
createdb -h HOST -p PORT -U USER photo_backup    # an empty database
pg_restore --no-owner -h HOST -p PORT -U USER -d photo_backup BACKUP_DIR/db/photo_backup-<time>.dump
rsync -a BACKUP_DIR/files/ UPLOAD_DIR/           # the same UPLOAD_DIR as before
```

`rsync` also copies the hidden marker file that the server knows the folder by (see [Disks](#disks));
`cp files/*` would leave it out. If the log still says that a folder isn't the one this server uses,
for example after restoring an older copy of the database or with a new `BACKUP_DIR`, check that the
right disks are mounted and use `accept-folder`.

`HOST`, `PORT`, `USER` and the database name are those in `DATABASE_URL`. Both PostgreSQL commands
ask for the password if one is needed. Don't pass them `DATABASE_URL` itself: they refuse some
addresses the server accepts (such as one ending in `?schema=public`), and other users of the
machine could read the password in it.

Then start the server and run **Check now** on the Storage page to confirm every file is back
and matches its checksum. When restoring onto an older PostgreSQL than the one backed up,
`pg_restore` may report `unrecognized configuration parameter` errors (for example
`transaction_timeout`) and exit with an error. Those are optional settings that newer `pg_dump`s
write, and the data is still restored. Any other error is real.

### Disks

A disk that isn't mounted usually leaves its empty mount folder behind, on the system disk. So that
nothing is written there by mistake, the server keeps a small hidden file in each folder
(`.photo-backup-uploads` in `UPLOAD_DIR`, `.photo-backup-backups` in `BACKUP_DIR`) and records in the
database what is in it. Don't delete them, and copy them along when you move a folder.

It makes them by itself, on a new server and on one that didn't have them yet. It doesn't if the
library has photos and none of their files are in `UPLOAD_DIR`, or if there have been backups and
none are in `BACKUP_DIR`.

While the file is missing, or belongs to another disk:

- uploads are refused with `503`, and clients keep their photos to send them later
- backups and integrity scans fail and say why
- nothing is removed: deleted photos leave the disk once it is back
- everyone stays signed in, and the log says which folder it is

Once the disk is back, everything goes on without a restart.

**If a disk is replaced,** copy the files over first, from the old disk or from the backup:
`rsync -a BACKUP_DIR/files/ UPLOAD_DIR/`. The marker comes with them, and there is nothing else to do.

**To use a new, empty disk,** or another `BACKUP_DIR`, mount it, make sure that it really is mounted
(`df -h` on the folder), and run the server's program once with the same settings:

```bash
photo_backup_server accept-folder uploads    # or: backups
```

A running server takes it from there. Photos that were only on the old disk stay listed but can't be
opened. The phone app doesn't send them again by itself, because it has them marked as backed up. So
restore from the backup if there is one.

## Running locally

Requirements: Rust (`rustup` installs the version in `rust-toolchain.toml`), PostgreSQL, and
`ffmpeg` (7.1 or newer for iPhone HEIC photos, built with `libx264` for browser-friendly video
copies). Building needs no database: the queries are checked against the committed `.sqlx`.

```bash
cp env.example .env           # fill in the database, JWT, and port settings
cargo run
```

The database in `DATABASE_URL` must exist; it can be empty. At start-up the server creates its tables
or brings them up to date, before it accepts requests. This includes databases that were set up with
`sqlx migrate run`, which is no longer needed. If an update fails, the server says why and doesn't
start. It also refuses a database that a newer version of the server has already updated, so make a
backup before updating if you may want to go back.

For development with auto-reload, install `cargo-watch` and run `cargo start:dev`.
Uploaded files are stored under `UPLOAD_DIR` (default `./uploads`).

### Configuration

Settings come from the environment or a `.env` file and are checked once, at start. If one is
missing, out of range or can't be read, the server doesn't start and logs which one, without its
value. A setting left empty is the same as one left out.

| Variable | Default | Purpose |
| --- | --- | --- |
| `PORT` | `3000` | Listen port |
| `DATABASE_URL` | required | Postgres address |
| `JWT_SECRET` | required | Signs the tokens. At least 32 characters, e.g. from `openssl rand -hex 32`. Changing it signs every device out |
| `JWT_VALIDITY` | `3600` | Access token lifetime, seconds |
| `JWT_REFRESH_VALIDITY` | `7776000` | Refresh token lifetime, seconds (90 days). Every refresh issues a new token, so this is how long a device, e.g. a phone backing up in the background, can go without connecting before signing in again |
| `UPLOAD_DIR` | `./uploads` | Storage root for uploads and thumbnails |
| `MAX_CHUNK_BYTES` | `16777216` | Max size of one upload chunk, from 8 MiB (what the phone app sends) to 1 GiB |
| `UPLOAD_TEMP_TTL_HOURS` | `24` | Uploads still missing chunks, with no new ones for this long, are deleted (checked hourly). Complete uploads are never deleted this way |
| `TRASH_RETENTION_DAYS` | `30` | Days media stays in the trash before it is deleted for good (checked hourly) |
| `INTEGRITY_SCAN_INTERVAL_HOURS` | `168` | Hours between integrity scans (checked hourly; the first runs at startup). `0` turns scheduled scans off |
| `MIN_FREE_SPACE_MB` | `1024` | Uploads that would leave less free disk space than this are refused with `507`. `0` turns the check off |
| `VIDEO_CONVERSION` | `true` | Give videos browsers can't play (e.g. iPhone HEVC) an H.264 copy for streaming |
| `DEFAULT_TIMEZONE` | `UTC` | Time zone for photo times recorded without one, e.g. `Asia/Kathmandu` |
| `BACKUP_DIR` | not set (off) | Folder to back the server up into, ideally on another disk |
| `BACKUP_INTERVAL_HOURS` | `24` | Hours between backups (checked hourly; the first runs at startup). `0` = only when started by hand |
| `BACKUP_KEEP_DUMPS` | `14` | Database copies to keep |
| `BACKUP_KEEP_REMOVED_DAYS` | `30` | Days files deleted from the library stay in the backup's `removed/` folder |
| `PG_DUMP_PATH` | `pg_dump` | The `pg_dump` program to use. A script must start it with `exec`, so that it ends with the server |
| `FRONTEND_ORIGIN` | any origin | Comma-separated addresses of web apps that may call the server, without a path |
| `ALLOW_REGISTRATION` | `false` | `true` lets anyone who can reach the server make an account. Otherwise only the first account can be registered; see Registering above |
| `TRUSTED_PROXIES` | none | Comma-separated IP addresses of reverse proxies whose `X-Forwarded-For` is believed; see Limits above |
| `ADMIN_EMAILS` | none | Comma-separated emails of admin accounts, which can see every account's phone backups (`/admin/backups`) and start integrity scans and backups by hand. Scheduled scans and backups run regardless |

## Tests

```bash
scripts/check.sh
```

This runs everything CI does on each pull request: the format, `clippy`, the migrations, whether
`.sqlx` matches the queries, and the tests. It needs a PostgreSQL server where the user can create
databases (the one in the `DATABASE_URL` environment variable, or `localhost:5432`), `pg_dump` at
least as new as that server, `ffmpeg` with `libx264` and `libx265`, and the `sqlx-cli` version that
`Cargo.lock` has for `sqlx`. It works in databases of its own and never in the one `DATABASE_URL`
names.

After changing a query or adding a migration, run `scripts/prepare-sqlx.sh` and commit `.sqlx`.

`cargo test` alone runs only the tests. They use `#[sqlx::test]`, which creates a fresh database per
test on the server in `DATABASE_URL`, and skip what they have no tool for.
