use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, Write},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use axum::{body::Body, http::header, response::Response};
use chrono::NaiveDateTime;
use mainstay::cause;
use rand::{RngExt, distr::Alphanumeric};
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio_util::io::ReaderStream;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::album::services::AlbumService;
use crate::errors::app_error::AppError;

/// Most items one zip may hold.
pub const MAX_ZIP_ITEMS: usize = 10_000;
/// How long a prepared download stays valid.
const TOKEN_TTL: Duration = Duration::from_secs(15 * 60);
/// Bytes buffered between the zip writer and the response.
const PIPE_BYTES: usize = 256 * 1024;
/// Listed in the zip when some originals couldn't be read.
const MISSING_LIST_NAME: &str = "MISSING FILES.txt";

/// One file to put in a zip.
#[derive(Clone, Debug)]
pub struct ZipEntry {
    pub media_id: i32,
    pub filepath: String,
    /// Name inside the zip (made unique and safe when written).
    pub name: String,
    pub modified: Option<NaiveDateTime>,
    pub size: Option<i64>,
}

/// A download prepared by `prepare`, fetched once or more until it expires.
#[derive(Clone)]
struct Prepared {
    user_id: i32,
    filename: String,
    media_ids: Vec<i32>,
    created: Instant,
}

fn prepared() -> &'static Mutex<HashMap<String, Prepared>> {
    static PREPARED: OnceLock<Mutex<HashMap<String, Prepared>>> = OnceLock::new();
    PREPARED.get_or_init(Default::default)
}

pub struct ZipService {}

impl ZipService {
    /// Checks the items are the user's and remembers them under a new
    /// token, so the browser can fetch the zip with a plain GET (a native
    /// download, streamed to disk instead of into memory).
    /// Returns `(token, filename, count)`.
    pub async fn prepare(
        pool: &sqlx::PgPool,
        user_id: i32,
        media_ids: Option<Vec<i32>>,
        album_id: Option<i32>,
        name: Option<&str>,
    ) -> Result<(String, String, usize), AppError> {
        let (ids, default_name) = match (media_ids, album_id) {
            (Some(ids), None) => {
                if ids.is_empty() || ids.len() > MAX_ZIP_ITEMS {
                    return Err(AppError::BadRequest(format!(
                        "media_ids must have 1 to {MAX_ZIP_ITEMS} items"
                    )));
                }
                let owned = Self::owned_ids(pool, user_id, &ids).await?;
                // Keep the caller's order; drop repeats and anything not theirs.
                let mut seen = HashSet::new();
                let ids: Vec<i32> = ids
                    .into_iter()
                    .filter(|id| owned.contains(id) && seen.insert(*id))
                    .collect();
                if ids.is_empty() {
                    return Err(AppError::NotFound("Media not found".into()));
                }
                let name = format!("Photos {}", chrono::Local::now().format("%Y-%m-%d"));
                (ids, name)
            }
            (None, Some(album_id)) => {
                let album = AlbumService::get(pool, user_id, album_id).await?;
                let ids = Self::album_ids(pool, user_id, album_id).await?;
                if ids.is_empty() {
                    return Err(AppError::BadRequest("The album is empty".into()));
                }
                if ids.len() > MAX_ZIP_ITEMS {
                    return Err(AppError::BadRequest(format!(
                        "Albums of more than {MAX_ZIP_ITEMS} items can't be downloaded at once"
                    )));
                }
                (ids, album.name)
            }
            _ => {
                return Err(AppError::BadRequest(
                    "Send either media_ids or album_id".into(),
                ));
            }
        };

        // A Live Photo is two files: its clip goes right after it.
        let ids = Self::with_live_clips(pool, user_id, ids).await?;

        let filename = format!("{}.zip", Self::safe_name(name.unwrap_or(&default_name)));
        let token: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(32)
            .map(char::from)
            .collect();
        let count = ids.len();

        let mut map = prepared().lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, p| p.created.elapsed() < TOKEN_TTL);
        map.insert(
            token.clone(),
            Prepared {
                user_id,
                filename: filename.clone(),
                media_ids: ids,
                created: Instant::now(),
            },
        );

        Ok((token, filename, count))
    }

    async fn with_live_clips(
        pool: &sqlx::PgPool,
        user_id: i32,
        ids: Vec<i32>,
    ) -> Result<Vec<i32>, AppError> {
        let clips: HashMap<i32, i32> = sqlx::query!(
            r#"select p.id, p.live_video_id as "clip!" from media p
               join media v on v.id = p.live_video_id and v.deleted_at is null
               where p.user_id = $1 and p.id = any($2)"#,
            user_id,
            &ids
        )
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.id, r.clip))
        .collect();
        if clips.is_empty() {
            return Ok(ids);
        }
        let mut seen = HashSet::new();
        Ok(ids
            .into_iter()
            .flat_map(|id| std::iter::once(id).chain(clips.get(&id).copied()))
            .filter(|id| seen.insert(*id))
            .collect())
    }

    async fn owned_ids(
        pool: &sqlx::PgPool,
        user_id: i32,
        ids: &[i32],
    ) -> Result<HashSet<i32>, AppError> {
        // Trashed items too: the trash can download what it shows.
        let rows = sqlx::query_scalar!(
            r#"select id from media
               where user_id = $1 and deleted_at is null and id = any($2)"#,
            user_id,
            ids
        )
        .fetch_all(pool)
        .await?;
        Ok(rows.into_iter().collect())
    }

    async fn album_ids(
        pool: &sqlx::PgPool,
        user_id: i32,
        album_id: i32,
    ) -> Result<Vec<i32>, AppError> {
        // The album's live items, oldest first (the order they happened).
        let rows = sqlx::query_scalar!(
            r#"select a.id from media a
               join album_media am on am.media_id = a.id and am.album_id = $2
               left join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.user_id = $1 and a.deleted_at is null and a.trashed_at is null
               order by coalesce(b.taken_at, a.created_at), a.id"#,
            user_id,
            album_id
        )
        .fetch_all(pool)
        .await?;
        Ok(rows)
    }

    /// The prepared download behind `token`, if it's this user's and current.
    fn take(token: &str, user_id: i32) -> Option<Prepared> {
        let map = prepared().lock().unwrap_or_else(|e| e.into_inner());
        map.get(token)
            .filter(|p| p.user_id == user_id && p.created.elapsed() < TOKEN_TTL)
            .cloned()
    }

    /// Streams the zip for `token`. Items deleted since it was prepared are
    /// left out; originals that can't be read are listed in a text file.
    pub async fn download(
        pool: &sqlx::PgPool,
        user_id: i32,
        token: &str,
    ) -> Result<Response, AppError> {
        let prepared = Self::take(token, user_id)
            .ok_or_else(|| AppError::NotFound("Download expired; start it again".into()))?;

        let rows = sqlx::query!(
            r#"select a.id as "id!", a.filepath as "filepath!", a.filename as "filename!", a.created_at,
                      b.original_filename as "original_filename?",
                      b.taken_at_local as "taken_at_local?", b.size as "size?"
               from media a
               left join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.user_id = $1 and a.deleted_at is null and a.id = any($2)"#,
            user_id,
            &prepared.media_ids
        )
        .fetch_all(pool)
        .await?;
        let mut by_id: HashMap<i32, ZipEntry> = rows
            .into_iter()
            .map(|r| {
                (
                    r.id,
                    ZipEntry {
                        media_id: r.id,
                        filepath: r.filepath,
                        name: r.original_filename.unwrap_or(r.filename),
                        modified: r.taken_at_local.or(r.created_at.map(|t| t.naive_utc())),
                        size: r.size,
                    },
                )
            })
            .collect();
        let entries: Vec<ZipEntry> = prepared
            .media_ids
            .iter()
            .filter_map(|id| by_id.remove(id))
            .collect();

        let (reader, writer) = tokio::io::duplex(PIPE_BYTES);
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let pipe = PipeWriter {
                runtime,
                pipe: writer,
            };
            if let Err(e) = Self::write_zip(pipe, &entries) {
                // Usually the client went away; the response is cut short.
                tracing::debug!("Zip download stopped: {}", cause::of(&e.into()));
            }
        });

        let disposition = format!(
            "attachment; filename=\"{}\"; filename*=UTF-8''{}",
            prepared
                .filename
                .replace(|c: char| !c.is_ascii() || c == '"', "_"),
            percent_encode(&prepared.filename)
        );
        Response::builder()
            .header(header::CONTENT_TYPE, "application/zip")
            .header(header::CONTENT_DISPOSITION, disposition)
            .header(header::CACHE_CONTROL, "private, no-store")
            .body(Body::from_stream(ReaderStream::with_capacity(
                reader,
                64 * 1024,
            )))
            .map_err(|_| AppError::internal())
    }

    /// Writes `entries` as stored (uncompressed) files: photos and videos
    /// are already compressed, so this is fast and costs little space.
    pub fn write_zip<W: Write>(out: W, entries: &[ZipEntry]) -> zip::result::ZipResult<W> {
        let mut zip = ZipWriter::new_stream(out).set_auto_large_file();
        let mut used = HashSet::new();
        let mut missing = Vec::new();

        for entry in entries {
            let name = Self::unique_name(&entry.name, &mut used);
            let mut file = match File::open(&entry.filepath) {
                Ok(file) => file,
                Err(e) => {
                    tracing::warn!(
                        "Zip: can't read media {}: {}",
                        entry.media_id,
                        cause::of(&e.into())
                    );
                    missing.push(name);
                    continue;
                }
            };
            let mut options = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .large_file(entry.size.unwrap_or(0) >= u32::MAX as i64);
            if let Some(time) = entry.modified.and_then(|t| zip::DateTime::try_from(t).ok()) {
                options = options.last_modified_time(time);
            }
            zip.start_file(name, options)?;
            io::copy(&mut file, &mut zip)?;
        }

        if !missing.is_empty() {
            zip.start_file(
                MISSING_LIST_NAME,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )?;
            writeln!(
                zip,
                "These files couldn't be read from the server's storage, so they're not in \
                 this zip. Its Storage page lists problem files.\n"
            )?;
            for name in &missing {
                writeln!(zip, "{name}")?;
            }
        }

        Ok(zip.finish()?.into_inner())
    }

    /// A file name safe in any OS's file system: no path parts or control
    /// characters, and never empty.
    pub fn safe_name(name: &str) -> String {
        let cleaned: String = name
            .chars()
            .map(|c| match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                c if c.is_control() => '_',
                c => c,
            })
            .collect();
        let trimmed = cleaned.trim().trim_matches('.').trim();
        if trimmed.is_empty() {
            "file".into()
        } else {
            trimmed.chars().take(150).collect()
        }
    }

    /// `name`, or `name (2).ext`, `name (3).ext`… if already used
    /// (case-insensitively, as on Windows and macOS).
    fn unique_name(name: &str, used: &mut HashSet<String>) -> String {
        let name = Self::safe_name(name);
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name.as_str(), ""),
        };
        let mut candidate = name.clone();
        let mut n = 2;
        while !used.insert(candidate.to_lowercase()) {
            candidate = format!("{stem} ({n}){ext}");
            n += 1;
        }
        candidate
    }
}

/// Feeds the blocking zip writer's output into the async response.
struct PipeWriter {
    runtime: tokio::runtime::Handle,
    pipe: DuplexStream,
}

impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.runtime.block_on(self.pipe.write_all(buf))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.runtime.block_on(self.pipe.flush())
    }
}

/// RFC 5987 percent-encoding for `filename*`.
fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_and_unique() {
        assert_eq!(ZipService::safe_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(ZipService::safe_name("  ..  "), "file");
        assert_eq!(ZipService::safe_name("a:b?.jpg"), "a_b_.jpg");

        let mut used = HashSet::new();
        let names: Vec<String> = ["IMG_1.JPG", "img_1.jpg", "IMG_1.JPG", "notes", "notes"]
            .iter()
            .map(|n| ZipService::unique_name(n, &mut used))
            .collect();
        assert_eq!(
            names,
            [
                "IMG_1.JPG",
                "img_1 (2).jpg",
                "IMG_1 (3).JPG",
                "notes",
                "notes (2)"
            ]
        );
    }

    /// Zip64: an item over 4 GiB. Writes ~4.3 GB, so it's opt-in:
    /// `ZIP_BIG_DIR=/some/dir cargo test zips_files_over_4_gib -- --ignored`.
    #[test]
    #[ignore]
    fn zips_files_over_4_gib() {
        let dir = std::path::PathBuf::from(std::env::var("ZIP_BIG_DIR").expect("ZIP_BIG_DIR"));
        let big = dir.join("big.mov");
        // ZIP_BIG_BYTES overrides the size (e.g. to compare with small files).
        let size = std::env::var("ZIP_BIG_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or((u32::MAX as u64) + 64 * 1024 * 1024);
        File::create(&big).unwrap().set_len(size).unwrap(); // sparse
        let small = dir.join("small.jpg");
        std::fs::write(&small, b"jpeg").unwrap();

        let out = dir.join("out.zip");
        let entries = [
            ZipEntry {
                media_id: 1,
                filepath: big.to_string_lossy().into(),
                name: "big.mov".into(),
                modified: None,
                size: Some(size as i64),
            },
            ZipEntry {
                media_id: 2,
                filepath: small.to_string_lossy().into(),
                name: "small.jpg".into(),
                modified: None,
                size: Some(4),
            },
        ];
        ZipService::write_zip(io::BufWriter::new(File::create(&out).unwrap()), &entries).unwrap();

        let mut archive = zip::ZipArchive::new(File::open(&out).unwrap()).unwrap();
        assert_eq!(archive.by_index(0).unwrap().size(), size);
        assert_eq!(archive.by_index(1).unwrap().size(), 4);
        for path in [big, small] {
            std::fs::remove_file(path).unwrap();
        }
        // ZIP_BIG_KEEP=1 leaves out.zip for checking with other tools.
        if std::env::var("ZIP_BIG_KEEP").is_err() {
            std::fs::remove_file(out).unwrap();
        }
    }

    #[test]
    fn percent_encodes_filenames() {
        assert_eq!(
            percent_encode("Trip 2024 ü.zip"),
            "Trip%202024%20%C3%BC.zip"
        );
    }
}
