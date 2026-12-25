#!/usr/bin/env bash
# Everything that must pass before a merge; CI runs the same.
#
# Needs ffmpeg (7.1+, with libx264 and libx265), pg_dump, sqlx-cli, and a Postgres server
# whose user may create databases: the one in DATABASE_URL, or localhost:5432. Only that
# server is used, never the database the address names: the checks get one of their own,
# dropped at the end.
set -euo pipefail
cd "$(dirname "$0")/.."

fail() {
    echo "check.sh: $*" >&2
    exit 1
}

# The tests skip what they have no tool for, so a missing one must fail here.
command -v pg_dump >/dev/null || fail "pg_dump isn't on PATH"
command -v pg_restore >/dev/null || fail "pg_restore isn't on PATH"
command -v ffprobe >/dev/null || fail "ffprobe isn't on PATH"
encoders=$(ffmpeg -hide_banner -encoders 2>/dev/null) || fail "ffmpeg isn't on PATH"
for encoder in libx264 libx265; do
    [[ $encoders == *"$encoder"* ]] || fail "ffmpeg has no $encoder"
done

# The version in Cargo.lock: another one may write .sqlx differently.
sqlx_version=$(awk '/^name = "sqlx"$/ { getline; gsub(/"/, "", $3); print $3 }' Cargo.lock)
[[ $(cargo sqlx --version 2>/dev/null) == *" $sqlx_version" ]] ||
    fail "sqlx-cli $sqlx_version is needed: cargo install sqlx-cli --locked --version $sqlx_version --no-default-features --features postgres,native-tls"

server=${DATABASE_URL:-postgres://localhost:5432/postgres}
server=${server%%\?*}
[[ $server =~ ^(postgres(ql)?://[^/]+) ]] || fail "DATABASE_URL isn't a Postgres address"
export DATABASE_URL="${BASH_REMATCH[1]}/photo_backup_check_$$"

echo "== format"
cargo fmt --check

echo "== clippy, without a database (.sqlx)"
SQLX_OFFLINE=true cargo clippy --locked --all-targets -- -D warnings

echo "== migrations"
trap 'cargo sqlx database drop --no-dotenv -y >/dev/null || true' EXIT
cargo sqlx database create --no-dotenv
cargo sqlx migrate run --no-dotenv >/dev/null
# Fails when pg_dump is older than the server; the backup tests would skip.
pg_dump --schema-only --dbname "$DATABASE_URL" >/dev/null

echo "== .sqlx matches the queries"
cargo sqlx prepare --no-dotenv --check -- --all-targets

echo "== tests"
SQLX_OFFLINE=true cargo test --locked

echo "all checks passed"
