# Running the server

How to start it is in the [README](../README.md#start-it).

- [Docker](#docker)
- [Settings](#settings)
- [Accounts](#accounts)
- [Reverse proxy](#reverse-proxy)
- [Backups](#backups) and [restoring](#restoring)
- [Disks](#disks): when one is missing or replaced
- [Integrity scans](#integrity-scans)
- [Updating](#updating), [stopping](#stopping) and [monitoring](#monitoring)

## Docker

For a Linux server with PostgreSQL on the host and two disks, one for the photos and one for the
backups. [`compose.example.yml`](../compose.example.yml) is the example these steps use.

### First start

1. **Make a user** that will own the files, and note its uid and gid:

   ```bash
   sudo useradd --system --no-create-home --shell /usr/sbin/nologin photo_backup
   id photo_backup
   ```

2. **Mount both disks,** each on a folder of its own inside `/srv/photo-backup`:

   ```bash
   sudo mkdir -p /srv/photo-backup/photos-disk /srv/photo-backup/backup-disk
   ```

   Add them to `/etc/fstab`, with `nofail` so that the machine also starts without them, for example:

   ```
   LABEL=photos   /srv/photo-backup/photos-disk  ext4  defaults,nofail  0  2
   LABEL=backups  /srv/photo-backup/backup-disk  ext4  defaults,nofail  0  2
   ```

3. **Check that they really are mounted** before going on. Each line must show its own disk, not the
   system's:

   ```bash
   sudo systemctl daemon-reload && sudo mount -a
   df -h /srv/photo-backup/photos-disk /srv/photo-backup/backup-disk
   ```

4. **Make a folder on each disk** for the server. Leave everything above it to root: then nothing can be
   written there while a disk is missing.

   ```bash
   sudo mkdir /srv/photo-backup/photos-disk/uploads /srv/photo-backup/backup-disk/backups
   sudo chown photo_backup: /srv/photo-backup/photos-disk/uploads /srv/photo-backup/backup-disk/backups
   ```

5. **Make the database.** PostgreSQL knows the user by its uid, so no password is needed:

   ```bash
   sudo -u postgres createuser photo_backup
   sudo -u postgres createdb -O photo_backup photo_backup
   ```

6. **Fill in the settings:** `cp env.example .env` and `cp compose.example.yml compose.yml`. In `.env`,
   set `APP_UID` and `APP_GID` from step 1, `JWT_SECRET`, and this in place of the `DATABASE_URL` there:

   ```
   DATABASE_URL="postgres://photo_backup@localhost/photo_backup?host=/run/postgresql"
   ```

   `host` is the folder of PostgreSQL's socket. The `localhost` before it isn't used, but has to be
   there. `PORT`, `UPLOAD_DIR`, `BACKUP_DIR` and `TRUSTED_PROXIES` are set in `compose.yml`, which wins.

7. **Start it:** `docker compose up -d --build`, then look at `docker compose logs`. It should say
   that it set up both folders.

8. **Register your own account now,** before setting up the reverse proxy. Until then only this machine
   can reach the server, and the first account is the one that is always allowed:

   ```bash
   curl http://127.0.0.1:3000/auth/register -H 'Content-Type: application/json' \
     -d '{"email": "you@example.com", "username": "you", "password": "a long password"}'
   ```

   Your shell may keep that line in its history; a space before `curl` avoids that in most.

To update, get the new version and run `docker compose up -d --build` again.

### Good to know

- **Disks:** the container gets `/srv/photo-backup`, the folder that holds both mount points, with
  `rslave`. That way a disk that is mounted later, or goes and comes back, is seen without a restart.
  If you mount the disks' own folders into the container instead, it keeps the old disk after an
  unmount, and has to be restarted. After a disk was unplugged, `sudo mount -a` mounts it again.
- **Paths:** the database records where each photo is, so `UPLOAD_DIR` must stay the same inside the
  container, also when you move a server that ran without Docker.
- **A new, empty disk** ([when to do this](#disks)): make and `chown` its folder as in step 4, check it
  with `df -h`, then:

  ```bash
  docker compose exec server photo_backup_server accept-folder uploads    # or: backups
  ```

  If the server isn't running: `docker compose run --rm server accept-folder uploads`.
- **`TRUSTED_PROXIES`** is the proxy's address as the container sees it. For a proxy on the host that is
  the gateway of the Docker network, not `127.0.0.1`. The example fixes the network's addresses so that
  the gateway is known; `docker network inspect photo-backup_server` shows it. If the proxy is a
  container on the same network, it's that container's address.
- **Health:** the container counts as healthy as long as the server answers, also with `503` because the
  database is down: restarting it wouldn't help. To hear about the database, watch `/api/health` itself.
  If the database is down when the server starts, Docker starts it again until it's there.
- **PostgreSQL's socket:** the container gets the folder `/run/postgresql`. On Debian that folder stays
  when PostgreSQL restarts. If your system makes a new one, restart the container afterwards.
- **A newer PostgreSQL:** the image has the `pg_dump` of PostgreSQL 18. Before moving to 19, run
  `docker compose build --build-arg PG_MAJOR=19` and `docker compose up -d`, or backups fail.
- **Nothing else is written:** uploads, conversions and `pg_dump` write only to the two folders, so
  `/tmp` stays empty.

### Restoring with Docker

As [below](#restoring), with `docker compose stop` and `docker compose start`. Through the socket, the
commands of step 2 are:

```bash
sudo -u postgres createdb -O photo_backup photo_backup
sudo -u photo_backup pg_restore --no-owner -h /run/postgresql -U photo_backup -d photo_backup \
  /srv/photo-backup/backup-disk/backups/db/photo_backup-<time>.dump
sudo rsync -a /srv/photo-backup/backup-disk/backups/files/ /srv/photo-backup/photos-disk/uploads/
```

On a new machine, do steps 1 to 6 of the first start before, without the `createdb`.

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
| `FRONTEND_ORIGIN` | any origin | Comma-separated addresses of web apps that may call the server, without a path. The first is where phones are sent to sign in with Google |
| `GOOGLE_CLIENT_ID` | not set (off) | For "Continue with Google"; see [Google](#google) |
| `TRUSTED_PROXIES` | none | Comma-separated IP addresses of reverse proxies whose `X-Forwarded-For` is believed; see [Reverse proxy](#reverse-proxy) |
| `JWT_VALIDITY` | `3600` | Access token lifetime, seconds |
| `JWT_REFRESH_VALIDITY` | `7776000` | Refresh token lifetime, seconds (90 days). Every refresh issues a new token, so this is how long a device, e.g. a phone backing up in the background, can go without connecting before signing in again |

**Email**

For [forgotten passwords](#email). Without `SMTP_HOST` the server sends none, and everything else works.

| Variable | Default | Purpose |
| --- | --- | --- |
| `SMTP_HOST` | not set (off) | The mail server's name |
| `SMTP_PORT` | `587` | Its port |
| `SMTP_TLS` | `starttls` | `starttls`, `tls` (usually port 465), or `none`, only for a mail server on the same machine |
| `SMTP_USER` | none | User name to sign in with |
| `SMTP_PASS` | none | Its password |
| `MAIL_FROM` | required with `SMTP_HOST` | The sender, e.g. `Photo Backup <photos@example.com>` |
| `SMTP_BACKUP_HOST` | none | A second mail server, for what the first one doesn't take |
| `SMTP_BACKUP_PORT` | `587` | Its port |
| `SMTP_BACKUP_TLS` | `starttls` | As `SMTP_TLS` |
| `SMTP_BACKUP_USER` | none | User name to sign in with |
| `SMTP_BACKUP_PASS` | none | Its password |
| `SMTP_BACKUP_FROM` | `MAIL_FROM` | The sender there |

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

**Email.** With a mail server in the [settings](#settings), people can set a new password with a code when
they forget theirs. That needs an address known to be theirs: each person confirms it once with a code, in
the web app or the phone app. Accounts from before start unconfirmed and sign in as always. The log says
every 10 minutes whether email works, in a line with `email: ok` or `email: failed`.

**A forgotten password without email,** or for an unconfirmed address, is set on the server, with the same
settings as the server has:

```bash
photo_backup_server reset-password someone@example.com    # asks for the new one twice
docker compose exec -it server photo_backup_server reset-password someone@example.com
```

**A new password signs every device out,** also phones: they back up again once somebody signs in on them.

**Too many wrong passwords** block signing in for up to 15 minutes. Restarting the server clears that.
Devices that are signed in aren't affected.

### Google

Optional. People with an account can then also sign in with Google; it never makes an account.

1. In the [Google Cloud console](https://console.cloud.google.com/), make a project named as Google's page
   should call your server, set up its consent screen for external users, and publish it.
2. Under Credentials, make an OAuth client ID of the type **Web application**, with this authorised redirect
   URI: the web app's address and `/google`, for example `https://photos.example.com/google`. Google wants
   `https` there.
3. Set `GOOGLE_CLIENT_ID` to the client id (the secret isn't needed) and `FRONTEND_ORIGIN` to the web app's
   address, and restart.

An account whose confirmed email is a Gmail or Google Workspace address is connected when its owner first
uses the button. Any other Google account is connected in the web app, under Account, with the password.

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

Use a folder on the disk, not the disk itself: a new ext4 disk has a `lost+found` folder that only root
can read, and backups fail on it.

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

Versions from before email codes don't know that a new password ends sign-ins. If you go back to one,
set a new `JWT_SECRET` too: it signs everybody out, also whoever a new password had shut out.

If the server says that some accounts' emails differ only in letter case, give all but one of them
another email (`update users set email = '...' where id = ...`), then start it again. It changes
nothing until then. At that point the table still has its old name, `users`.

## Stopping

On SIGTERM (`docker stop`) or Ctrl-C the server is gone within 10 seconds. Open requests get 5 seconds,
then unfinished changes 3 more. Nothing is lost:

- Uploads go on where they were once the client sends the missing chunks.
- Video conversions, and removing the files of deleted photos, go on at the next start.
- Backups and scans are recorded as interrupted. Scheduled ones run again at the next start; start
  others again by hand.

## Monitoring

`GET /api/health` needs no sign-in. It answers `200`, or `503` when the database doesn't answer within 2
seconds.

Uploads that couldn't be stored are logged as errors. Their chunks are kept, and the server tries again
after 1 minute, 2, 4 and so on, up to 12 hours.
