# photo_backup_server

A self-hosted server that backs up your family's photos and videos. It has a JSON API for a phone app
and a web client.

## What it does

- **Safe uploads:** a photo counts as backed up only once it's on disk. Interrupted uploads continue
  where they stopped, and the same photo is never stored twice.
- **Backs itself up:** a daily copy of the database and all files to another disk.
- **Finds damage:** a weekly check of every stored file. Uploading a damaged one again repairs it.
- **Made for iPhones too:** HEIC photos, Live Photos and HEVC videos work in every browser. Originals
  are never changed.
- **A library:** timeline, search, map, favourites, albums, similar photos, "on this day" and zip
  downloads.
- **Trash:** deleted photos can be restored for 30 days.
- **Several accounts:** each sees only its own photos. Registration closes after the first one. A
  forgotten password is set anew with a code by email, and Google can be a second way in.

## Start it

You need:

- [Rust](https://rustup.rs); `rustup` installs the right version by itself
- PostgreSQL 15 or newer, with an empty database
- `ffmpeg` 8.1 or newer, with `libx264`

```bash
cp env.example .env    # fill it in, see below
cargo run --release
```

The server creates its tables by itself. **Register your own account right away**: the first one is
always allowed, and then registration closes.

These settings matter most:

| Variable | What to set |
| --- | --- |
| `DATABASE_URL` | Address of the database |
| `JWT_SECRET` | At least 32 random characters, from `openssl rand -hex 32`. Changing it signs every device out |
| `UPLOAD_DIR` | Where the photos are stored (default `./uploads`) |
| `BACKUP_DIR` | A folder on another disk. Without it, the server doesn't back itself up |

Or run it with [Docker](docs/running.md#docker) on a Linux server.

## More

- [Running the server](docs/running.md): all settings, accounts, reverse proxy, updating
- [**Restoring a backup**](docs/running.md#restoring)
- [API](docs/api.md): for work on the clients

## Development

```bash
cargo run                  # or `cargo start:dev` to restart on changes; needs cargo-watch
scripts/check.sh           # everything CI runs
scripts/prepare-sqlx.sh    # after changing a query or adding a migration; commit .sqlx
```

Building needs no database, because the queries are checked against the committed `.sqlx`. The checks
need:

- a PostgreSQL server where you may create databases: the one in the `DATABASE_URL` environment
  variable, or `localhost:5432`. They only use databases of their own
- `pg_dump`, at least as new as that server
- `ffmpeg` with `libx264` and `libx265`
- `sqlx-cli`, in the version that `Cargo.lock` has for `sqlx`

Built with [Axum](https://github.com/tokio-rs/axum), [SQLx](https://github.com/launchbadge/sqlx) and
[mainstay](https://github.com/manandhar01/mainstay). [CLAUDE.md](CLAUDE.md) explains how the code is
organised and the rules to follow.
