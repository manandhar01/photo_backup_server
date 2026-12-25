use rand::{distr::Alphanumeric, RngExt};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufReader, Read},
    path::{Path, PathBuf},
};

use crate::errors::app_error::AppError;
use crate::user::{models::UserModel, services::UserService};
use crate::utility::hex::to_hex;

/// Longest part of a stored name that comes from the client. File systems allow 255 bytes; the
/// random prefix takes 22, and names made from it (`.r270.jpg.part`) up to 14 more.
const MAX_NAME_BYTES: usize = 200;

pub struct FileService {}

impl FileService {
    pub fn generate_file_hash(path: impl AsRef<Path>) -> Result<String, AppError> {
        let file = File::open(path)
            .map_err(|_| AppError::InternalServerError("Failed to open file".into()))?;

        let mut bufreader = BufReader::new(file);
        let mut hasher = Sha256::new();

        let mut buffer = [0u8; 8192];
        loop {
            let bytes_read = bufreader
                .read(&mut buffer)
                .map_err(|_| AppError::InternalServerError("Failed to generate hash".into()))?;

            if bytes_read == 0 {
                break;
            }

            hasher.update(&buffer[..bytes_read]);
        }

        let result = hasher.finalize();

        Ok(to_hex(&result))
    }

    pub fn sanitize_filename(filename: &str) -> String {
        let unsafe_chars = ['<', '>', ':', '"', '/', '\\', '|', '?', '*', '\0'];

        let mut sanitized: String = filename
            .chars()
            .map(|c| {
                if unsafe_chars.contains(&c) || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();

        // Strip leading dots so the name can never be "." / ".." or a hidden file.
        sanitized = sanitized.trim().trim_start_matches('.').to_string();
        sanitized = Self::shorten(&sanitized, MAX_NAME_BYTES).trim().to_string();

        if sanitized.is_empty() {
            sanitized = "default_filename".to_string();
        }

        let prefix = Self::generate_random_prefix(8);

        format!("{prefix}{sanitized}")
    }

    /// `name` in at most `max` bytes, cut between characters, with its extension if it has one.
    fn shorten(name: &str, max: usize) -> String {
        if name.len() <= max {
            return name.to_string();
        }
        let extension = name
            .rfind('.')
            .map(|dot| &name[dot..])
            .filter(|e| e.len() <= 10 && e[1..].chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or_default();
        let end = name.floor_char_boundary(max - extension.len());
        format!("{}{extension}", name[..end].trim_end())
    }

    /// `{upload_dir}/{user_uuid}/thumbnails/{stem}.webp` for a stored media filename.
    pub fn thumbnail_path(
        upload_dir: &Path,
        user: &UserModel,
        filename: &str,
    ) -> Result<PathBuf, AppError> {
        let stem = Path::new(filename)
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| AppError::InternalServerError("Invalid filename".into()))?;

        Ok(UserService::user_dir(upload_dir, user)
            .join("thumbnails")
            .join(format!("{stem}.webp")))
    }

    /// `{upload_dir}/{user_uuid}/previews/{stem}.jpg`: a browser-viewable copy
    /// of photos in formats browsers can't display (e.g. HEIC).
    pub fn preview_path(
        upload_dir: &Path,
        user: &UserModel,
        filename: &str,
        rotation: i16,
    ) -> Result<PathBuf, AppError> {
        let stem = Path::new(filename)
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| AppError::InternalServerError("Invalid filename".into()))?;

        // Each rotation has its own preview, so turning a photo never
        // serves a stale one.
        let name = match rotation {
            0 => format!("{stem}.jpg"),
            r => format!("{stem}.r{r}.jpg"),
        };
        Ok(UserService::user_dir(upload_dir, user)
            .join("previews")
            .join(name))
    }

    /// `{upload_dir}/{user_uuid}/previews/{stem}.mp4`: a browser-friendly
    /// H.264 copy of a video browsers can't play as stored (e.g. iPhone HEVC).
    pub fn playback_path(
        upload_dir: &Path,
        user: &UserModel,
        filename: &str,
    ) -> Result<PathBuf, AppError> {
        let stem = Path::new(filename)
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| AppError::InternalServerError("Invalid filename".into()))?;

        Ok(UserService::user_dir(upload_dir, user)
            .join("previews")
            .join(format!("{stem}.mp4")))
    }

    /// Every file derived from an original: its thumbnail, a preview for
    /// each rotation and a video's playback copy (most won't exist).
    pub fn derived_paths(upload_dir: &Path, user: &UserModel, filename: &str) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = Self::thumbnail_path(upload_dir, user, filename)
            .into_iter()
            .collect();
        for rotation in [0, 90, 180, 270] {
            paths.extend(Self::preview_path(upload_dir, user, filename, rotation));
        }
        paths.extend(Self::playback_path(upload_dir, user, filename));
        paths
    }

    /// Opaque, filesystem-safe key for an in-progress upload. Client input is
    /// hashed so it can never influence the path. `upload_id` (sent by the
    /// client per upload) keeps two uploads of the same name and size apart.
    pub fn upload_session_key(
        original_file_name: &str,
        total_chunks: usize,
        upload_id: Option<&str>,
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(original_file_name.as_bytes());
        hasher.update(b"\0");
        hasher.update(total_chunks.to_le_bytes());
        if let Some(id) = upload_id {
            hasher.update(b"\0");
            hasher.update(id.as_bytes());
        }

        to_hex(&hasher.finalize())
    }

    fn generate_random_prefix(length: usize) -> String {
        let random_str: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(length)
            .map(char::from)
            .collect();

        format!("{}_{}", random_str, chrono::Utc::now().timestamp_millis())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_traversal_and_separators() {
        let name = FileService::sanitize_filename("../../etc/passwd");
        assert!(!name.contains('/'));
        assert!(!name.contains('\\'));
        assert!(name.ends_with("_etc_passwd"));
        assert_ne!(FileService::sanitize_filename(".."), "..");
    }

    #[test]
    fn sanitize_leaves_room_for_every_name_made_from_it() {
        // One, two, three and four bytes a letter; Linux allows 255 bytes, not letters.
        for letter in ["a", "é", "फ", "😀"] {
            for extension in ["", ".jpg", ".notreallyanextension"] {
                let name =
                    FileService::sanitize_filename(&format!("{}{extension}", letter.repeat(1000)));
                let stem = Path::new(&name).file_stem().unwrap().to_str().unwrap();
                // The longest one: a turned photo's preview while it is written.
                let longest = format!("{stem}.r270.jpg.part");
                assert!(longest.len() <= 255, "{} bytes", longest.len());
                assert!(name.len() + ".part".len() <= 255, "{} bytes", name.len());
                assert!(name.len() > 200, "cut more than needed: {}", name.len());
            }
        }
    }

    #[test]
    fn sanitize_keeps_the_extension_of_a_long_name() {
        let name = FileService::sanitize_filename(&format!("{}.jpg", "फोटो ".repeat(60)));
        assert!(name.ends_with(".jpg"), "{name}");
        assert!(name.contains("फोटो फोटो"), "{name}");
        assert!(FileService::sanitize_filename("छोटो नाम.jpg").ends_with("छोटो नाम.jpg"));
    }

    #[test]
    fn upload_session_key_is_hex() {
        let key = FileService::upload_session_key("../../evil", 3, Some("abc"));
        assert_eq!(key.len(), 64);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn upload_session_key_separates_upload_ids() {
        let a = FileService::upload_session_key("IMG_0001.jpg", 2, Some("first"));
        let b = FileService::upload_session_key("IMG_0001.jpg", 2, Some("second"));
        let legacy = FileService::upload_session_key("IMG_0001.jpg", 2, None);
        assert_ne!(a, b);
        assert_ne!(a, legacy);
        assert_eq!(
            a,
            FileService::upload_session_key("IMG_0001.jpg", 2, Some("first"))
        );
    }
}
