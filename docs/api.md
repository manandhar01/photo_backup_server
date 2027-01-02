# API

JSON over HTTP. For how to run the server, see [running.md](running.md).

- [Basics](#basics): sign-in, errors, time limits
- [Accounts and sign-in](#accounts-and-sign-in)
- [Uploading and downloading](#uploading-and-downloading)
- [Library](#library)
- [Trash](#trash)
- [Albums](#albums)
- [Phones, storage and admin](#phones-storage-and-admin)

## Basics

**Sign-in.** Every route here needs an access token (`Authorization: Bearer …`), except `/api/health`
and those marked *open*. `/auth/refresh-tokens` and `/auth/logout` take the refresh token
instead. Callers only see their own media, albums and account; anything else is `404`.

**`401` and `503`.** On a route that needs a token, `401` means that the token is bad or ended, or the account deleted. A wrong code or a wrong current password is `400`, so that clients keep their tokens. When the
server can't reach its database it answers `503`: clients should keep their tokens and try again
later. `POST /media` also answers `503` while the server's photo disk isn't connected: keep the photo
and send it again later.

**Errors** are JSON: `{"message": "name is required", "status": 422, "code": "FORM_ERROR"}`. `message`
is for people and may change; programs should use the status or `code`. Only `416` has no body.

**Security headers.** Every answer tells browsers not to show it in a frame, not to guess its type, and
not to load anything from elsewhere into it. What a web client on another address may read is set by
`FRONTEND_ORIGIN`, not by these.

**Time limits.**

- Ordinary requests are answered within 25 seconds, or with `503`. A change goes on after that, and
  also when the client disconnects, so it's never left half done.
- Routes that send or receive files have no overall limit.
- A request whose body stops arriving gets `408`: after 25 seconds, or 60 on the file routes.

| Method | Route | Description |
| --- | --- | --- |
| `GET` | `/api/health` | No sign-in needed. `200` with `{"status": "ok", "database": true}`, or `503` when the database doesn't answer within 2 seconds |

## Accounts and sign-in

| Method | Route | Description |
| --- | --- | --- |
| `GET` | `/auth/ways` | *Open.* What the server offers besides email and password: `{"email": true, "google": {"client_id", "web_app"}}`. `email`: it can send codes. `google` is `null` when it is off; `web_app` is where phones sign in with it, or `null`. Older servers answer `404`: offer neither |
| `POST` | `/auth/register` | *Open.* Create an account; `403` when registration is closed |
| `POST` | `/auth/login` | *Open.* Log in and receive tokens |
| `POST` | `/auth/refresh-tokens` | Exchange a refresh token for new tokens |
| `POST` | `/auth/logout` | End the sign-in of the refresh token sent as the bearer token (`204`) |
| `GET` | `/auth/verify` | Check an access token |
| `POST` | `/auth/forgot-password` | *Open.* Send a code: `{"email"}`. Always `204`, whether or not one was sent |
| `POST` | `/auth/reset-code` | *Open.* Check it: `{"email", "code"}`, returns `{"token"}` for the next step |
| `POST` | `/auth/reset-password` | *Open.* Set the new password: `{"token", "password"}`. Signs in, as `/auth/login` |
| `POST` | `/auth/google` | *Open.* Sign in with a token that Google signed for `client_id`: `{"credential"}`. `400` if it isn't good, `403` if it is nobody's here, `503` if Google's keys can't be had |
| `POST` | `/auth/google/phone` | *Open.* The same in a phone's browser: `{"credential", "challenge"}` returns `{"code"}` |
| `POST` | `/auth/google/phone/tokens` | *Open.* The phone app exchanges it: `{"code", "verifier"}`. Signs in, as `/auth/login`; `400` if it isn't good any more |
| `GET` | `/user/self` | Current user, with `is_admin` (whether the account is listed in `ADMIN_EMAILS`), `email_confirmed` and `google_email` (the connected Google account, or `null`) |
| `POST` | `/user/self/email-code` | Send a code to an address, the present one or a new one: `{"email", "password"}`, with the current password. `204`; `409` if one was sent less than a minute ago |
| `POST` | `/user/self/email` | Confirm that address, which becomes the account's: `{"email", "code"}`, returns the user. `409` if another account has it |
| `POST` | `/user/self/password` | Change the password: `{"current", "password"}`. Signs every other device out and returns new tokens for this one |
| `POST` | `/user/self/google` | Connect a Google account: `{"credential", "password"}`, returns the user. `409` if there is one already, or another account has it |
| `DELETE` | `/user/self/google` | Disconnect it. Signs every other device out and returns new tokens for this one |
| `GET` | `/user/id/{id}`, `/user/uuid/{uuid}` | The caller's own account; `404` for any other |
| `DELETE` | `/user/id/{id}` | Delete the caller's own account; `404` for any other. It can't be used any more, but its photos stay on the server |

**Refreshing.** Every refresh gives a new refresh token. The old one keeps working until the new one
is itself used to refresh, so a device that didn't get the answer can ask again. If an app and its
background task refresh at the same moment, each gets a token and both keep working.

**Codes** have six digits, sent as text (`"012345"`), and work once, for 15 minutes and five tries. There is a new
one a minute after the last at the earliest, and 10 a day for one address. Without a mail server the routes
that send one answer `404`.

**A confirmed email** is one that a code was sent to and came back from. Only such an account can set a new
password with a code: another address may be a typing mistake, and somebody else's. `/auth/forgot-password`
doesn't say that. Signing in with the password needs no confirmed email.

**A new password,** set or changed, ends every token of the account at once, access tokens included. One set
with a code also disconnects Google.

**Google** never makes an account. One is found by the Google account that is connected to it. If there is none,
the account whose own confirmed email it is gets connected, if Google runs that address (Gmail or Workspace).
Without `GOOGLE_CLIENT_ID` the routes that take a `credential` answer `404`.

**Google on a phone.** The phone app makes up a random `verifier`, keeps it, and opens
`<web_app>/google/phone?challenge=…` in the browser, with the verifier's SHA-256 in lowercase hex. After Google, that page
goes to `photobackupapp://auth/google?code=…` (or `?error=cancelled`, `failed` or `unknown`). The code works
once, for 2 minutes, and only with the verifier, so another app that catches the link can't use it.
This doesn't help against a hostile app on the phone that opens that page itself, with a challenge of its own;
the page therefore waits for a press and asks whether the person came from the app.

**Logging out** ends every token given out for that sign-in. Other devices stay signed in.

**Too many attempts.** In 15 minutes, 10 wrong passwords are allowed for one account and 30 from one
visitor (an IP address, or an IPv6 network). After that `/auth/login` answers `429` with
`Retry-After`, even for the right password. Registering is limited the same way and counted
separately; there, every attempt counts. Wrong codes count for the visitor, and wrong current passwords for both. A visitor
can ask for 30 codes. Devices that are signed in are never limited.

## Uploading and downloading

| Method | Route | Description |
| --- | --- | --- |
| `POST` | `/media` | Upload a chunk (multipart: `fileName`, `chunkNumber`, `totalChunks`, `chunk`, optional `uploadId` and `lastModified`, the file's date in milliseconds) |
| `POST` | `/media/zip` | Prepare a zip download: `{"media_ids": [...]}` (≤ 10,000; trashed items allowed) or `{"album_id"}`, optional `"name"`; returns `201` with `{"token", "filename", "count"}` |
| `GET` | `/media/zip/{token}` | Download the prepared zip (valid 15 minutes, for the same user) |
| `POST` | `/media/check-hashes` | Which files are already backed up: `{"hashes": [sha256…]}` (≤ 500, lowercase hex) returns `{"existing": [{"hash", "media_id"}]}`. With `"include_removed": true` it also returns `"removed": [sha256…]`: files the user put in the trash or deleted for good and has no live copy of, so phones don't back them up again |
| `POST` | `/media/device-details` | What the phone's library knows about backed-up items: `{"items": [{"media_id", "taken_at"?, "subtypes"?, "favorite"?}]}` (≤ 500; `taken_at` in milliseconds) returns `{"updated": n}` |
| `POST` | `/media/{id}/download` | Download a chunk (`chunk_size` up to 8 MiB, `offset`) |
| `GET` | `/media/{id}/thumbnail` | Get or generate a thumbnail |
| `GET` | `/media/{id}/preview` | Photo in a browser-viewable format: the original for JPEG/PNG/GIF/WebP/AVIF/BMP, a JPEG conversion (max 2560 px) for others such as HEIC |
| `GET` | `/media/{id}/stream` | Stream a video (supports `Range: bytes=a-b`, `a-`, `-n`). Serves the browser-friendly MP4 copy when there is one; `?original=true` serves the stored file. A video's `metadata.playback` is `null` (not checked yet), `"original"` (plays as stored), `"converted"` (the copy is streamed) or `"failed"` (the original is streamed) |

**Uploading**

1. Split the file into chunks. Send each with the same random `uploadId` (letters, digits, `-`, `_`;
   up to 128 characters). Without one, two uploads with the same name and number of chunks can mix.
2. The answer to the last chunk to arrive has the `media_id`. **It means that the photo is safely
   stored**: the file is on disk and its rows are saved.
3. If the answer is lost, send the last chunk again. For about a day (`UPLOAD_TEMP_TTL_HOURS`) it
   gets the same answer, as long as the photo is still in the library.

If storing the photo fails, its chunks are kept. The server tries again by itself, and at once when the
last chunk is sent again.

When the user already has the same file (by SHA-256), nothing new is stored. The answer has the
existing `media_id` and `"duplicate": true`, and also:

- `"restored": true` if it was in the trash, and is now back
- `"repaired": true` if the stored copy was missing or damaged, and has been replaced

**Zips** are streamed as they are built. Files keep their original names (`IMG_1 (2).jpg` for repeats)
and dates. Originals that can't be read are listed in `MISSING FILES.txt` inside. Finder can't open a
zip holding a file over 4 GB; `unzip` and other tools can.

## Library

| Method | Route | Description |
| --- | --- | --- |
| `POST` | `/media/list` | List media with pagination. Live Photo clips are left out; their still has `live_video_id` |
| `POST` | `/media/timeline` | The library's months, for jumping to a date: `{"sort"?, "favorites"?, "tz"?}` returns `{"months": [{"year", "month", "count", "offset"}]}` |
| `POST` | `/media/places` | Every located item, newest first, for a map: `{"favorites"?, "media_type"?, "q"?}` returns `{"points": [{"id", "lat", "lng"}]}` |
| `POST` | `/media/similar` | Groups of near-identical photos: `{"max_distance"?}` (0–16 bits, default 6) returns `{"groups": [{"suggested_keep", "items"}], "checked", "pending"}` |
| `POST` | `/media/similar/dismiss` | Mark photos as not the same: `{"media_ids": [...]}` (2–100); their pairs aren't suggested again (`204`) |
| `POST` | `/media/on-this-day` | Photos and videos taken on this day in earlier years: `{"date": "YYYY-MM-DD"}` (the client's today) returns `{"years": [{"year", "years_ago", "total", "items"}]}`, newest year first, at most 12 items per year |
| `GET` | `/media/{id}` | Media details and metadata, including `live_video_id` for a Live Photo |
| `DELETE` | `/media/{id}` | Move media to the trash (`204`). Files are kept until it is deleted for good |
| `POST` | `/media/{id}/favorite` | Mark as a favourite (`204`, idempotent) |
| `DELETE` | `/media/{id}/favorite` | Unmark as a favourite (`204`, idempotent) |
| `POST` | `/media/{id}/rotate` | Turn a photo: `{"by": 90}` (clockwise), `-90` or `180`; returns `{"rotation"}` (0, 90, 180 or 270) |

**Listing.** `/media/list` takes:

| Field | Meaning |
| --- | --- |
| `limit`, `offset` | 1–100 items (default 20), from this position |
| `sort` | `"taken"` (default): newest capture date first, or upload time without one. `"uploaded"`: newest uploads first |
| `favorites` | `true` for favourites only |
| `media_type` | `"photo"` or `"video"` |
| `q` | Up to 100 characters. Every word must be in the file name or the camera's make or model |
| `bounds` | `{"south", "west", "north", "east"}` in degrees. `west` greater than `east` crosses the 180th meridian |

`/media/timeline` and the album lists take the same filters. Trashed media isn't listed, but its
details, thumbnail, preview, stream and download still work.

**Timeline.** Newest month first. A month's `offset` is the position of its first item in
`/media/list` with the same filters. Capture dates count as recorded; upload times are shown in `tz`,
a zone name such as `"Asia/Kathmandu"` (default UTC). The old names browsers send, such as
`"Asia/Katmandu"`, work too. Items without any date form a month with `null` year and month.

**Similar photos** are compared by their thumbnails. A `max_distance` around 4 finds re-saved or resized
copies, around 10 also burst shots. Each group names the photo to keep: the most pixels, then the
largest file, then a favourite. Blank or nearly blank pictures are left out.

**Rotating** changes how a photo is shown (`rotation`, and `cover_rotation` on albums), never the
original file.

**On this day** uses capture dates only. On 28 February of a year without a 29th, it includes photos
from 29 February.

**Locations** come from the file and appear as `latitude` and `longitude` in its metadata.

## Trash

| Method | Route | Description |
| --- | --- | --- |
| `POST` | `/media/{id}/restore` | Take media out of the trash (`204`) |
| `DELETE` | `/media/{id}/permanent` | Delete trashed media and its files for good (`204`; `409` if it isn't in the trash) |
| `POST` | `/media/trash/list` | List the trash, most recently trashed first (`limit`, `offset`); includes `retention_days` |
| `DELETE` | `/media/trash` | Empty the trash: returns `{"deleted": n}` |

Media is deleted for good after `TRASH_RETENTION_DAYS`. A Live Photo's clip follows its photo.

## Albums

| Method | Route | Description |
| --- | --- | --- |
| `GET` | `/albums` | The caller's albums, most recently changed first: `{"data": [{"id", "name", "item_count", "cover_media_id", "cover_chosen", …}]}` |
| `POST` | `/albums` | Create an album: `{"name"}` (1–100 characters) returns `201` with the album |
| `GET` | `/albums/{id}` | One album |
| `PATCH` | `/albums/{id}` | Rename and/or set the cover: `{"name"?, "cover_media_id"?}`; `null` cover goes back to automatic |
| `DELETE` | `/albums/{id}` | Delete the album (`204`); its media stays in the library |
| `POST` | `/albums/{id}/media/list` | The album's items; same body and response as `/media/list` |
| `POST` | `/albums/{id}/media/timeline` | The album's months; same body and response as `/media/timeline` |
| `POST` | `/albums/{id}/media` | Add media: `{"media_ids": [...]}` (≤ 500) returns `{"added": n}` |
| `POST` | `/albums/{id}/media/remove` | Take media out of the album (not the library): returns `{"removed": n}` |

Albums only show and count media in the library: trashed items are back in them when restored. The
cover is the chosen item, or else the one added last.

## Phones, storage and admin

| Method | Route | Description |
| --- | --- | --- |
| `POST` | `/devices/report` | A phone reports a backup attempt (`204`): `{"device_key", "name", "platform": "ios"\|"android", "app_version"?, "attempted_at"?, "outcome": "complete"\|"partial"\|"skipped"\|"failed", "backed_up"?, "total"?, "message"?}` |
| `GET` | `/admin/backups` | Admin only (`403` otherwise): every account with its library size, last upload and phones (`last_attempt_at`, `last_complete_at`, `last_error`, `backed_up`, `total`), plus `stale_after_days` (3) |
| `GET` | `/storage/status` | Disk space, the caller's library size, scan progress, and the caller's problem files from the latest completed scan |
| `POST` | `/storage/backup` | Admin only (`403` otherwise). Start a backup now (`202` with `backup_id`; `409` if one is running; `400` if `BACKUP_DIR` isn't set). Its progress and result appear under `backup` in `/storage/status` |
| `POST` | `/storage/scan` | Admin only (`403` otherwise). Start an integrity scan now (`202` with `scan_id`; `409` if one is running) |
