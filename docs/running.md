# Running the server

How to start it is in the [README](../README.md#start-it).

- [Settings](#settings)
- [Accounts](#accounts)
- [Reverse proxy](#reverse-proxy)
- [Backups](#backups) and [restoring](#restoring)
- [Disks](#disks): when one is missing or replaced
- [Integrity scans](#integrity-scans)
- [Updating](#updating), [stopping](#stopping) and [monitoring](#monitoring)

## Settings

They come from the environment or a `.env` file and are checked once, at start. If one is missing, out
of range or can't be read, the server doesn't start and logs which one, without its value. A setting
left empty is the same as one left out.

**Basics**

| Variable | Default | Purpose |
| --- | --- | --- |
| `DATABASE_URL` | required | Postgres address |
| `JWT_SECRET` | required | Signs the tokens. At least 32 characters, e.g. from `openssl rand -hex 32`. Changing it signs every device out |
| `PORT` | `3000` | Listen port |
| `UPLOAD_DIR` | `./uploads` | Storage root for uploads and thumbnails |
| `DEFAULT_TIMEZONE` | `UTC` | Time zone for photo times recorded without one, e.g. `Asia/Kathmandu` |

**Access**

| Variable | Default | Purpose |
| --- | --- | --- |
| `ALLOW_REGISTRATION` | `false` | `true` lets anyone who can reach the server make an account. Otherwise only the first account can be registered; see [Accounts](#accounts) |
| `ADMIN_EMAILS` | none | Comma-separated emails of admin accounts, which can see every account's phone backups (`/admin/backups`) and start integrity scans and backups by hand. Scheduled scans and backups run regardless |
| `FRONTEND_ORIGIN` | any origin | Comma-separated addresses of web apps that may call the server, without a path |
| `TRUSTED_PROXIES` | none | Comma-separated IP addresses of reverse proxies whose `X-Forwarded-For` is believed; see [Reverse proxy](#reverse-proxy) |
| `JWT_VALIDITY` | `3600` | Access token lifetime, seconds |
| `JWT_REFRESH_VALIDITY` | `7776000` | Refresh token lifetime, seconds (90 days). Every refresh issues a new token, so this is how long a device, e.g. a phone backing up in the background, can go without connecting before signing in again |

**Backups**

| Variable | Default | Purpose |
| --- | --- | --- |
| `BACKUP_DIR` | not set (off) | Folder to back the server up into, ideally on another disk |
| `BACKUP_INTERVAL_HOURS` | `24` | Hours between backups (checked hourly; the first runs at startup). `0` = only when started by hand |
| `BACKUP_KEEP_DUMPS` | `14` | Database copies to keep |
| `BACKUP_KEEP_REMOVED_DAYS` | `30` | Days files deleted from the library stay in the backup's `removed/` folder |
| `PG_DUMP_PATH` | `pg_dump` | The `pg_dump` program to use. A script must start it with `exec`, so that it ends with the server |

**Storage and media**

| Variable | Default | Purpose |
| --- | --- | --- |
| `TRASH_RETENTION_DAYS` | `30` | Days media stays in the trash before it is deleted for good (checked hourly) |
| `INTEGRITY_SCAN_INTERVAL_HOURS` | `168` | Hours between integrity scans (checked hourly; the first runs at startup). `0` turns scheduled scans off |
| `MIN_FREE_SPACE_MB` | `1024` | Uploads that would leave less free disk space than this are refused with `507`. `0` turns the check off |
| `VIDEO_CONVERSION` | `true` | Give videos browsers can't play (e.g. iPhone HEVC) an H.264 copy for streaming |
| `MAX_CHUNK_BYTES` | `16777216` | Max size of one upload chunk, from 8 MiB (what the phone app sends) to 1 GiB |
| `UPLOAD_TEMP_TTL_HOURS` | `24` | Uploads still missing chunks, with no new ones for this long, are deleted (checked hourly). Complete uploads are never deleted this way |

## Accounts

**The first account** can always be registered; after that registration is closed. Register your own
right after the first start, before others can reach the server. Deleting accounts doesn't open it
again.

**To add someone,** set `ALLOW_REGISTRATION=true`, restart, let them register, then remove it and
restart again.

**To make someone an admin,** let them register first, then add their email to `ADMIN_EMAILS` and
restart. Such an email can't be registered later, because nothing proves that it belongs to whoever
types it. Only the very first account may use one.

**Too many wrong passwords** block signing in for up to 15 minutes. Restarting the server clears that.
Devices that are signed in aren't affected.

## Reverse proxy

Set `TRUSTED_PROXIES` to the proxy's address, as the server sees it. Without it, everyone behind the
proxy shares one limit for wrong passwords, so one person guessing could keep all the others from
signing in.

## Backups

Set `BACKUP_DIR` to a folder, ideally on another disk. The server backs itself up at start and then
every `BACKUP_INTERVAL_HOURS`. `pg_dump` must be installed, at least as new as the PostgreSQL server.

The folder holds:

- `db/`: copies of the database, the newest `BACKUP_KEEP_DUMPS`
- `files/`: a copy of `UPLOAD_DIR`. Only new and changed files are copied
- `removed/<date>/`: files deleted for good, and earlier copies of files that changed, kept for
  `BACKUP_KEEP_REMOVED_DAYS` in case that was a mistake or damage

If `UPLOAD_DIR` is missing, empty, or has lost more than half its files since the last backup, the
backup changes nothing and fails: that's what a disk that isn't mounted looks like. The web app's
Storage page shows the last backup, and warns when none has succeeded for twice the interval.

If the disk behind either folder isn't mounted, the backup fails and says so; see [Disks](#disks).

## Restoring

These steps are also in `RESTORE.txt` in every backup. `HOST`, `PORT`, `USER` and the database's name
are those in `DATABASE_URL`.

1. Stop the server.
2. Restore the database into an empty one, and copy the files back to the same `UPLOAD_DIR` as before:

   ```bash
   createdb -h HOST -p PORT -U USER photo_backup
   pg_restore --no-owner -h HOST -p PORT -U USER -d photo_backup BACKUP_DIR/db/photo_backup-<time>.dump
   rsync -a BACKUP_DIR/files/ UPLOAD_DIR/
   ```

   `rsync` also copies the hidden marker file that the server knows the folder by; `cp files/*` would
   leave it out.
3. Start the server and run **Check now** on the Storage page. It confirms that every file is back and
   intact.

If the log says that a folder isn't the one this server uses, for example after restoring an older copy
of the database or with a new `BACKUP_DIR`, see [Disks](#disks).

Both PostgreSQL commands ask for the password if one is needed. Don't pass them `DATABASE_URL` itself:
they refuse some addresses the server accepts, and other users of the machine could read the password.

On an older PostgreSQL than the one backed up, `pg_restore` may report `unrecognized configuration
parameter` and exit with an error. The data is restored all the same. Any other error is real.

## Disks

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

## Integrity scans

Once a week (`INTEGRITY_SCAN_INTERVAL_HOURS`) the server reads every stored original, also those in the
trash, and reports on the Storage page:

- **missing**: the file is gone or can't be read
- **corrupted**: it's no longer the file that was uploaded
- **orphan**: a file in a user's folder that belongs to no photo or video

A scan never deletes anything. Clients are told that missing and corrupted files aren't backed up, so
the next backup from a phone that still has them repairs them.

## Updating

At start the server brings its database up to date, before it accepts requests. If that fails, it says
why and doesn't start. An older version refuses a database that a newer one has updated, so make a
backup first if you may want to go back.

If the server says that some accounts' emails differ only in letter case, give all but one of them
another email (`update users set email = '...' where id = ...`), then start it again. It changes
nothing until then.

## Stopping

On SIGTERM (`docker stop`) or Ctrl-C the server is gone within 10 seconds. Open requests get 5 seconds,
then unfinished changes 3 more. Nothing is lost:

- Uploads go on where they were once the client sends the missing chunks.
- Video conversions, and removing the files of deleted photos, go on at the next start.
- Backups and scans are recorded as interrupted. Scheduled ones run again at the next start; start
  others again by hand.

## Monitoring

`GET /health` needs no sign-in. It answers `200`, or `503` when the database doesn't answer within 2
seconds.

Uploads that couldn't be stored are logged as errors. Their chunks are kept, and the server tries again
after 1 minute, 2, 4 and so on, up to 12 hours.
