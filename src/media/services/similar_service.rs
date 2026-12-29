use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use image::{DynamicImage, imageops::FilterType};

use crate::errors::app_error::AppError;
use crate::media::{
    dtos::{SimilarGroupDto, SimilarResponseDto},
    enums::media_type_enum::MediaTypeEnum,
    models::MediaModel,
    services::{FileService, MediaMetadataService, MediaService, PhotoService, ThumbnailService},
};
use crate::storage::services::{Folder, FolderService};
use crate::user::models::UserModel;

/// Default and largest allowed `max_distance`.
pub const DEFAULT_MAX_DISTANCE: u32 = 6;
const LARGEST_MAX_DISTANCE: u32 = 16;
/// Most groups returned at once; resolving some shows the next ones.
const MAX_GROUPS: usize = 200;
/// Most photos one dismissal may cover.
pub const MAX_DISMISS: usize = 100;
/// A hash with fewer bits set than this (or that many unset) comes from an
/// almost featureless picture: a blank frame, a plain sky, a pocket shot.
/// They'd all look alike, so they're left out rather than lumped together.
const MIN_FEATURE_BITS: u32 = 4;
/// Grey levels (of 255) the shrunk picture must span to have any detail.
/// Below this, the "brighter than its neighbour" bits would only record
/// compression noise, so the hash is 0 (featureless).
const MIN_CONTRAST: u8 = 12;

pub struct SimilarService {}

impl SimilarService {
    /// 64-bit difference hash: the image shrunk to 9×8 greys, one bit per
    /// pixel for "brighter than its right-hand neighbour". Small edits,
    /// re-encoding and resizing change few bits; different photos ~half.
    pub fn dhash(img: &DynamicImage) -> u64 {
        let small = img.resize_exact(9, 8, FilterType::Triangle).to_luma8();
        let (lo, hi) = small
            .pixels()
            .fold((u8::MAX, 0), |(lo, hi), p| (lo.min(p[0]), hi.max(p[0])));
        if hi.saturating_sub(lo) < MIN_CONTRAST {
            return 0;
        }
        let mut hash = 0u64;
        for y in 0..8 {
            for x in 0..8 {
                let left = small.get_pixel(x, y)[0];
                let right = small.get_pixel(x + 1, y)[0];
                hash = (hash << 1) | u64::from(left > right);
            }
        }
        hash
    }

    /// Hash of a photo from its thumbnail, turned back upright first so a
    /// user's rotation doesn't make copies look different. Blocking.
    pub fn hash_thumbnail(path: &Path, rotation: i16) -> Option<i64> {
        let img = image::open(path).ok()?;
        let upright = PhotoService::rotate(img, (360 - rotation) % 360);
        Some(Self::dhash(&upright) as i64)
    }

    /// Stores a photo's hash (or that it has none) by media id.
    pub async fn record(
        pool: &sqlx::PgPool,
        media_id: i32,
        hash: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"update media_metadata set dhash = $2, dhash_checked_at = now()
               where media_id = $1 and deleted_at is null"#,
            media_id,
            hash
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Hashes a just-made thumbnail and stores it.
    pub async fn record_thumbnail(pool: &sqlx::PgPool, media_id: i32, thumbnail: PathBuf) {
        let hash = tokio::task::spawn_blocking(move || Self::hash_thumbnail(&thumbnail, 0))
            .await
            .ok()
            .flatten();
        if let Err(e) = Self::record(pool, media_id, hash).await {
            tracing::warn!(
                "Couldn't store the photo hash of media {media_id}: {}",
                mainstay::cause::of_database(&e)
            );
        }
    }

    /// Hashes photos stored before hashes were made. Rows already checked are skipped, so it's
    /// cheap on every start.
    ///
    /// Returns how many photos were checked.
    pub async fn backfill(pool: &sqlx::PgPool, upload_dir: &Path) -> Result<usize, AppError> {
        let users = sqlx::query_as!(UserModel, r#"select * from sys_users"#)
            .fetch_all(pool)
            .await?;
        let pending = sqlx::query_as!(
            MediaModel,
            r#"select a.* from media a
               join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.deleted_at is null and a.media_type = $1
                 and b.dhash_checked_at is null
               order by a.id"#,
            MediaTypeEnum::Photo as i32
        )
        .fetch_all(pool)
        .await?;

        if pending.is_empty() {
            return Ok(0);
        }
        let disk = FolderService::check(pool, Folder::Uploads, upload_dir).await?;
        let mut checked = 0;
        for media in pending {
            let Some(user) = users.iter().find(|u| u.id == media.user_id) else {
                continue;
            };
            let Ok(thumbnail) = FileService::thumbnail_path(upload_dir, user, &media.filename)
            else {
                continue;
            };
            if !tokio::fs::try_exists(&thumbnail).await.unwrap_or(false) {
                disk.check().await?;
                let metadata = MediaMetadataService::get_metadata_for_media(pool, media.id)
                    .await
                    .ok();
                // e.g. the original is missing: no hash, and not retried.
                if ThumbnailService::generate(&media, &metadata, thumbnail.clone())
                    .await
                    .is_ok()
                {
                    ThumbnailService::remember_size(pool, media.id, &thumbnail).await;
                }
            }
            let rotation = media.rotation;
            let hash =
                tokio::task::spawn_blocking(move || Self::hash_thumbnail(&thumbnail, rotation))
                    .await
                    .ok()
                    .flatten();
            // No thumbnail on a missing disk says nothing about the photo.
            disk.check().await?;
            Self::record(pool, media.id, hash).await?;
            checked += 1;
        }

        Ok(checked)
    }

    /// The user's live photos in groups of near-identical ones (hashes at
    /// most `max_distance` bits apart, linked transitively), skipping pairs
    /// they dismissed.
    pub async fn groups(
        pool: &sqlx::PgPool,
        user_id: i32,
        max_distance: Option<u32>,
    ) -> Result<SimilarResponseDto, AppError> {
        let max_distance = max_distance.unwrap_or(DEFAULT_MAX_DISTANCE);
        if max_distance > LARGEST_MAX_DISTANCE {
            return Err(AppError::BadRequest(format!(
                "max_distance must be at most {LARGEST_MAX_DISTANCE}"
            )));
        }

        let photos = sqlx::query!(
            r#"select a.id, b.dhash as "dhash!",
                      coalesce(b.width, 0)::bigint * coalesce(b.height, 0)::bigint as "pixels!",
                      coalesce(b.size, 0) as "size!",
                      a.favorited_at is not null as "favorite!",
                      coalesce(b.taken_at, a.created_at) as taken
               from media a
               join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.user_id = $1 and a.deleted_at is null and a.trashed_at is null
                 and a.media_type = $2 and b.dhash is not null"#,
            user_id,
            MediaTypeEnum::Photo as i32
        )
        .fetch_all(pool)
        .await?;
        let pending = sqlx::query_scalar!(
            r#"select count(*) as "n!" from media a
               join media_metadata b on a.id = b.media_id and b.deleted_at is null
               where a.user_id = $1 and a.deleted_at is null and a.trashed_at is null
                 and a.media_type = $2 and b.dhash_checked_at is null"#,
            user_id,
            MediaTypeEnum::Photo as i32
        )
        .fetch_one(pool)
        .await?;
        let dismissed: HashSet<(i32, i32)> = sqlx::query!(
            r#"select media_a, media_b from similar_dismissals where user_id = $1"#,
            user_id
        )
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.media_a, r.media_b))
        .collect();

        let hashes: Vec<(i32, u64)> = photos.iter().map(|p| (p.id, p.dhash as u64)).collect();
        let clusters =
            tokio::task::spawn_blocking(move || Self::cluster(&hashes, max_distance, &dismissed))
                .await
                .map_err(|_| AppError::internal())?;

        let info: HashMap<i32, _> = photos.iter().map(|p| (p.id, p)).collect();
        // Newest group first, by its newest photo.
        let newest = |group: &Vec<i32>| group.iter().filter_map(|id| info[id].taken).max();
        let mut clusters = clusters;
        clusters.sort_by_key(|g| std::cmp::Reverse(newest(g)));
        clusters.truncate(MAX_GROUPS);

        let ids: Vec<i32> = clusters.iter().flatten().copied().collect();
        let mut rows = MediaService::rows_by_ids(pool, user_id, &ids).await?;
        let groups = clusters
            .into_iter()
            .filter_map(|mut group| {
                // Best first: most pixels, then biggest file, then a favourite.
                group.sort_by_key(|id| {
                    let p = info[id];
                    std::cmp::Reverse((p.pixels, p.size, p.favorite))
                });
                let items: Vec<_> = group.iter().filter_map(|id| rows.remove(id)).collect();
                (items.len() > 1).then(|| SimilarGroupDto {
                    suggested_keep: items[0].id,
                    items,
                })
            })
            .collect();

        Ok(SimilarResponseDto {
            groups,
            checked: photos.len() as i64,
            pending,
        })
    }

    /// Groups ids whose hashes are within `max_distance` bits (transitively),
    /// ignoring dismissed pairs. Groups of one are left out.
    pub fn cluster(
        hashes: &[(i32, u64)],
        max_distance: u32,
        dismissed: &HashSet<(i32, i32)>,
    ) -> Vec<Vec<i32>> {
        let hashes: Vec<(i32, u64)> = hashes
            .iter()
            .copied()
            .filter(|&(_, h)| Self::has_features(h))
            .collect();
        let mut parent: Vec<usize> = (0..hashes.len()).collect();
        fn find(parent: &mut [usize], mut i: usize) -> usize {
            while parent[i] != i {
                parent[i] = parent[parent[i]];
                i = parent[i];
            }
            i
        }

        for i in 0..hashes.len() {
            for j in (i + 1)..hashes.len() {
                if (hashes[i].1 ^ hashes[j].1).count_ones() > max_distance {
                    continue;
                }
                let (a, b) = (hashes[i].0, hashes[j].0);
                if dismissed.contains(&(a.min(b), a.max(b))) {
                    continue;
                }
                let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                if ri != rj {
                    parent[ri] = rj;
                }
            }
        }

        let mut groups: HashMap<usize, Vec<i32>> = HashMap::new();
        for (i, &(id, _)) in hashes.iter().enumerate() {
            let root = find(&mut parent, i);
            groups.entry(root).or_default().push(id);
        }
        groups.into_values().filter(|g| g.len() > 1).collect()
    }

    /// Whether a hash comes from a picture with enough detail to compare.
    pub fn has_features(hash: u64) -> bool {
        let ones = hash.count_ones();
        (MIN_FEATURE_BITS..=64 - MIN_FEATURE_BITS).contains(&ones)
    }

    /// Records that these photos aren't the same, pairwise.
    pub async fn dismiss(
        pool: &sqlx::PgPool,
        user_id: i32,
        media_ids: &[i32],
    ) -> Result<usize, AppError> {
        if media_ids.len() < 2 || media_ids.len() > MAX_DISMISS {
            return Err(AppError::BadRequest(format!(
                "media_ids must have 2 to {MAX_DISMISS} items"
            )));
        }
        let owned: Vec<i32> = sqlx::query_scalar!(
            r#"select id from media where user_id = $1 and deleted_at is null and id = any($2)"#,
            user_id,
            media_ids
        )
        .fetch_all(pool)
        .await?;
        if owned.len() < 2 {
            return Err(AppError::NotFound("Media not found".into()));
        }

        let (mut a, mut b) = (Vec::new(), Vec::new());
        for (i, &x) in owned.iter().enumerate() {
            for &y in &owned[i + 1..] {
                a.push(x.min(y));
                b.push(x.max(y));
            }
        }
        sqlx::query!(
            r#"insert into similar_dismissals (user_id, media_a, media_b)
               select $1, * from unnest($2::int[], $3::int[])
               on conflict do nothing"#,
            user_id,
            &a,
            &b
        )
        .execute(pool)
        .await?;
        Ok(a.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clusters_transitively_and_skips_dismissed() {
        let base = 0x0F0F_0F0F_0F0F_0F0Fu64; // half the bits set
        let hashes = [
            (1, base),
            (2, base ^ 0b0011_0000), // 2 bits from 1
            (3, base ^ 0b1111_0000), // 2 bits from 2, 4 from 1
            (4, !base),              // far from all
            (5, !base ^ 1),
            (6, 0), // blank pictures: left out
            (7, 1),
        ];
        let mut groups = SimilarService::cluster(&hashes, 2, &HashSet::new());
        for g in &mut groups {
            g.sort();
        }
        groups.sort();
        assert_eq!(groups, vec![vec![1, 2, 3], vec![4, 5]]);

        let dismissed = HashSet::from([(4, 5)]);
        let groups = SimilarService::cluster(&hashes, 2, &dismissed);
        assert_eq!(groups.len(), 1);
    }

    /// Rough timing at a large family library's size:
    /// `cargo test --release clusters_50k_photos -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn clusters_50k_photos() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let hashes: Vec<(i32, u64)> = (0..50_000)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (i, x)
            })
            .collect();
        let start = std::time::Instant::now();
        SimilarService::cluster(&hashes, DEFAULT_MAX_DISTANCE, &HashSet::new());
        eprintln!("50k photos clustered in {:?}", start.elapsed());
    }

    #[test]
    fn blank_pictures_have_no_features() {
        let blank = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            64,
            64,
            image::Rgb([30, 90, 200]),
        ));
        assert!(!SimilarService::has_features(SimilarService::dhash(&blank)));
        // Faint noise, as lossy compression leaves on a flat picture.
        let noisy = DynamicImage::ImageRgb8(image::RgbImage::from_fn(64, 64, |x, y| {
            let n = ((x * 31 + y * 17) % 5) as u8;
            image::Rgb([30 + n, 90 + n, 200 - n])
        }));
        assert!(!SimilarService::has_features(SimilarService::dhash(&noisy)));
        assert!(SimilarService::has_features(0x0F0F_0F0F_0F0F_0F0F));
    }

    #[test]
    fn dhash_survives_resizing_but_not_a_different_picture() {
        let gradient = DynamicImage::ImageRgb8(image::RgbImage::from_fn(400, 300, |x, y| {
            image::Rgb([(x / 2) as u8, (y / 2) as u8, ((x + y) / 4) as u8])
        }));
        let small = gradient.resize(160, 120, FilterType::Lanczos3);
        let other = DynamicImage::ImageRgb8(image::RgbImage::from_fn(400, 300, |x, y| {
            image::Rgb([255 - (x / 2) as u8, ((x * y) % 255) as u8, (y / 2) as u8])
        }));
        let a = SimilarService::dhash(&gradient);
        assert!((a ^ SimilarService::dhash(&small)).count_ones() <= 4);
        assert!((a ^ SimilarService::dhash(&other)).count_ones() > 16);
    }
}
