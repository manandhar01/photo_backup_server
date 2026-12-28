//! Waiting for an earlier try to store the same photo, whose end this server may not know.
//!
//! When the connection is lost during a commit, the server gets an error, but Postgres can still
//! save the rows later. So whoever stores a photo, or removes a file, first takes a lock in
//! Postgres for the user and the content, and only then looks at what is there. Postgres gives it
//! up when the earlier transaction has landed or is undone, also without its connection.

use sqlx::{PgPool, PgTransaction};
use std::collections::BTreeSet;

/// Longest wait for all the locks. Then it is a failed try like any other: nothing has been
/// changed.
const LONGEST_WAIT: &str = if cfg!(test) { "4s" } else { "10s" };

/// Begins a transaction that holds the locks for `contents`: users' ids and files' SHA-256.
/// Sorted, so that two of these can't block each other.
///
/// Use it through `UploadFinisher::begin`, which keeps connections free for everything else.
/// While holding the locks, use only this transaction and not the pool: with every connection
/// held by others that wait for a second one, nobody would go on.
pub(super) async fn begin(
    pool: &PgPool,
    contents: &BTreeSet<(i32, String)>,
) -> sqlx::Result<PgTransaction<'static>> {
    let (users, keys): (Vec<i32>, Vec<i32>) = contents
        .iter()
        .map(|(user, hash)| (*user, key(hash)))
        .unzip();
    let mut tx = pool.begin().await?;
    sqlx::query("select set_config('statement_timeout', $1, true)")
        .bind(LONGEST_WAIT)
        .execute(&mut *tx)
        .await?;
    // A statement of its own: the next one sees what was saved while this one waited.
    sqlx::query("select pg_advisory_xact_lock(u, k) from unnest($1::int[], $2::int[]) as t(u, k)")
        .bind(users)
        .bind(keys)
        .execute(&mut *tx)
        .await?;
    sqlx::query("set local statement_timeout to default")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// The start of the hash. Two contents that share it only wait for each other.
fn key(hash: &str) -> i32 {
    let start = hash.get(..8).unwrap_or_default();
    u32::from_str_radix(start, 16).unwrap_or_default() as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[sqlx::test(migrations = false)]
    async fn the_longest_wait_is_for_all_locks_together(pool: PgPool) {
        let [first, second] = ["00000001", "00000002"].map(|hash| (1, hash.to_string()));
        let holds_first = begin(&pool, &[first.clone()].into()).await.unwrap();
        let _holds_second = begin(&pool, &[second.clone()].into()).await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            drop(holds_first);
        });

        let start = Instant::now();
        assert!(begin(&pool, &[first, second].into()).await.is_err());
        let waited = start.elapsed();
        assert!(waited < Duration::from_secs(6), "{waited:?}");
    }
}
