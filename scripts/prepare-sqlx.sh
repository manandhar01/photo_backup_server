#!/usr/bin/env bash
# Rewrites .sqlx, which lets the app compile without a database. Run it after changing a
# query or adding a migration, and commit the result.
#
# Uses a database of its own on the server in DATABASE_URL (or localhost:5432), dropped at
# the end.
set -euo pipefail
cd "$(dirname "$0")/.."

server=${DATABASE_URL:-postgres://localhost:5432/postgres}
server=${server%%\?*}
if [[ ! $server =~ ^(postgres(ql)?://[^/]+) ]]; then
    echo "prepare-sqlx.sh: DATABASE_URL isn't a Postgres address" >&2
    exit 1
fi
export DATABASE_URL="${BASH_REMATCH[1]}/photo_backup_prepare_$$"

trap 'cargo sqlx database drop --no-dotenv -y >/dev/null || true' EXIT
cargo sqlx database create --no-dotenv
cargo sqlx migrate run --no-dotenv >/dev/null
cargo sqlx prepare --no-dotenv -- --all-targets
