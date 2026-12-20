use crate::MediaType;
use std::path::Path;

/// Recognized image extensions (lowercase)
pub const IMG_EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "png", "gif", "bmp", "tif", "tiff", "heic", "heif", "webp", "cr2", "cr3",
    "nef", "nrw", "arw", "srf", "sr2", "dng", "orf", "rw2", "raf", "pef", "ptx", "rwl", "srw",
];

/// Recognized video extensions (lowercase)
pub const VDO_EXTS: &[&str] = &[
    "mp4", "m4v", "mov", "avi", "mkv", "3gp", "3g2", "mpeg", "mpg", "mpe", "webm", "wmv", "flv",
    "mts", "m2ts",
];

pub fn detect_media_type(path: &Path) -> Option<MediaType> {
    let ext = path.extension()?.to_str()?.to_lowercase();
    classify_extension(&ext)
}

/// Classify an already lowercased extension without the dot.
pub fn classify_extension(ext: &str) -> Option<MediaType> {
    if IMG_EXTS.contains(&ext) {
        Some(MediaType::Img)
    } else if VDO_EXTS.contains(&ext) {
        Some(MediaType::Vdo)
    } else {
        None
    }
}
