//! Turning the received chunks of an upload into a stored photo.
//!
//! In `{user}/temp/`:
//!
//! ```text
//! {key}/                  chunks still arriving (one-chunk uploads: {key}.{random}/)
//! {key}.finish-{random}/  every chunk is in; being finished, or waiting for another try
//! {key}.done              the result, remembered for a client that lost the answer
//! ```
//!
//! Finishing runs in a task of its own, so it goes on when the client disconnects. The chunks
//! are deleted last: after a failure, or when the server is stopped, everything is still there
//! for another try. Each folder's note fixes the photo's file name, so trying again never makes
//! a second copy. An earlier try can still be saving its rows; see `content_lock`.

use mainstay::cause;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    fs,
    sync::{OwnedSemaphorePermit, Semaphore, watch},
};

use crate::app::AppState;
use crate::auth::services::AuthService;
use crate::errors::app_error::AppError;
use crate::media::{
    enums::media_type_enum::MediaTypeEnum,
    models::{MediaMetadataModel, MediaModel},
    services::{
        CaptureDateService, DeviceDetailsService, FileDates, FileService, LivePhotoService,
        MediaMetadataService, MediaService, PhotoService, SimilarService, THUMBNAIL_SIZE,
        ThumbnailService, TrashService, VideoService, content_lock,
    },
};
use crate::storage::services::{DiskService, IntegrityService, Mark};
use crate::user::{models::UserModel, services::UserService};
use crate::utility::{durable, hex::to_hex};

const NOTE: &str = "note.json";
const FINISH: &str = ".finish-";
/// What versions before the note called a folder being finished.
const OLD_FINISH: &str = ".assembling";

/// How often leftovers are looked for.
const RETRY_TICK: Duration = Duration::from_secs(60);
/// A complete upload untouched for this long has no request about to finish it.
const SETTLED: Duration = Duration::from_secs(60);
const LONGEST_WAIT: Duration = Duration::from_secs(12 * 60 * 60);

/// What finishing an upload needs to know, kept with its chunks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadNote {
    pub original_file_name: String,
    pub total_chunks: usize,
    /// The file's last-modified time from the browser, a fallback date.
    pub last_modified: Option<chrono::DateTime<chrono::Utc>>,
    /// Only a client that names its uploads can ask for a result again: without an id,
    /// another photo with the same name would get this one's answer.
    pub has_upload_id: bool,
    /// The photo's file name on disk, set when finishing starts.
    pub stored_name: Option<String>,
}

/// A finished upload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinishedUpload {
    pub media_id: i32,
    /// The new file's name; `None` for a duplicate.
    pub file_id: Option<String>,
    /// The user already had this file; the new copy was discarded.
    pub duplicate: bool,
    /// That one was in the trash and has been taken out.
    pub restored: bool,
    /// Its stored file was missing or damaged and the new copy replaced it.
    pub repaired: bool,
}

/// A result, and which bytes it belongs to.
#[derive(Serialize, Deserialize)]
struct Remembered {
    last_chunk_sha256: String,
    result: FinishedUpload,
}

type FinishResult = Result<FinishedUpload, AppError>;
/// A user's id and a file's SHA-256.
type Content = (i32, String);

/// The uploads being finished, shared by requests and the background worker.
#[derive(Debug, Clone, Default)]
pub struct UploadFinisher(Arc<Shared>);

/// Transactions that hold a content's lock in Postgres at once. They can be long, because a
/// stored file is checked in them, so most of the pool's connections stay free for the rest.
const SAVING_AT_ONCE: usize = 4;

#[derive(Debug)]
struct Saving(Arc<Semaphore>);

impl Default for Saving {
    fn default() -> Self {
        Saving(Arc::new(Semaphore::new(SAVING_AT_ONCE)))
    }
}

#[derive(Debug, Default)]
struct Shared {
    running: Mutex<HashMap<PathBuf, watch::Receiver<Option<FinishResult>>>>,
    failed: Mutex<HashMap<PathBuf, Failure>>,
    /// One at a time per user and content, so the same photo sent twice at once is stored
    /// once.
    contents: Mutex<HashMap<Content, Arc<tokio::sync::Mutex<()>>>>,
    saving: Saving,
}

#[derive(Debug, Clone, Copy)]
struct Failure {
    tries: u32,
    next: Instant,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Before the `tries + 1`th try: 1 minute, 2, 4, up to 12 hours.
fn wait_after(tries: u32) -> Duration {
    RETRY_TICK
        .saturating_mul(1 << tries.saturating_sub(1).min(16))
        .min(LONGEST_WAIT)
}

impl UploadFinisher {
    /// Finishes the upload in `dir`, or joins whoever already does. It goes on when the
    /// caller goes away.
    async fn finish(&self, state: &AppState, user: &UserModel, dir: PathBuf) -> FinishResult {
        let mut result = {
            let mut running = lock(&self.0.running);
            match running.get(&dir) {
                Some(result) => result.clone(),
                None => {
                    let (tx, rx) = watch::channel(None);
                    running.insert(dir.clone(), rx.clone());
                    let (shared, state, user) = (self.0.clone(), state.clone(), user.clone());
                    let tasks = state.changes.clone();
                    tasks.spawn(async move {
                        let work = {
                            let (dir, user) = (dir.clone(), user.clone());
                            // Stored rows name who added them, as in a request.
                            tokio::spawn(AuthService::login(user.clone(), async move {
                                FinishService::store(&state, &user, &dir).await
                            }))
                        };
                        // A panic is a failed try like any other.
                        let result = work.await.unwrap_or_else(|_| Err(AppError::internal()));
                        shared.record(&dir, user.id, &result);
                        let _ = tx.send(Some(result));
                        lock(&shared.running).remove(&dir);
                    });
                    rx
                }
            }
        };
        let result = result.wait_for(|r| r.is_some()).await;
        match result {
            Ok(result) => result.clone().unwrap_or_else(|| Err(AppError::internal())),
            Err(_) => Err(AppError::internal()),
        }
    }

    fn is_running(&self, dir: &Path) -> bool {
        lock(&self.0.running).contains_key(dir)
    }

    fn forget(&self, dir: &Path) {
        lock(&self.0.failed).remove(dir);
    }

    fn is_due(&self, dir: &Path) -> bool {
        lock(&self.0.failed)
            .get(dir)
            .is_none_or(|f| f.next <= Instant::now())
    }

    /// To be held while a user's file with this content is stored or removed.
    pub(super) fn content(&self, user_id: i32, hash: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut contents = lock(&self.0.contents);
        // Those nobody holds any more.
        contents.retain(|_, m| Arc::strong_count(m) > 1);
        contents
            .entry((user_id, hash.to_string()))
            .or_default()
            .clone()
    }

    /// The transaction to store or remove files with these contents in, once how every earlier
    /// one ended is certain; see `content_lock`. Hold the locks of `content` first, and the
    /// permit as long as the transaction.
    pub(super) async fn begin(
        &self,
        db: &sqlx::PgPool,
        contents: &BTreeSet<Content>,
    ) -> Result<(OwnedSemaphorePermit, sqlx::PgTransaction<'static>), AppError> {
        let permit = self.0.saving.0.clone().acquire_owned().await;
        let permit = permit.map_err(|_| AppError::internal())?;
        Ok((permit, content_lock::begin(db, contents).await?))
    }
}

impl Shared {
    fn record(&self, dir: &Path, user_id: i32, result: &FinishResult) {
        let mut failed = lock(&self.failed);
        let Err(e) = result else {
            failed.remove(dir);
            return;
        };
        // Finished by another request just before this one looked.
        if !dir.join(NOTE).exists() {
            failed.remove(dir);
            return;
        }
        let tries = failed.get(dir).map_or(0, |f| f.tries) + 1;
        let wait = wait_after(tries);
        failed.insert(
            dir.to_path_buf(),
            Failure {
                tries,
                next: Instant::now() + wait,
            },
        );
        // Never the file's name: it can be private.
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        tracing::error!(
            "Upload {name} of user {user_id} is complete but couldn't be finished (try {tries}): \
             {}. Its chunks are kept; next try in {} min",
            e.for_log(),
            wait.as_secs() / 60
        );
    }
}

/// A folder of chunks: the first part of its name.
fn key_of(dir_name: &str) -> &str {
    dir_name.split('.').next().unwrap_or_default()
}

fn random() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| AppError::internal())?
}

pub struct FinishService {}

impl FinishService {
    /// Where an upload's chunks are collected. A one-chunk upload gets a folder of its own:
    /// it has nothing to wait for, and another photo with the same name can't get into it.
    pub fn receiving_dir(temp_dir: &Path, key: &str, total_chunks: usize) -> PathBuf {
        if total_chunks == 1 {
            temp_dir.join(format!("{key}.{}", random()))
        } else {
            temp_dir.join(key)
        }
    }

    /// Saves a chunk, with the note if it is the first. Synced, so a power cut can lose a
    /// chunk but never leave half of one to be built into a photo.
    pub async fn save_chunk(
        dir: &Path,
        note: &UploadNote,
        number: usize,
        data: Vec<u8>,
    ) -> Result<(), AppError> {
        let (dir, note) = (dir.to_path_buf(), note.clone());
        blocking(move || {
            // The folder goes away when another request starts finishing it: make it again.
            for last_try in [false, false, true] {
                let saved = (|| {
                    std::fs::create_dir_all(&dir)?;
                    if !dir.join(NOTE).exists() {
                        durable::write(&dir.join(NOTE), &serde_json::to_vec(&note)?)?;
                    }
                    durable::write(&dir.join(format!("chunk_{number}")), &data)
                })();
                match saved {
                    Err(e) if e.kind() == io::ErrorKind::NotFound && !last_try => {}
                    other => return Ok(other?),
                }
            }
            Ok(())
        })
        .await
    }

    /// The upload's size once every chunk has arrived, else `None`. Only valid
    /// `chunk_{0..total}` files are ever saved, so counting them is enough.
    pub async fn complete_size(dir: &Path, total_chunks: usize) -> io::Result<Option<u64>> {
        let mut entries = match fs::read_dir(dir).await {
            Ok(entries) => entries,
            // Another request has started finishing it.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let (mut count, mut size) = (0, 0);
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("chunk_") && !name.ends_with(durable::PART) {
                count += 1;
                size += entry.metadata().await.map(|m| m.len()).unwrap_or(0);
            }
        }
        Ok((count == total_chunks).then_some(size))
    }

    /// Finishes a complete upload. `None` if another request got to it first.
    pub async fn claim_and_finish(
        state: &AppState,
        user: &UserModel,
        dir: &Path,
    ) -> Result<Option<FinishedUpload>, AppError> {
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        let claimed = dir.with_file_name(format!("{}{FINISH}{}", key_of(&name), random()));
        match fs::rename(dir, &claimed).await {
            Ok(()) => state.uploads.finish(state, user, claimed).await.map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The answer for a client that sends its last chunk again: from the upload being
    /// finished, one that failed (it is tried again now), or one finished before. Only when
    /// `chunk` is byte for byte the one received then.
    pub async fn earlier_result(
        state: &AppState,
        user: &UserModel,
        temp_dir: &Path,
        key: &str,
        number: usize,
        chunk: &[u8],
    ) -> Result<Option<FinishedUpload>, AppError> {
        let prefix = format!("{key}{FINISH}");
        let mut entries = fs::read_dir(temp_dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            if !entry.file_name().to_string_lossy().starts_with(&prefix) {
                continue;
            }
            let dir = entry.path();
            // Gone if it has just been finished: then it is remembered, below.
            if fs::read(dir.join(format!("chunk_{number}")))
                .await
                .is_ok_and(|kept| kept == chunk)
            {
                match state.uploads.finish(state, user, dir.clone()).await {
                    // Finished between looking and joining: it is remembered, below.
                    Err(_) if !dir.join(NOTE).exists() => break,
                    result => return result.map(Some),
                }
            }
        }

        let Ok(done) = fs::read(temp_dir.join(format!("{key}.done"))).await else {
            return Ok(None);
        };
        let Ok(done) = serde_json::from_slice::<Remembered>(&done) else {
            return Ok(None);
        };
        let safe = done.last_chunk_sha256 == sha256(chunk)
            && Self::is_safe(state, user, done.result.media_id).await?;
        Ok(safe.then_some(done.result))
    }

    /// Whether the photo is in the user's library, not the trash, with its file intact.
    async fn is_safe(state: &AppState, user: &UserModel, media_id: i32) -> Result<bool, AppError> {
        let media = match MediaService::check_media_access(&state.db, media_id, user.id).await {
            Ok(media) if media.trashed_at.is_none() => media,
            Ok(_) | Err(sqlx::Error::RowNotFound) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let metadata = match MediaMetadataService::get_metadata_for_media(&state.db, media_id).await
        {
            Ok(metadata) if metadata.hash.is_some() => metadata,
            Ok(_) | Err(sqlx::Error::RowNotFound) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let file = PathBuf::from(media.filepath);
        Ok(
            IntegrityService::check_file(file, metadata.size, metadata.hash)
                .await
                .is_none(),
        )
    }

    /// Stores the upload in `dir`, then deletes its chunks. Safe to run again after stopping
    /// at any point.
    async fn store(state: &AppState, user: &UserModel, dir: &Path) -> FinishResult {
        let disk = state.check_uploads().await?;
        let note = match fs::read(dir.join(NOTE)).await {
            Ok(note) => note,
            // Another request has just finished it; not an error worth logging.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(AppError::internal()),
            Err(e) => return Err(e.into()),
        };
        let mut note: UploadNote = serde_json::from_slice(&note)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let name = match &note.stored_name {
            Some(name) => name.clone(),
            None => {
                let name = FileService::sanitize_filename(&note.original_file_name);
                note.stored_name = Some(name.clone());
                let (path, bytes) = (dir.join(NOTE), serde_json::to_vec(&note));
                let bytes = bytes.map_err(io::Error::from)?;
                blocking(move || Ok(durable::write(&path, &bytes)?)).await?;
                name
            }
        };

        let (result, new_media) =
            match MediaService::find_by_filename(&state.db, user.id, &name).await? {
                // Stopped after its rows were written, before the chunks were deleted.
                Some(media) => {
                    let metadata =
                        MediaMetadataService::get_metadata_for_media(&state.db, media.id).await?;
                    (Self::created(&media), Some((media, metadata)))
                }
                None => Self::store_file(state, user, dir, &name, &note, &disk).await?,
            };

        if note.has_upload_id {
            Self::remember(dir, &note, &result).await?;
        }
        Self::drop_older_copies(state, dir).await;
        Self::remove_chunks(dir).await;

        // Extras: the photo is safe, and they are made again on demand.
        if let Some((media, metadata)) = new_media {
            Self::make_previews(state, user, &media, &metadata).await;
        }
        Ok(result)
    }

    /// The note goes first: a folder without one is rubbish for the sweep, so stopping halfway
    /// doesn't leave something that looks like an upload.
    async fn remove_chunks(dir: &Path) {
        let _ = fs::remove_file(dir.join(NOTE)).await;
        if let Err(e) = fs::remove_dir_all(dir).await {
            tracing::warn!(
                "Could not remove the chunks of a finished upload: {}",
                cause::of(&e.into())
            );
        }
    }

    /// Deletes earlier failed tries of the upload in `dir`, just finished, when they hold the
    /// same chunks. Finished later, they could bring back a photo deleted since.
    async fn drop_older_copies(state: &AppState, dir: &Path) {
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        let prefix = format!("{}{FINISH}", key_of(&name));
        let Some(Ok(mut entries)) = async { Some(fs::read_dir(dir.parent()?).await) }.await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let other = entry.path();
            if other == dir
                || !entry.file_name().to_string_lossy().starts_with(&prefix)
                || state.uploads.is_running(&other)
            {
                continue;
            }
            let (a, b) = (dir.to_path_buf(), other.clone());
            if blocking(move || Ok(same_chunks(&a, &b)?))
                .await
                .is_ok_and(|same| same)
            {
                Self::remove_chunks(&other).await;
                state.uploads.forget(&other);
            }
        }
    }

    fn created(media: &MediaModel) -> FinishedUpload {
        FinishedUpload {
            media_id: media.id,
            file_id: Some(media.filename.clone()),
            duplicate: false,
            restored: false,
            repaired: false,
        }
    }

    async fn store_file(
        state: &AppState,
        user: &UserModel,
        dir: &Path,
        name: &str,
        note: &UploadNote,
        disk: &Mark,
    ) -> Result<(FinishedUpload, Option<(MediaModel, MediaMetadataModel)>), AppError> {
        // The whole file is a second copy, next to the chunks.
        let size = Self::complete_size(dir, note.total_chunks)
            .await?
            .ok_or_else(|| {
                tracing::error!("A complete upload has lost chunks");
                AppError::internal()
            })?;
        DiskService::ensure_space(&state.upload_dir, size, state.min_free_bytes)?;

        let whole = dir.join(name);
        {
            let (dir, whole, total) = (dir.to_path_buf(), whole.clone(), note.total_chunks);
            blocking(move || Ok(Self::assemble(&dir, &whole, total)?)).await?;
        }
        let metadata = Self::extract_metadata(
            whole.clone(),
            note.original_file_name.clone(),
            note.last_modified,
            state.timezone,
        )
        .await?;
        let hash = metadata.hash.clone().ok_or_else(AppError::internal)?;

        let content = state.uploads.content(user.id, &hash);
        let _only_one = content.lock().await;

        let user_dir = UserService::user_dir(&state.upload_dir, user);
        let final_path = user_dir.join(name);

        // From here on, only `tx` is used, and how every earlier try ended is certain.
        let content = [(user.id, hash.clone())].into();
        let (_permit, mut tx) = state.uploads.begin(&state.db, &content).await?;
        if let Some(media) = MediaService::find_by_filename(&mut *tx, user.id, name).await? {
            // An earlier try was saved after all, since `store` looked.
            let metadata = MediaMetadataService::get_metadata_for_media(&mut *tx, media.id).await?;
            return Ok((Self::created(&media), Some((media, metadata))));
        }
        if let Some((existing, in_trash)) =
            MediaService::find_by_hash(&mut *tx, user.id, &hash).await?
        {
            let existing = (existing, in_trash);
            let result =
                Self::keep_existing(state, &mut tx, user, existing, &whole, &metadata, disk)
                    .await?;
            // From an earlier try whose rows were never written. When in doubt it stays.
            let path = final_path.to_string_lossy();
            if !MediaService::is_file_in_use(&mut *tx, user.id, name, &path).await? {
                let _ = fs::remove_file(&final_path).await;
            }
            tx.commit().await?;
            if result.restored || result.repaired {
                // A video may need a new playback copy.
                state.playback.wake();
            }
            return Ok((result, None));
        }

        {
            let (root, user_dir) = (state.upload_dir.clone(), user_dir.clone());
            let final_path = final_path.clone();
            blocking(move || {
                std::fs::rename(&whole, &final_path)?;
                durable::sync_dir(&user_dir)?;
                // The user's own folder may be new, too.
                Ok(durable::sync_dir(&root)?)
            })
            .await?;
        }

        // On any failure from here the file stays: whether a failed commit was saved can't be
        // known, and the next try uses the same name.
        let media_type = metadata
            .mime_type
            .as_deref()
            .map_or(MediaTypeEnum::Unknown, MediaTypeEnum::from_mime);
        let media = MediaService::create_media(
            &mut *tx,
            user,
            name,
            &final_path.to_string_lossy(),
            media_type as i32,
        )
        .await?;
        MediaMetadataService::create_metadata(&mut *tx, &media, &metadata).await?;
        if let Some(id) = &metadata.content_identifier {
            // The other half of a Live Photo may already be here.
            LivePhotoService::pair(&mut tx, &media, id).await?;
        }
        tx.commit().await?;

        Ok((Self::created(&media), Some((media, metadata))))
    }

    /// The user already has this file: makes sure the stored one is intact and in the library.
    async fn keep_existing(
        state: &AppState,
        tx: &mut sqlx::PgConnection,
        user: &UserModel,
        (media_id, in_trash): (i32, bool),
        new_file: &Path,
        metadata: &MediaMetadataModel,
        disk: &Mark,
    ) -> FinishResult {
        tracing::info!(
            "Duplicate upload by user {} matches media {media_id}{}",
            user.id,
            if in_trash {
                " (restored from trash)"
            } else {
                ""
            }
        );
        let repaired =
            Self::repair_if_damaged(state, tx, user, media_id, new_file, metadata, disk).await?;

        // Uploading a trashed file again means the user wants it back.
        let restored = in_trash && TrashService::restore_in(tx, media_id, user.id).await?;

        // Trashed or deleted meanwhile: the next try sees that and stores it.
        let media = MediaService::check_media_access(&mut *tx, media_id, user.id).await;
        if !media.is_ok_and(|m| m.trashed_at.is_none()) {
            tracing::warn!("Media {media_id} was removed while a copy of it was uploaded");
            return Err(AppError::internal());
        }
        Ok(FinishedUpload {
            media_id,
            file_id: None,
            duplicate: true,
            restored,
            repaired,
        })
    }

    /// If the stored copy of `media_id` is missing or no longer matches its
    /// recorded size and hash, moves the newly uploaded identical file
    /// (`new_file`) into its place. Returns whether it did.
    async fn repair_if_damaged(
        state: &AppState,
        tx: &mut sqlx::PgConnection,
        user: &UserModel,
        media_id: i32,
        new_file: &Path,
        metadata: &MediaMetadataModel,
        disk: &Mark,
    ) -> Result<bool, AppError> {
        let existing = MediaService::check_media_access(&mut *tx, media_id, user.id).await?;
        let stored = PathBuf::from(&existing.filepath);

        let problem =
            IntegrityService::check_file(stored.clone(), metadata.size, metadata.hash.clone())
                .await;
        if let Some(problem) = &problem {
            // It may only look missing.
            disk.check().await?;
            tracing::warn!(
                "Repairing media {media_id} from a re-upload: {}",
                problem.detail
            );
            let new_file = new_file.to_path_buf();
            blocking(move || {
                let folder = stored.parent().unwrap_or(Path::new("."));
                std::fs::create_dir_all(folder)?;
                // The same filesystem, so never a half-written file in place of the old one.
                // `new_file` is already synced.
                std::fs::rename(&new_file, &stored)?;
                Ok(durable::sync_dir(folder)?)
            })
            .await?;

            // The thumbnail, previews and playback copy may have been made from
            // the damaged copy.
            for derived in FileService::derived_paths(&state.upload_dir, user, &existing.filename) {
                let _ = fs::remove_file(derived).await;
            }
            if existing.media_type == MediaTypeEnum::Video {
                MediaMetadataService::reset_playback(&mut *tx, media_id).await?;
            }
        }

        // The file is intact now, whatever the last scan or an earlier try found.
        IntegrityService::clear_media_issues(&mut *tx, media_id).await?;
        Ok(problem.is_some())
    }

    /// Joins the chunks into `whole`, on disk for good when it returns.
    fn assemble(dir: &Path, whole: &Path, total_chunks: usize) -> io::Result<()> {
        let mut out = File::create(whole)?;
        for number in 0..total_chunks {
            let mut chunk = File::open(dir.join(format!("chunk_{number}")))?;
            io::copy(&mut chunk, &mut out)?;
        }
        out.sync_all()
    }

    /// Keeps the result for a client that didn't get the answer. The hourly sweep removes it.
    async fn remember(
        dir: &Path,
        note: &UploadNote,
        result: &FinishedUpload,
    ) -> Result<(), AppError> {
        let last_chunk = fs::read(dir.join(format!("chunk_{}", note.total_chunks - 1))).await?;
        let bytes = serde_json::to_vec(&Remembered {
            last_chunk_sha256: sha256(&last_chunk),
            result: result.clone(),
        })
        .map_err(io::Error::from)?;
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        let path = dir.with_file_name(format!("{}.done", key_of(&name)));
        blocking(move || Ok(durable::write(&path, &bytes)?)).await
    }

    async fn make_previews(
        state: &AppState,
        user: &UserModel,
        media: &MediaModel,
        metadata: &MediaMetadataModel,
    ) {
        if state.check_uploads().await.is_err() {
            return;
        }
        let paths = FileService::thumbnail_path(&state.upload_dir, user, &media.filename).and_then(
            |thumbnail| {
                FileService::preview_path(&state.upload_dir, user, &media.filename, 0)
                    .map(|preview| (thumbnail, preview))
            },
        );
        let Ok((thumbnail_path, preview_path)) = paths else {
            return;
        };

        let thumbnail = match media.media_type {
            MediaTypeEnum::Photo => {
                let expected = PhotoService::expected_dims(metadata.width, metadata.height);

                // Formats like HEIC get a browser-viewable copy now, so the
                // first view doesn't wait for a conversion.
                let mime_type = metadata.mime_type.as_deref().unwrap_or_default();
                if !PhotoService::is_browser_displayable(mime_type)
                    && let Err(e) = PhotoService::generate_photo_preview(
                        media.id,
                        &media.filepath,
                        preview_path,
                        expected,
                        0,
                    )
                    .await
                {
                    tracing::warn!(
                        "Preview generation failed for media {}: {}",
                        media.id,
                        e.for_log()
                    );
                }

                PhotoService::generate_photo_thumbnail(
                    media.id,
                    &media.filepath,
                    thumbnail_path,
                    expected,
                    0,
                )
                .await
            }
            MediaTypeEnum::Video => {
                // Browser-friendly copy, made in the background.
                state.playback.wake();
                VideoService::generate_video_thumbnail(
                    media.id,
                    &media.filepath,
                    thumbnail_path,
                    THUMBNAIL_SIZE,
                )
                .await
            }
            MediaTypeEnum::Unknown => return,
        };

        match thumbnail {
            Ok(path) => {
                ThumbnailService::remember_size(&state.db, media.id, &path).await;
                if media.media_type == MediaTypeEnum::Photo {
                    SimilarService::record_thumbnail(&state.db, media.id, path).await;
                }
            }
            // Thumbnails are regenerated on demand, so this is not fatal.
            Err(e) => {
                tracing::warn!(
                    "Thumbnail generation failed for media {}: {}",
                    media.id,
                    e.for_log()
                );
            }
        }
    }

    /// MIME sniffing, EXIF/ffprobe and hashing are all blocking, so run them off the runtime.
    async fn extract_metadata(
        filepath: PathBuf,
        original_filename: String,
        last_modified: Option<chrono::DateTime<chrono::Utc>>,
        timezone: chrono_tz::Tz,
    ) -> Result<MediaMetadataModel, AppError> {
        let file = filepath.clone();
        let mime_type = blocking(move || {
            Ok(infer::get_from_path(&file)?
                .map(|t| t.mime_type().to_string())
                .unwrap_or_else(|| "application/octet-stream".to_string()))
        })
        .await?;
        let probe = if mime_type.starts_with("video/") {
            VideoService::probe(&filepath).await?
        } else {
            None
        };

        blocking(move || {
            let path = filepath.to_string_lossy().to_string();

            let size = std::fs::metadata(&filepath)?.len() as i64;

            let mut metadata = MediaMetadataModel {
                mime_type: Some(mime_type.clone()),
                size: Some(size),
                original_filename: Some(original_filename),
                file_modified_at: last_modified,
                // Without it, neither duplicates nor damage could be found later.
                hash: Some(FileService::generate_file_hash(&filepath)?),
                ..Default::default()
            };

            let dates = if mime_type.starts_with("image/") {
                // The upload's folder; see `Shared::record`.
                let upload = filepath.parent().and_then(Path::file_name);
                let name = format!("upload {}", upload.unwrap_or_default().to_string_lossy());
                PhotoService::extract_photo_metadata(&path, &name, &mut metadata)
            } else {
                probe.map_or_else(FileDates::default, |probe| {
                    VideoService::extract_video_metadata(probe, &mut metadata)
                })
            };
            CaptureDateService::apply(&mut metadata, dates, timezone);
            metadata.subtypes = DeviceDetailsService::guess_subtypes(
                metadata.original_filename.as_deref().unwrap_or_default(),
                &mime_type,
                metadata.camera_make.as_deref(),
            );

            Ok(metadata)
        })
        .await
    }

    /// Whether `dir` holds every chunk of an upload. The sweep must not delete such a folder:
    /// the client may think its photo is safe.
    pub async fn is_complete(dir: &Path) -> bool {
        let Ok(note) = fs::read(dir.join(NOTE)).await else {
            return false;
        };
        let Ok(note) = serde_json::from_slice::<UploadNote>(&note) else {
            return false;
        };
        // When in doubt, keep it.
        Self::complete_size(dir, note.total_chunks)
            .await
            .map_or(true, |size| size.is_some())
    }

    /// Finishes what earlier requests, or a stopped server, left complete: now, and then as
    /// each upload's next try is due. Never ends.
    pub async fn finish_all_leftovers(state: Arc<AppState>) -> Result<(), AppError> {
        let mut recovered = false;
        loop {
            // The disk may come back later.
            if !recovered && state.check_uploads().await.is_ok() {
                Self::recover_old_folders(&state.upload_dir).await;
                recovered = true;
            }
            match Self::finish_leftovers(&state, SETTLED).await {
                Ok(0) => {}
                Ok(n) => tracing::info!("Finished {n} upload(s) left complete"),
                Err(e) => {
                    tracing::warn!("Looking for unfinished uploads failed: {}", e.for_log())
                }
            }
            tokio::time::sleep(RETRY_TICK).await;
        }
    }

    /// Finishes every complete upload whose next try is due; returns how many. `settled`: how
    /// long one nobody has started finishing must have been left alone.
    pub async fn finish_leftovers(state: &AppState, settled: Duration) -> Result<usize, AppError> {
        state.check_uploads().await?;
        let mut finished = 0;
        for (user_uuid, dir) in Self::upload_folders(&state.upload_dir).await? {
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            let started = name.contains(FINISH);
            let due = if started {
                state.uploads.is_due(&dir)
            } else {
                age(&dir).await >= settled
            };
            if !due || !Self::is_complete(&dir).await {
                continue;
            }
            let Some(user) = UserService::find_owner(&state.db, user_uuid).await? else {
                continue;
            };
            // Failures are logged where they happen.
            let result = if started {
                state.uploads.finish(state, &user, dir).await.map(Some)
            } else {
                Self::claim_and_finish(state, &user, &dir).await
            };
            finished += usize::from(matches!(result, Ok(Some(_))));
        }
        Ok(finished)
    }

    /// Folders an older version was finishing when it stopped. They don't say what file they
    /// are, so they become plain chunks again, for the client's next try.
    pub async fn recover_old_folders(upload_dir: &Path) {
        let folders = match Self::upload_folders(upload_dir).await {
            Ok(folders) => folders,
            Err(e) => {
                tracing::warn!(
                    "Looking for unfinished uploads failed: {}",
                    cause::of(&e.into())
                );
                return;
            }
        };
        for (_, dir) in folders {
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            let Some(key) = name.strip_suffix(OLD_FINISH) else {
                continue;
            };
            let receiving = dir.with_file_name(key);
            if !receiving.exists()
                && let Err(e) = fs::rename(&dir, &receiving).await
            {
                tracing::warn!(
                    "Could not recover an unfinished upload: {}",
                    cause::of(&e.into())
                );
            }
        }
    }

    /// Every folder in every user's `temp/`.
    async fn upload_folders(upload_dir: &Path) -> io::Result<Vec<(uuid::Uuid, PathBuf)>> {
        let mut found = Vec::new();
        let mut users = match fs::read_dir(upload_dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(found),
            Err(e) => return Err(e),
        };
        while let Some(user) = users.next_entry().await? {
            let Ok(uuid) = user.file_name().to_string_lossy().parse() else {
                continue;
            };
            let Ok(mut uploads) = fs::read_dir(user.path().join("temp")).await else {
                continue;
            };
            while let Some(upload) = uploads.next_entry().await? {
                if upload.file_type().await.is_ok_and(|t| t.is_dir()) {
                    found.push((uuid, upload.path()));
                }
            }
        }
        Ok(found)
    }
}

/// Whether two folders hold the same chunks, byte for byte.
fn same_chunks(a: &Path, b: &Path) -> io::Result<bool> {
    let chunks = |dir: &Path| -> io::Result<Vec<std::ffi::OsString>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let name = entry?.file_name();
            if name.to_string_lossy().starts_with("chunk_") {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    };
    let names = chunks(a)?;
    if names != chunks(b)? {
        return Ok(false);
    }
    for name in names {
        if std::fs::read(a.join(&name))? != std::fs::read(b.join(&name))? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    to_hex(&Sha256::digest(bytes))
}

/// How long since `path` last changed; none if that can't be told.
async fn age(path: &Path) -> Duration {
    fs::metadata(path)
        .await
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_file_that_cannot_be_read_and_hashed_is_not_accepted() {
        let dir = tempfile::tempdir().unwrap();
        for path in [dir.path().to_path_buf(), dir.path().join("missing")] {
            let result =
                FinishService::extract_metadata(path, "a.png".into(), None, chrono_tz::UTC).await;
            assert!(result.is_err());
        }
    }

    #[test]
    fn waits_get_longer_up_to_half_a_day() {
        let minutes = |tries| wait_after(tries).as_secs() / 60;
        assert_eq!([1, 2, 3, 4].map(minutes), [1, 2, 4, 8]);
        assert_eq!([11, 100, u32::MAX].map(minutes), [720; 3]);
    }
}
