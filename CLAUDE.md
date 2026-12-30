# photo_backup_server

A self-hosted photo and video backup server for a family, in Rust. A phone app and a web client, in
their own repositories, use its JSON API.

Two things matter more than anything else:

1. **Photos are never lost.** A `media_id` in an answer means the photo is on disk and in the
   database; only then are its chunks deleted. When in doubt, keep the file.
2. **Devices are never signed out without a real reason.** Answer `401` only for a bad or ended
   token or a deleted account. If the server can't tell, for example because its database doesn't
   answer, it is `503`.

Update the documentation in the same change as the behaviour. `docs/api.md` has the routes,
`docs/running.md` and `env.example` the settings, and backups and restoring are in `docs/running.md`
and `src/backup/services/restore_notes.txt`. Keep `README.md` short: it's for someone new.

## Commands

```sh
scripts/check.sh         # everything CI runs; must pass before a merge
scripts/prepare-sqlx.sh  # after changing a query or adding a migration; commit .sqlx
cargo test NAME          # some tests
```

They need Postgres, `pg_dump`, `ffmpeg` and `sqlx-cli`; see Development in the README. `check.sh` doesn't
build the normal binary: run `cargo build` before trying a change on a real server.

## Never

- Read or change `.env`, `./uploads` or an existing database. Use a temporary folder and a
  throwaway database.
- Edit a migration that is on master. Add a new one (`cargo migration:g NAME`): servers run them at
  start-up.
- Put real addresses, server names, emails or secrets in code, commits or pull requests: this
  repository is public. Don't log file names, emails or tokens either; log ids.

## The API is a contract

Installed phone apps are updated late or never. Keep routes, status codes and field names; adding a
field is fine. Errors keep `message`, `status` and `code`. Tokens already given out must keep
working. Read how both clients use a route before changing what it answers.

## Where things are

- `main.rs` starts and stops the server, `app.rs` has `AppState` and the router, `workers.rs` starts
  all background work, `config/` reads the settings.
- Each area (`media`, `album`, `auth`, `user`, `device`, `storage`, `backup`) has some of `routes`,
  `handlers`, `services`, `dtos` and `models`. Handlers stay thin; the work is in services.
- `email/` queues and sends emails. What changes how somebody signs in is in `auth/services` and
  `user/handlers/account_handler.rs`: it locks the account's row, looks again at what allowed it
  (`SignInService::lock_own`), and commits before making new tokens.
- `media/services/finish_service.rs` turns chunks into a stored photo. Read its comments before
  changing it.
- `api_tests.rs` tests the API against a real database, a fresh one per test (`#[sqlx::test]`).
  `api_tests/sign_in.rs` also has `by_hand`, a server for trying the clients without Google.
- [mainstay](https://github.com/manandhar01/mainstay) is a shared crate, pinned to a tag: passwords,
  limits, settings, stopping, workers. Look there before writing a helper.

## Rules that are easy to break

- **Extractors:** use `Json`, `Path`, `Query` and `Multipart` from `errors::extract`, not axum's, so
  that bad requests get our error body.
- **Time limits:** a route that sends or receives files goes in `media_file_routes`. All others get
  the time limit in `utility/request_limits.rs`.
- **Background work:** start it in `workers.rs`. It can be dropped at any `.await` when the server
  stops, so it must be able to start over from anywhere. The whole stop takes under 10 seconds.
- **Other programs** (`ffmpeg`, `pg_dump`): run them with `utility::program::output`, so they end
  with the server. One cut off by a stop says nothing about the file; don't record it as failed.
- **A disk may not be mounted:** call `state.check_uploads()` (for `BACKUP_DIR`,
  `FolderService::check`) before writing or removing files there, and before recording that a file is
  missing.
- **Files that must survive a power cut:** write them with `utility::durable`. Make others under a
  `.part` name and rename them, so that nobody sees half a file.
- **Blocking work** (files, hashing, images) goes in `spawn_blocking`.
- **Logging errors:** never `{e}` or `{e:?}`, which can quote a file name or a value. Use
  `mainstay::cause` (`of`, `of_database`), or `AppError::for_log`, and name the item by its id. What
  `ffmpeg` and `pg_dump` say isn't logged either, only how they ended.
- **Settings:** add them to `config/mod.rs` with a check. A test fails if one isn't in `docs/running.md` and
  `env.example`.
- **Bug fixes** start with a test that fails.
